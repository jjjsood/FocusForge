// SPDX-License-Identifier: GPL-3.0-only

//! The align -> fuse -> seal spine: opens a stack, resolves its two
//! algorithm schemas, aligns it, tiles and fuses it under
//! [`Job`](crate::job::Job), and seals the result into a project or holds
//! it for a caller to seal later.
//! `focusforge-cli` and the GUI are its only two callers, so a stack run
//! means exactly one thing regardless of which front end started it.
//!
//! Presentation reaches this module only as a
//! [`StageObserver`](crate::pipeline::StageObserver) trait object: this
//! module never prints, never depends on a terminal or a window, and the
//! poll thread it owns calls the observer, never a `println!`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use rayon::iter::{IntoParallelIterator, ParallelIterator};
use serde::Serialize;

use crate::algorithm::{
    AlgorithmError, AlignAlgorithm, ReadBuf, ReadReq, StackAlgorithm, TileReader, derived_read,
};
use crate::align::{
    AlignDriverOptions, AlignRun, FailurePolicy, FrameAlignment, ReferencePolicy, Registration,
    StackAlignment, Transform, TransformSlots, WarpingReader, align_overlap_bytes,
    align_stack_with, auto_crop,
};
use crate::defect_mask::{self, DefectMask, DefectMaskError};
use crate::defect_repair::{self, DEMOSAIC_REACH, DefectReport, DefectSettings, RepairReader};
use crate::display::{PreviewCost, PreviewFeed, PreviewKinds, StagePreview};
use crate::equalize::{self, Equalization, EqualizationReport, EqualizeSettings, GainReader};
use crate::fuse::consumer::written_rect;
use crate::fuse::description::format_composite_description;
use crate::fuse::{BackendFusionConsumer, FusionConsumer, FusionGeometry};
use crate::gpu::{AlignBackend, DeviceQuery, FuseMethod, RunRate, TileBackend};
use crate::host::HostProbe;
use crate::hot_pixels;
use crate::io::raw::document_clip;
use crate::io::tiff::writer::file_len;
use crate::io::{
    COMPOSITE_FILENAME, DevelopStore, FrameDesc, FrameReader, FrameSet, RawPrecision, ReaderKind,
    Rect, TiffStack, ZMAP_FILENAME, open_frame_set_with,
};
use crate::job::{
    AlignIdentity, ControlState, EqualizeKey, FrameFingerprint, Job, JobControl, JobOutcome,
    JobProgress, JobRecord, JobStage, Ledger, Resumable, ResumeStore, StackFingerprint, StageCache,
    StageKey, TimingConsumer, read_alignment,
};
use crate::params::{self, ParamValue, ParamValues, Provenance, ResolvedParams};
use crate::project::{
    self, AlignRecord, AppendRequest, HeldCheckpoint, Metrics, SealRequest, SealedProject,
};
use crate::tile::TileJob;
use crate::tile::scheduler::pool_threads;
use crate::tile::{
    HostBudget, InFlightBound, SampleFormat, TileConsumer, TileError, TilePlan, TileScheduler,
    TileSchedulerOptions, TileSizeSource,
};
use crate::timing::{Stage, StageTimer, StageTimings, equalize_scope, timing_enabled};

/// An alignment request: which algorithm, its explicit parameters, and
/// whether a frame that fails to converge is refused (`Strict`) or falls
/// back to the identity transform (`IdentityFallback`).
pub struct AlignRequest {
    pub algorithm: &'static dyn AlignAlgorithm,
    pub explicit: ParamValues,
    pub lax: bool,
}

/// Everything one align-fuse-seal run needs, owned so it can cross a thread
/// boundary. `frames` is the source list in frame order; `explicit` carries
/// only the caller's own overrides, resolved once inside [`run`] against the
/// [`StackContext`](crate::params::StackContext) built from `frames` itself -- never against a context
/// the caller computed earlier, which could have drifted from what actually
/// gets opened.
pub struct FuseRequest {
    pub frames: Vec<PathBuf>,
    pub output: FuseOutput,
    pub scratch_root: PathBuf,
    /// Names this run's staging directory
    /// (`<scratch_root>/projects/<staging_key>`); the caller picks a key
    /// stable across a resume of the same run and unique across concurrent
    /// ones.
    pub staging_key: String,
    pub algorithm: &'static dyn StackAlgorithm,
    pub explicit: ParamValues,
    pub align: Option<AlignRequest>,
    pub crop: bool,
    /// The brightness equalization to run before alignment; `None` leaves the
    /// frames as delivered.
    pub equalize: Option<EqualizeSettings>,
    /// The sensor defects to repair after a RAW stack is developed and before
    /// equalization, alignment and fusion; `None` leaves every pixel as
    /// delivered.
    pub defects: Option<DefectSettings>,
    pub tile_size: Option<u32>,
    pub max_host_memory: Option<u64>,
    pub backend: Option<&'static dyn TileBackend>,
    /// An accelerator the align stage may offer its large ECC solves to.
    pub align_backend: Option<&'static dyn AlignBackend>,
    pub resume: bool,
    pub cache: bool,
    /// How often the poll thread this module owns calls
    /// [`StageObserver::tick`].
    pub poll: Duration,
    /// Answers which volume holds a directory and how many bytes are free on
    /// it; `None` asks the operating system.
    pub free_space: Option<FreeSpaceProbe>,
    /// The sample width a RAW stack's develop is stored and read at; a TIFF
    /// or JPEG stack has no develop and ignores it. Resuming and the stage
    /// caches only match a run at the same width.
    pub raw_precision: RawPrecision,
}

/// A free-space query, replaceable by a caller that needs a fixed answer.
pub type FreeSpaceProbe = Arc<dyn Fn(&Path) -> std::io::Result<VolumeSpace> + Send + Sync>;

/// The volume that holds a directory and the bytes free on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeSpace {
    /// Equal for directories on the same volume.
    pub volume: OsString,
    pub free: u64,
}

/// A volume that cannot hold what the run writes there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeShortfall {
    /// The first destination directory measured on the volume.
    pub path: PathBuf,
    /// Every absolute destination directory summed on the volume, in the
    /// order they were asked.
    pub dirs: Vec<PathBuf>,
    pub needed: u64,
    pub free: u64,
}

impl std::fmt::Display for VolumeShortfall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} has {} bytes ({:.1} GB) free, but the run needs {} bytes ({:.1} GB) there",
            self.path.display(),
            self.free,
            gigabytes(self.free),
            self.needed,
            gigabytes(self.needed)
        )
    }
}

/// Where a completed run's result goes.
pub enum FuseOutput {
    /// Seal a fresh project at this path, replacing any file there.
    Seal(PathBuf),
    /// Write onto the existing project at this path as a new checkpoint.
    /// Existence at a path is deliberately not the trigger: `focusforge-cli
    /// stack` over a folder that already holds a project keeps overwriting
    /// it rather than silently growing a chain.
    Append(PathBuf),
    /// Write no project: move the composite and Z-Map into this directory
    /// and report them as a [`HeldCheckpoint`] a caller seals later.
    Hold(PathBuf),
}

/// What a completed run left behind, matching its [`FuseOutput`].
pub enum FuseProduct {
    Sealed(SealedProject),
    Held(HeldCheckpoint),
}

/// How [`run`] ended: either the whole job completed and sealed, or a
/// cancel landed -- always at a fuse-unit boundary, never mid-tile.
pub enum FuseOutcome {
    Completed(Box<FuseReport>),
    Cancelled {
        units_done: usize,
        unit_total: usize,
    },
}

/// The alignment half of [`FuseReport`], present only when the request
/// carried an [`AlignRequest`].
pub struct FuseAlignReport {
    pub algorithm_id: String,
    pub display_name: String,
    pub params: ResolvedParams,
    pub failure_policy: FailurePolicy,
    pub alignment: StackAlignment,
}

/// Everything a completed run produced, returned as data so every front end
/// builds its own report from one source.
pub struct FuseReport {
    pub product: FuseProduct,
    pub frame_count: usize,
    pub frames: Vec<String>,
    pub width: u32,
    pub height: u32,
    pub samples_per_pixel: u32,
    /// The intensity encoding fusion operates on, as delivered by the reader
    /// (see [`working_space`]); no conversion happens.
    pub working_space: &'static str,
    pub stack_params: ResolvedParams,
    pub tile_size: u32,
    /// Where `tile_size` came from.
    pub tile_size_source: TileSizeSource,
    pub levels: u32,
    pub margin: u32,
    pub tiles: usize,
    pub frame_tiles_read: usize,
    pub in_flight_limit: usize,
    /// The term that set `in_flight_limit` before the floor of 1.
    pub in_flight_bound: InFlightBound,
    /// The width, in tile columns, of the vertical bands tiles were admitted
    /// in. Tiles start at the image centre instead when this is `None` or
    /// covers every column.
    pub band_columns: Option<usize>,
    /// The file-cache bytes one tile's reads kept hot across all frames,
    /// which sized `band_columns`; `None` when the reader reported none.
    pub page_cache_bytes_per_tile: Option<u64>,
    pub max_bytes_in_flight: u64,
    /// The device budget the backend's claim held during fusion, in bytes, and
    /// where it came from; `None` when the backend took no claim.
    pub device_budget: Option<(u64, Provenance)>,
    /// Where the developed frames were kept; `None` for a reader that
    /// develops nothing.
    pub developed_store: Option<DevelopStore>,
    /// The bytes the scheduler accounted for at its in-flight limit:
    /// `in_flight_limit` tiles, each counted with the method's working bytes
    /// and reader scratch.
    pub accounted_bytes_in_flight: u64,
    pub budget_provenance: Provenance,
    pub backed_off: bool,
    /// Why the run fused on the host although the request carried a backend:
    /// the backend's own account of the tile that did not fit its device, or
    /// the loss of its device during alignment or fusion (with the reason, the
    /// stage and, in fusion, the first tile the host took over and how many
    /// it fused). `None` when the backend ran throughout, or the request
    /// carried none. `device_tiles > 0` marks a run that fused on the device
    /// before the loss.
    pub gpu_fallback: Option<String>,
    /// The line a backend's [`TileBackend::device_verdict`] gave for this run, whichever
    /// side it chose; `None` when the backend gave no verdict.
    pub device_choice: Option<String>,
    /// The tiles the backend fused; `0` for a run without a backend, with a
    /// pre-run fallback or with a device lost before fusion.
    pub device_tiles: usize,
    pub output_width: u32,
    pub output_height: u32,
    pub crop: Option<Rect>,
    pub description: Option<String>,
    pub align: Option<FuseAlignReport>,
    /// The brightness equalization's estimate; `None` when it was off.
    pub equalization: Option<EqualizationReport>,
    /// The brightness estimate came from the stage cache; `false` when it was
    /// computed or equalization was off.
    pub equalization_cached: bool,
    /// The repaired pixels; `None` when defect removal was off.
    pub defects: Option<DefectReport>,
    pub align_cached: bool,
    pub align_source: String,
    pub align_workers: Option<usize>,
    pub peak_align_workers: Option<usize>,
    /// The bytes the align stage accounted for (shared reference data plus
    /// one registration per worker); `None` when no alignment was computed.
    pub align_accounted_bytes: Option<u64>,
    /// Whether an accelerator ran at least one level of the alignment this
    /// run computed; `false` for a cached, resumed or skipped alignment and
    /// for a stage that reran on the CPU.
    pub align_backend_used: bool,
    pub stages: StageTimings,
    /// Full-frame RAW develops per frame across every stage of the run;
    /// `None` when the reader keeps no count.
    pub develop_counts: Option<Vec<u64>>,
    /// Each tile this run fused, by index, with its wall duration; `None`
    /// unless trace accounting was on when the fuse stage began.
    pub fuse_tiles: Option<Vec<FuseTileTiming>>,
    /// Fuse tiles taken from a resume ledger instead of fused; `0` on a
    /// fresh run.
    pub resumed_units: usize,
    pub wall_seconds: f64,
    pub metrics: Metrics,
    /// The time spent building and delivering each preview kind; zero when
    /// the observer asked for none.
    pub preview_cost: PreviewCost,
}

/// The host worker count a run's develop, prepare and align stages use: the
/// available parallelism, capped by the frame count and by `admission_cap`
/// (`usize::MAX` for none), and at least 1.
pub fn host_workers(frames: usize, admission_cap: usize) -> usize {
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(frames)
        .min(admission_cap)
        .max(1)
}

/// One fused tile's size and wall duration, as noted when trace accounting
/// is on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FuseTileTiming {
    /// The tile's position in the plan.
    pub index: usize,
    /// Pixels of the rectangle read from every frame (interior plus margin).
    pub read_pixels: u64,
    /// Pixels of the tile's interior, the part of the output it owns.
    pub output_pixels: u64,
    /// Whether the interior reaches any side of the frame.
    pub touches_edge: bool,
    /// Wall time of the fuse consumer for this tile, in nanoseconds; the
    /// on-demand frame-tile reads inside it count, the wait for admission
    /// and the ledger write do not.
    pub duration_ns: u64,
}

impl FuseTileTiming {
    fn new(tile: &crate::tile::PlannedTile, extent: (u32, u32), duration_ns: u64) -> Self {
        let (read, interior) = (tile.read(), tile.interior());
        Self {
            index: tile.index(),
            read_pixels: u64::from(read.width) * u64::from(read.height),
            output_pixels: u64::from(interior.width) * u64::from(interior.height),
            touches_edge: touches_edge(tile, extent),
            duration_ns,
        }
    }
}

/// Whether `tile`'s interior reaches any side of the `extent` frame.
fn touches_edge(tile: &crate::tile::PlannedTile, extent: (u32, u32)) -> bool {
    let interior = tile.interior();
    interior.x == 0
        || interior.y == 0
        || interior.x + interior.width == extent.0
        || interior.y + interior.height == extent.1
}

/// The intensity encoding of the code values a reader delivers: RAW frames
/// are developed to sRGB-encoded values; TIFF and JPEG frames are unsigned
/// samples whose transfer function is not read from the file.
pub fn working_space(kind: ReaderKind) -> &'static str {
    match kind {
        ReaderKind::Raw => "encoded-srgb",
        ReaderKind::Mmap | ReaderKind::Decoded | ReaderKind::Jpeg => "encoded-unknown-transfer",
    }
}

/// What one run's align stage carries the moment it starts, reported once
/// through [`StageObserver::stage`] before any frame is registered. A
/// computed alignment's own per-frame completion count follows through every
/// [`StageObserver::tick`] afterwards, on [`JobProgress`]'s `align_done`/
/// `align_total`.
pub enum RunStage {
    /// The up-front develop or decode of `frames` RAW, JPEG or compressed
    /// TIFF sources into the developed store, before anything else reads
    /// them.
    Develop {
        frames: usize,
    },
    /// Brightness preparation of `frames` sources, before alignment. The
    /// stage counts to `units`: one per strip read, or one per frame for a
    /// RAW source. An estimate taken from the stage cache counts no units.
    Prepare {
        frames: usize,
        units: usize,
        source: PrepareSource,
    },
    Align {
        frames: usize,
        source: AlignSource,
    },
    Fuse,
    Seal,
    Finished,
}

/// Sets `done` and wakes `waiter` when dropped, so a waiter parked in
/// [`tick_until_done`] ends with the work it watches, panic included.
struct WakeOnDrop<'a> {
    done: &'a AtomicBool,
    waiter: std::thread::Thread,
}

impl<'a> WakeOnDrop<'a> {
    fn new(done: &'a AtomicBool, waiter: std::thread::Thread) -> Self {
        WakeOnDrop { done, waiter }
    }
}

impl Drop for WakeOnDrop<'_> {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        self.waiter.unpark();
    }
}

/// Calls `tick` every `poll` until `done` is set, parking in between. A wake
/// that comes before the deadline neither ticks nor ends the wait unless
/// `done` is set; a `done` set before the first wait ends it without a tick.
fn tick_until_done(done: &AtomicBool, poll: Duration, mut tick: impl FnMut()) {
    let mut next = Instant::now() + poll;
    while !done.load(Ordering::SeqCst) {
        let now = Instant::now();
        if now < next {
            std::thread::park_timeout(next - now);
            continue;
        }
        tick();
        next = Instant::now() + poll;
    }
}

/// Runs `work` while a watcher thread reports `control`'s progress to
/// `observer` every `poll`, and joins the watcher before `work`'s result
/// returns. The observer always gets a last tick with the progress as `work`
/// left it, however short `work` ran.
fn with_progress_ticks<T>(
    observer: &dyn StageObserver,
    control: &JobControl,
    poll: Duration,
    work: impl FnOnce() -> T,
) -> T {
    let done = AtomicBool::new(false);
    // The stage span is re-entered on the watcher thread, which does not
    // inherit it.
    let parent = tracing::Span::current();
    std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            let _parent = parent.enter();
            tick_until_done(&done, poll, || observer.tick(&control.progress()));
        });
        let wake = WakeOnDrop::new(&done, watcher.thread().clone());
        let result = work();
        drop(wake);
        watcher
            .join()
            .expect("progress watcher thread must not panic");
        observer.tick(&control.progress());
        result
    })
}

/// How the align stage is about to be satisfied -- named so a front end can
/// render "reused from the stage cache" without inspecting a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlignSource {
    Computed,
    Cached,
    Resumed,
}

/// How the brightness estimate is about to be satisfied: read from the
/// sources, or taken from the stage cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepareSource {
    Computed,
    Cached,
    /// Hot-pixel detection over the frames.
    HotPixels,
}

/// A front end's presentational hooks into [`run`]. Every method has a
/// no-op default, which is what a headless caller (a test, or the GUI's own
/// `job` tests) runs on. `Sync`: the poll thread this module owns
/// calls these methods from a thread other than the caller's.
pub trait StageObserver: Sync {
    fn stage(&self, _stage: RunStage) {}
    fn tick(&self, _progress: &JobProgress) {}
    /// Called once a fuse segment reports [`JobOutcome::Paused`], or once
    /// per pause held at an align-stage frame boundary; blocks until the
    /// front end resumes (`control.clear()`) or cancels (`control.cancel()`)
    /// -- `focusforge-cli`'s own signal wait and the GUI's condvar park are
    /// both implementations of this one method. Never concurrently with
    /// itself; during an overlapped alignment it may run on the fuse
    /// thread instead of the thread that called [`run`].
    fn paused(&self, _control: &JobControl) {}
    /// A human-readable warning raised mid-run that a front end may surface
    /// however it sees fit -- `focusforge-cli`'s own implementation mirrors
    /// it into the diagnostics log; `core` itself never depends on that
    /// crate and never decides how (or whether) a message is displayed.
    fn notice(&self, _message: &str) {}
    /// Called once, where the run is planned, with a backend's verdict for
    /// fusing on its device (`device`) or on the host, and the line saying why.
    fn device_choice(&self, _device: bool, _line: &str) {}
    /// A [`Self::notice`] about one source frame, `frame` being its position
    /// in the request's frame list. Defaults to the plain notice, so an
    /// observer that ignores the index prints the same text.
    fn frame_notice(&self, _frame: usize, message: &str) {
        self.notice(message);
    }
    /// Which preview images this observer wants. Nothing by default, and a
    /// run that is asked for nothing builds no preview state.
    fn preview_kinds(&self) -> PreviewKinds {
        PreviewKinds::default()
    }
    /// A preview image of a kind [`Self::preview_kinds`] asked for: at most
    /// one per kind per poll interval, from the same poll thread as
    /// [`Self::tick`], never from a worker thread.
    fn preview(&self, _preview: &StagePreview) {}
    /// Called once per poll that sent a composite or heat preview, after the
    /// last of them, from the same poll thread; never for a poll that sent
    /// only an aligned frame or nothing.
    fn previews_delivered(&self) {}
    /// Called once, right after the fuse stage starts, with the kinds
    /// [`Self::preview_kinds`] asked for that the run cannot supply (the
    /// stacking algorithm offers no sharpness plane), so a front end can drop
    /// that view before the first tile.
    fn preview_unavailable(&self, _kinds: PreviewKinds) {}
}

/// The tail of the [`StageObserver::notice`] raised when the align stage
/// reran on the CPU after its accelerator failed; the text before it is the
/// reason.
pub const ALIGN_RERUN_NOTICE: &str = "; the align stage reran on the CPU";

/// Every early exit from the spine, typed by the stage that raised it.
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    #[error("{0}")]
    Input(String),
    #[error("{0}")]
    Params(String),
    #[error(transparent)]
    Algorithm(#[from] AlgorithmError),
    #[error(transparent)]
    DefectMask(#[from] DefectMaskError),
    #[error("{0}")]
    Align(String),
    #[error(transparent)]
    Tile(#[from] TileError),
    #[error(transparent)]
    StageCache(#[from] crate::job::StageCacheError),
    #[error(transparent)]
    Resume(#[from] crate::job::ResumeError),
    #[error("{0}")]
    ResumeMismatch(String),
    #[error(transparent)]
    Project(#[from] project::ProjectError),
    /// A failed file operation; `source` keeps the error's kind (a full disk
    /// is `StorageFull`).
    #[error("{text}")]
    Io {
        text: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{}", join_shortfalls(.0))]
    DiskSpace(Vec<VolumeShortfall>),
    #[error("cannot measure the free space at {}: {source}", path.display())]
    DiskSpaceQuery {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl PipelineError {
    fn io(source: std::io::Error) -> Self {
        Self::Io {
            text: source.to_string(),
            source,
        }
    }

    /// `what` names the operation or path in front of the error's text.
    fn io_at(what: impl std::fmt::Display, source: std::io::Error) -> Self {
        Self::Io {
            text: format!("{what}: {source}"),
            source,
        }
    }
}

fn join_shortfalls(shortfalls: &[VolumeShortfall]) -> String {
    shortfalls
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

fn gigabytes(bytes: u64) -> f64 {
    bytes as f64 / 1e9
}

/// The volume holding `path` and the bytes free on it, as the operating
/// system reports them.
fn os_volume_space(path: &Path) -> std::io::Result<VolumeSpace> {
    Ok(VolumeSpace {
        volume: volume_id(path)?,
        free: fs4::available_space(path)?,
    })
}

#[cfg(unix)]
fn volume_id(path: &Path) -> std::io::Result<OsString> {
    use std::os::unix::fs::MetadataExt;
    Ok(std::fs::metadata(path)?.dev().to_string().into())
}

/// The drive letter or share of the canonical path.
#[cfg(not(unix))]
fn volume_id(path: &Path) -> std::io::Result<OsString> {
    Ok(match std::fs::canonicalize(path)?.components().next() {
        Some(std::path::Component::Prefix(prefix)) => prefix.as_os_str().to_os_string(),
        _ => OsString::new(),
    })
}

/// The volume `dir` lands on, asked at its nearest existing ancestor (the
/// directory may not exist yet), with the absolute `dir` and that ancestor.
/// The error carries the path the query failed on.
fn measure_volume(
    probe: Option<&FreeSpaceProbe>,
    dir: &Path,
) -> Result<(PathBuf, PathBuf, VolumeSpace), (PathBuf, std::io::Error)> {
    let dir = std::path::absolute(dir).map_err(|source| (dir.to_path_buf(), source))?;
    let measured = dir
        .ancestors()
        .find(|path| path.exists())
        .unwrap_or(&dir)
        .to_path_buf();
    let space = match probe {
        Some(probe) => probe(&measured),
        None => os_volume_space(&measured),
    }
    .map_err(|source| (measured.clone(), source))?;
    Ok((dir, measured, space))
}

/// The bytes free on the volume `dir` lands on, also when `dir` does not
/// exist yet. `probe` answers the query, `None` asks the operating system.
pub fn free_space(probe: Option<&FreeSpaceProbe>, dir: &Path) -> std::io::Result<u64> {
    measure_volume(probe, dir)
        .map(|(_, _, space)| space.free)
        .map_err(|(_, source)| source)
}

/// Refuses a run that cannot write `destinations` (directory, bytes) to
/// their volumes: bytes are summed per volume, each directory is asked once,
/// and every volume with less free than its sum is reported. `probe` answers
/// the free-space query, `None` asks the operating system.
pub fn check_free_space(
    probe: Option<&FreeSpaceProbe>,
    destinations: &[(&Path, u64)],
) -> Result<(), PipelineError> {
    let mut volumes: Vec<(OsString, VolumeShortfall)> = Vec::new();
    for &(dir, needed) in destinations {
        let (absolute, measured, space) = measure_volume(probe, dir)
            .map_err(|(path, source)| PipelineError::DiskSpaceQuery { path, source })?;
        match volumes
            .iter_mut()
            .find(|(volume, _)| *volume == space.volume)
        {
            Some((_, entry)) => {
                entry.needed = entry.needed.checked_add(needed).ok_or_else(size_overflow)?;
                entry.dirs.push(absolute);
            }
            None => volumes.push((
                space.volume,
                VolumeShortfall {
                    path: measured,
                    dirs: vec![absolute],
                    needed,
                    free: space.free,
                },
            )),
        }
    }
    let short: Vec<VolumeShortfall> = volumes
        .into_iter()
        .map(|(_, entry)| entry)
        .filter(|entry| entry.free < entry.needed)
        .collect();
    if short.is_empty() {
        Ok(())
    } else {
        Err(PipelineError::DiskSpace(short))
    }
}

fn size_overflow() -> PipelineError {
    PipelineError::Input("the run's output size overflows a byte count".to_string())
}

/// Upper bound of the `ImageDescription` the staged composite carries, which
/// is composed after alignment.
const DESCRIPTION_ALLOWANCE: usize = 512;
/// Bytes a resume ledger or project container adds beyond its fingerprint
/// and per-unit lines.
const LEDGER_FIXED_BYTES: u64 = 64 * 1024;
/// Upper bound of one completed-unit line in the resume ledger.
const LEDGER_UNIT_BYTES: u64 = 32;

/// What a run's staged files and ledger are sized from.
struct RunShape {
    width: u32,
    height: u32,
    samples_per_pixel: u32,
    format: SampleFormat,
    frames: u32,
    /// Tiles the scheduler will run.
    units: u64,
    /// Serialized length of the stack fingerprint.
    fingerprint_len: u64,
}

/// Bytes one in-flight tile of `options.tile_size` is accounted at over
/// `frame`-sized frames read through `reader`. A run that aligns on the host
/// (`aligned` without `gpu`) also schedules through the warping reader, so
/// each tile carries the scratch of an identity warp: the warped samples with
/// coverage and a source read as large as the destination.
fn accounted_tile_bytes(
    options: &TileSchedulerOptions,
    reader: &dyn TileReader,
    frame: (u32, u32),
    samples_per_pixel: u32,
    aligned: bool,
    gpu: bool,
) -> u64 {
    let mut tile = options.tile_bytes(reader, frame, samples_per_pixel);
    if aligned && !gpu {
        let (width, height) = options.read_extent(frame);
        let destination = u64::from(width) * u64::from(height);
        let sample_bytes = u64::from(samples_per_pixel) * reader.sample_format().bytes();
        tile += destination * (sample_bytes + 1) + destination * sample_bytes;
    }
    tile
}

/// Bytes of tile scheduling a run can hold at once over `frame`-sized frames
/// read through `reader`: one accounted tile per pool thread.
pub fn develop_tile_share(
    options: &TileSchedulerOptions,
    reader: &dyn TileReader,
    frame: (u32, u32),
    samples_per_pixel: u32,
    aligned: bool,
    gpu: bool,
) -> u64 {
    accounted_tile_bytes(options, reader, frame, samples_per_pixel, aligned, gpu)
        .saturating_mul(pool_threads() as u64)
}

/// A planned tile size and where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannedTileSize {
    pub size: u32,
    pub source: TileSizeSource,
}

/// The tile size a run plans over `frame`-sized frames read through `reader`:
/// the `stated` size, else the size derived from `options`' budget and, on a
/// `backend` (paired with the [`FuseMethod`] the run fuses with, which the
/// device's byte model is asked about), from its device:
/// [`TileSchedulerOptions::device_derived_tile_size`] when the backend reports
/// the tiles its device holds (keeping the default size's tile concurrency on
/// the host's threads when
/// [`TileBackend::derived_tiles_keep_host_workers`] holds for the run), else
/// [`TileSchedulerOptions::derived_tile_size`] from the host's threads. A
/// backend cap lowers either; a cap below the method's minimum tile sends the
/// run to the host, which neither caps nor checks the device. A stated size
/// whose read rect over `frame` exceeds the cap plans the cap, reported as
/// [`TileSizeSource::DeviceCap`]. An `aligned` run is checked against the
/// warped device model before its transforms exist.
pub fn plan_tile_size(
    options: &TileSchedulerOptions,
    stated: Option<u32>,
    reader: &dyn TileReader,
    frame: (u32, u32),
    samples_per_pixel: u32,
    aligned: bool,
    backend: Option<(&dyn TileBackend, FuseMethod)>,
) -> PlannedTileSize {
    let support = options.support();
    let device = backend
        .map(|(backend, method)| (backend, method, backend.max_tile_size(samples_per_pixel)))
        .filter(|&(_, _, cap)| cap >= support.min_tile_size());
    let cap = device.map_or(u32::MAX, |(_, _, cap)| cap);
    if let Some(stated) = stated {
        let source = if stated.min(frame.0.max(frame.1)) > cap {
            TileSizeSource::DeviceCap
        } else {
            TileSizeSource::Stated
        };
        return PlannedTileSize {
            size: stated.min(cap),
            source,
        };
    }

    let hint = [Transform::translation(1.0, 0.0)];
    let transforms: &[Transform] = if aligned { &hint } else { &[] };
    let tile_bytes = |size: u32| {
        let mut at = options.clone();
        at.tile_size = size;
        accounted_tile_bytes(
            &at,
            reader,
            frame,
            samples_per_pixel,
            aligned,
            device.is_some(),
        )
    };
    let device_tiles = |backend: &dyn TileBackend, method: FuseMethod, size: u32| {
        backend.device_tiles_in_flight(
            size.min(frame.0),
            size.min(frame.1),
            samples_per_pixel,
            method,
            transforms,
            reader.sample_format(),
        )
    };
    let reporting = device.filter(|&(backend, method, _)| {
        device_tiles(backend, method, support.default_tile_size()).is_some()
    });
    let (size, source) = match reporting {
        Some((backend, method, cap)) => (
            options.device_derived_tile_size(
                frame,
                cap,
                backend
                    .derived_tiles_keep_host_workers(method, transforms)
                    .then(pool_threads),
                tile_bytes,
                |size| device_tiles(backend, method, size).unwrap_or(0),
            ),
            TileSizeSource::DeviceBudget,
        ),
        None => (
            options.derived_tile_size(frame, pool_threads(), cap, tile_bytes, |size| {
                device.is_none_or(|(backend, method, _)| {
                    backend
                        .tile_budget_shortfall(
                            size.min(frame.0),
                            size.min(frame.1),
                            samples_per_pixel,
                            method,
                            transforms,
                            reader.sample_format(),
                        )
                        .is_none()
                })
            }),
            TileSizeSource::ThreadBudget,
        ),
    };
    PlannedTileSize {
        size: size.min(cap),
        source,
    }
}

/// The bytes a run writes, split by where they land. `output` is `Some` when
/// a project is written beside the output path.
#[derive(Debug)]
struct RunSpace {
    scratch: u64,
    output: Option<u64>,
}

/// Bytes the staged composite and Z-Map, the resume ledger and, when
/// `sealed`, the compressed planes occupy. Each compressed plane is counted
/// at zstd's worst case on the scratch volume (its temporary blob) and again
/// in the project on the output volume.
fn run_space(shape: &RunShape, sealed: bool) -> Result<RunSpace, PipelineError> {
    let composite = file_len(
        shape.width,
        shape.height,
        shape.samples_per_pixel,
        shape.format,
        DESCRIPTION_ALLOWANCE,
    );
    let zmap = file_len(
        shape.width,
        shape.height,
        1,
        SampleFormat::U16,
        crate::zmap::format_description(shape.frames).len() + 1,
    );
    let (Some(composite), Some(zmap)) = (composite, zmap) else {
        return Err(size_overflow());
    };
    let bound = |len: u64| -> Result<u64, PipelineError> {
        let len = usize::try_from(len).map_err(|_| size_overflow())?;
        let bound = zstd::zstd_safe::compress_bound(len) as u64;
        // A size zstd cannot bound comes back as an error code near the top
        // of the range.
        if bound < len as u64 || bound > u64::MAX / 4 {
            return Err(size_overflow());
        }
        Ok(bound)
    };
    let ledger = shape
        .units
        .checked_mul(LEDGER_UNIT_BYTES)
        .and_then(|units| units.checked_add(shape.fingerprint_len + LEDGER_FIXED_BYTES))
        .ok_or_else(size_overflow)?;
    let staged = composite
        .checked_add(zmap)
        .and_then(|staged| staged.checked_add(ledger))
        .ok_or_else(size_overflow)?;
    if !sealed {
        return Ok(RunSpace {
            scratch: staged,
            output: None,
        });
    }
    let planes = bound(composite)?
        .checked_add(bound(zmap)?)
        .ok_or_else(size_overflow)?;
    let project = planes
        .checked_add(shape.fingerprint_len + LEDGER_FIXED_BYTES)
        .ok_or_else(size_overflow)?;
    Ok(RunSpace {
        scratch: staged.checked_add(planes).ok_or_else(size_overflow)?,
        output: Some(project),
    })
}

/// Forwards every read to `inner` and reports each frame's first read on a
/// channel, so the source hashes follow the order the first whole-frame pass
/// reaches the frames.
struct FirstRead<'a> {
    inner: &'a dyn TileReader,
    seen: Vec<AtomicBool>,
    sender: Mutex<Option<mpsc::Sender<usize>>>,
}

impl<'a> FirstRead<'a> {
    fn new(inner: &'a dyn TileReader, frames: usize) -> (Self, mpsc::Receiver<usize>) {
        let (sender, order) = mpsc::channel();
        let reader = FirstRead {
            inner,
            seen: (0..frames).map(|_| AtomicBool::new(false)).collect(),
            sender: Mutex::new(Some(sender)),
        };
        (reader, order)
    }

    fn note(&self, frame: usize) {
        let Some(seen) = self.seen.get(frame) else {
            return;
        };
        if seen.load(Ordering::Relaxed) || seen.swap(true, Ordering::Relaxed) {
            return;
        }
        if let Some(sender) = &*self.sender.lock().unwrap_or_else(PoisonError::into_inner) {
            let _ = sender.send(frame);
        }
    }

    /// Ends the report: the receiver sees the channel disconnect.
    fn close(&self) {
        self.sender
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

impl TileReader for FirstRead<'_> {
    fn sample_format(&self) -> SampleFormat {
        self.inner.sample_format()
    }

    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        self.note(frame);
        self.inner
            .read(ReadReq::plain(frame, rect), ReadBuf::U16(out))
            .map(drop)
    }

    fn read_plain_f32(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.note(frame);
        self.inner
            .read(ReadReq::plain(frame, rect), ReadBuf::F32(out))
            .map(drop)
    }

    fn linear_means(&self, frame: usize) -> Result<Option<[f64; 3]>, AlgorithmError> {
        self.inner.linear_means(frame)
    }

    fn read_scratch_bytes(&self, width: u32, height: u32) -> u64 {
        self.inner.read_scratch_bytes(width, height)
    }

    fn read_page_cache_bytes(&self, width: u32, height: u32) -> u64 {
        self.inner.read_page_cache_bytes(width, height)
    }

    /// Whole-rect requests and ungained stepped `u16` ones are the inner
    /// reader's. Stepped `f32` and gained stepped requests are
    /// [`derived_read`]'s, row by row through this reader.
    fn read(&self, req: ReadReq, out: ReadBuf<'_>) -> Result<Option<Vec<bool>>, AlgorithmError> {
        self.note(req.frame);
        let inner_steps = matches!(out, ReadBuf::U16(_)) && req.gain.is_none();
        if req.step.get() > 1 && !inner_steps {
            return derived_read(self, req, out);
        }
        self.inner.read(req, out)
    }
}

/// Hashes the `count` source frames one at a time: first those `order` names,
/// as it names them, then, once it disconnects, the rest in index order. `hash`
/// is told per frame whether `fuse_ended` is set, so a file read after the tile
/// workers are done may use every core. A failed hash is not retried and does
/// not stop the walk.
fn hash_sources<R>(
    count: usize,
    order: mpsc::Receiver<usize>,
    fuse_ended: &AtomicBool,
    mut hash: impl FnMut(usize, bool) -> R,
) {
    let mut hashed = vec![false; count];
    for frame in order.into_iter().chain(0..count) {
        if !std::mem::replace(&mut hashed[frame], true) {
            let _ = hash(frame, fuse_ended.load(Ordering::Acquire));
        }
    }
}

/// The memoised content hash of one source, over the rayon pool when
/// `parallel` and on the calling thread otherwise.
fn hash_source(path: &Path, parallel: bool) -> Option<String> {
    let hashed = if parallel {
        project::source_hash(path, None)
    } else {
        project::source_hash_single_threaded(path)
    };
    hashed.ok().map(|(_, hash)| hash)
}

/// Runs one stack from `request.frames` to the result `request.output`
/// names: opens the stack and checks uniformity, resolves
/// both schemas, aligns (ledger peek, then `stage_cache`, then a genuine
/// solve), crops, builds the reader and the tile scheduler, stages under
/// `<scratch_root>/projects/<staging_key>`, opens the resume ledger, runs
/// [`Job`] to completion over `control` and seals or holds. `control` is built by
/// the caller **before** this call, so [`JobControl::set_stage`] covers both
/// the align and the fuse stage with one object.
pub fn run(
    request: &FuseRequest,
    observer: &dyn StageObserver,
    control: Arc<JobControl>,
    stage_cache: Option<&StageCache>,
) -> Result<FuseOutcome, PipelineError> {
    let start = Instant::now();
    let opened = open_frame_set_with(
        &request.frames,
        scheduler_options(request).budget,
        Some(request.raw_precision),
    )
    .map_err(|err| PipelineError::Input(err.to_string()))?;
    run_from(start, request, opened, observer, control, stage_cache)
}

/// [`run`] over a frame set the caller already opened. `opened` must be what
/// `open_frame_set_with` returns for `request.frames` under
/// `request.max_host_memory` at `request.raw_precision`.
pub fn run_with_frames(
    request: &FuseRequest,
    opened: FrameSet,
    observer: &dyn StageObserver,
    control: Arc<JobControl>,
    stage_cache: Option<&StageCache>,
) -> Result<FuseOutcome, PipelineError> {
    run_from(
        Instant::now(),
        request,
        opened,
        observer,
        control,
        stage_cache,
    )
}

fn scheduler_options(request: &FuseRequest) -> TileSchedulerOptions {
    let mut options = TileSchedulerOptions::new(&request.scratch_root);
    options.budget = options.budget.capped_to(request.max_host_memory);
    options
}

fn run_from(
    start: Instant,
    request: &FuseRequest,
    opened: FrameSet,
    observer: &dyn StageObserver,
    control: Arc<JobControl>,
    stage_cache: Option<&StageCache>,
) -> Result<FuseOutcome, PipelineError> {
    let mut timer = StageTimer::from_start(start);
    timer.enter(Stage::Setup);

    let mut options = scheduler_options(request);
    let develop_budget = options.budget;
    let frame_reader: &dyn FrameReader = &*opened.reader;
    // Hashes the sources one file at a time, in the order the first pass reads
    // them: on one thread while the tile workers run, so it does not compete
    // with them, and across the rayon pool for the files left once the fuse
    // has ended. The seal joins it, so the hashes are in the memo by the time
    // it needs them. A failed hash is left for the seal to hit and report.
    let (first_reads, read_order) = FirstRead::new(frame_reader, frame_reader.len());
    let fuse_ended = Arc::new(AtomicBool::new(false));
    let source_hashes = {
        let frames = request.frames.clone();
        let fuse_ended = Arc::clone(&fuse_ended);
        std::thread::spawn(move || {
            hash_sources(frames.len(), read_order, &fuse_ended, |frame, parallel| {
                hash_source(&frames[frame], parallel)
            });
        })
    };
    // Only a RAW stack has a develop precision to record.
    let precision = if opened.kind == ReaderKind::Raw {
        request.raw_precision
    } else {
        RawPrecision::default()
    };
    let scratch_needed = frame_reader.develop_scratch_bytes()?;
    // A developed stack is never read through the decoded-frame cache again,
    // so its scheduler keeps the whole budget.
    if scratch_needed == 0 {
        options.budget = opened.scheduler_budget;
    }
    let frame_names: Vec<String> = request
        .frames
        .iter()
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        })
        .collect();
    let stack_ctx = frame_reader.stack_context();
    let (width, height) = (stack_ctx.width, stack_ctx.height);
    let spp = stack_ctx.samples_per_pixel;
    let file_mask = match &request.defects {
        Some(DefectSettings {
            mask: Some(path),
            grow_radius,
            ..
        }) => {
            let mask = defect_mask::load(path, (width, height), *grow_radius, develop_budget)?;
            defect_repair::reach(&mask)
                .map_err(|err| PipelineError::Input(format!("{}: {err}", path.display())))?;
            Some(mask)
        }
        _ => None,
    };
    let resolved = params::resolve(request.algorithm.params(), &request.explicit, &stack_ctx)
        .map_err(|err| PipelineError::Params(err.to_string()))?;
    let values = params::resolved_values(&resolved);
    let support = request.algorithm.tile_support(&values);
    // An algorithm with no device method runs on the host whatever backend the
    // run holds.
    let device = request
        .backend
        .zip(request.algorithm.device_method(&values));

    let fingerprint = StackFingerprint {
        frames: (0..frame_reader.len())
            .map(|i| FrameFingerprint::from(frame_reader.frame(i)))
            .collect(),
    };

    options.apply_support(support);
    options.working_bytes_per_pixel =
        request
            .algorithm
            .working_bytes_per_pixel(&values, spp, frame_reader.sample_format());
    // A setting the backend cannot run, or a cap below the levels' minimum
    // tile, finishes on the host.
    let mut host_fallback = None;
    if let Some((backend, _)) = device {
        let backend_cap = backend.max_tile_size(spp);
        if let Some(reason) = request.algorithm.host_only(&values) {
            host_fallback = Some(reason);
        } else if backend_cap < support.min_tile_size() {
            host_fallback = Some(format!(
                "the GPU accepts tiles up to {backend_cap} px and {} levels need {} px; \
                 continuing on the CPU path",
                support.decimation_levels,
                support.min_tile_size()
            ));
        }
    }
    // A restart that states no size continues on the recorded one when it
    // still plans; one above the device's cap is lowered with the same notice
    // a stated size gets.
    let stated = request.tile_size.or_else(|| {
        let recorded = resumed_tile_size(
            request.resume.then_some(&request.scratch_root)?,
            &fingerprint,
            support.decimation_levels,
            request.algorithm.id(),
            &values,
        )?;
        (support.min_tile_size()..)
            .contains(&recorded)
            .then_some(recorded)
    });
    let device = device.filter(|_| host_fallback.is_none());
    let plan_for = |options: &TileSchedulerOptions, device| {
        plan_tile_size(
            options,
            stated,
            frame_reader,
            (width, height),
            spp,
            request.align.is_some(),
            device,
        )
    };
    // The backend says whether its device or the host fuses this run, from
    // the tile sides each would plan; a host verdict drops the device here,
    // before any stage uses it.
    let verdict = device.and_then(|(backend, method)| {
        backend.device_verdict(&DeviceQuery {
            algorithm: request.algorithm,
            values: &values,
            method,
            frame: (width, height),
            samples_per_pixel: spp,
            sample_format: frame_reader.sample_format(),
            aligned: request.align.is_some(),
            device_tile_size: plan_for(&options, device).size,
            host_tile_size: plan_for(&options, None).size,
            threads: pool_threads(),
            reader: frame_reader,
            frames: frame_reader.len(),
        })
    });
    let device_choice = verdict.as_ref().map(|verdict| verdict.reason.clone());
    if let Some(verdict) = &verdict {
        observer.device_choice(verdict.device, &verdict.reason);
    }
    let rate_report = verdict
        .as_ref()
        .and_then(|verdict| Some((verdict.run_key.as_deref()?, verdict.device)))
        .zip(device.map(|(backend, _)| backend));
    let device = device.filter(|_| verdict.as_ref().is_none_or(|verdict| verdict.device));
    let align_backend = request
        .align_backend
        .filter(|_| verdict.as_ref().is_none_or(|verdict| verdict.device));
    let plan_size = |options: &TileSchedulerOptions| plan_for(options, device);
    let mut planned = plan_size(&options);
    options.tile_size = planned.size;

    let workers = host_workers(frame_reader.len(), control.admission_cap());
    let cancel_requested = || control.state() == ControlState::CancelRequested;
    let developed_store = frame_reader.develop_store(
        develop_budget,
        workers,
        develop_tile_share(
            &options,
            frame_reader,
            (width, height),
            spp,
            request.align.is_some(),
            device.is_some(),
        ),
    )?;
    match developed_store {
        // Frames held in memory come off the tiles' budget.
        Some(DevelopStore::Memory) => {
            options.budget = develop_budget.reduced_by(scratch_needed);
            planned = plan_size(&options);
            options.tile_size = planned.size;
        }
        // A stack too large to decode up front keeps reading through its
        // decoded cache, so its tiles get what the cache leaves.
        None if scratch_needed != 0 => {
            options.budget = opened.scheduler_budget;
            planned = plan_size(&options);
            options.tile_size = planned.size;
        }
        _ => {}
    }
    if let (TileSizeSource::DeviceCap, Some(stated)) = (planned.source, stated) {
        observer.notice(&format!(
            "tile size {stated} px is larger than the {size} px the GPU accepts at this frame; \
             using {size} px",
            size = planned.size
        ));
    }
    {
        let (sealed, output_dir) = match &request.output {
            FuseOutput::Seal(path) | FuseOutput::Append(path) => (
                true,
                Some(match path.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => parent,
                    _ => Path::new("."),
                }),
            ),
            FuseOutput::Hold(_) => (false, None),
        };
        let fingerprint_len = serde_json::to_vec(&fingerprint)
            .map_err(|err| PipelineError::io(err.into()))?
            .len() as u64;
        let units = TilePlan::new(width, height, options.tile_size, support)?.len() as u64;
        let space = run_space(
            &RunShape {
                width,
                height,
                samples_per_pixel: spp,
                format: frame_reader.sample_format(),
                frames: frame_reader.len() as u32,
                units,
                fingerprint_len,
            },
            sealed,
        )?;
        let developed_on_disk = match developed_store {
            Some(DevelopStore::ScratchFile) => scratch_needed,
            _ => 0,
        };
        let scratch_total = space
            .scratch
            .checked_add(developed_on_disk)
            .ok_or_else(size_overflow)?;
        let mut destinations = vec![(request.scratch_root.as_path(), scratch_total)];
        if let (Some(dir), Some(bytes)) = (output_dir, space.output) {
            destinations.push((dir, bytes));
        }
        check_free_space(request.free_space.as_ref(), &destinations)?;
    }
    // A stack that develops or decodes its frames does every frame here, once,
    // so no later read does.
    if let Some(store) = developed_store {
        first_reads.close();
        timer.mark(Stage::Setup);
        timer.enter(Stage::Develop);
        let developed = control.begin_develop(frame_reader.len());
        control.set_stage(JobStage::Develop);
        observer.stage(RunStage::Develop {
            frames: frame_reader.len(),
        });
        let result = with_progress_ticks(observer, &control, request.poll, || {
            frame_reader.develop_once(
                &request.scratch_root,
                store,
                develop_budget,
                workers,
                &cancel_requested,
                &developed,
            )
        });
        timer.mark(Stage::Develop);
        timer.enter(Stage::Setup);
        // Workers that claimed their frame before a cancel finish it, so the
        // pass can return Ok with the cancel already raised.
        let cancelled = match result {
            Err(AlgorithmError::Cancelled) => true,
            other => {
                other?;
                cancel_requested()
            }
        };
        if cancelled {
            return Ok(FuseOutcome::Cancelled {
                units_done: 0,
                unit_total: 0,
            });
        }
    }

    // The sources' content hashes, one frame at a time through the memo the
    // background hash thread fills; a frame that cannot be hashed is a miss,
    // and the seal reports the failure itself.
    let frame_hash = |i: usize| {
        project::source_hash_change_checked(&request.frames[i])
            .ok()
            .map(|(_, hash)| hash)
    };
    let detected = match request.defects.as_ref().and_then(|d| d.hot_pixel_threshold) {
        Some(threshold) => {
            let units = hot_pixels::hot_pixel_units(frame_reader.len(), (width, height), spp);
            let strips_done = control.begin_prepare(units);
            control.set_stage(JobStage::Prepare);
            observer.stage(RunStage::Prepare {
                frames: frame_reader.len(),
                units,
                source: PrepareSource::HotPixels,
            });
            let found = with_progress_ticks(observer, &control, request.poll, || {
                hot_pixels::detect(
                    &first_reads,
                    frame_reader.len(),
                    (width, height),
                    spp,
                    threshold,
                    workers,
                    &strips_done,
                    &cancel_requested,
                )
            });
            match found {
                Err(AlgorithmError::Cancelled) => {
                    return Ok(FuseOutcome::Cancelled {
                        units_done: 0,
                        unit_total: 0,
                    });
                }
                other => Some(other?),
            }
        }
        None => None,
    };
    // Demosaicing has tinted the neighbours of a hot photosite.
    let detected = detected.map(|mask| {
        if frame_reader.demosaics() {
            mask.grow(DEMOSAIC_REACH)
        } else {
            mask
        }
    });
    let defect_report = request.defects.as_ref().map(|_| {
        let mut union = DefectMask::new(width, height);
        for mask in detected.iter().chain(&file_mask) {
            union.union_with(mask);
        }
        (
            DefectReport {
                repaired: union.count(),
                detected: detected.as_ref().map(DefectMask::count),
                file: file_mask.as_ref().map(DefectMask::count),
            },
            union,
        )
    });
    let (defect_report, union) = match defect_report {
        Some((report, union)) => (Some(report), Some(union).filter(|_| report.repaired > 0)),
        None => (None, None),
    };
    let defect_digest = union.as_ref().map(DefectMask::digest);
    let repair_reader = union
        .as_ref()
        .map(|mask| RepairReader::new(&first_reads, mask, spp))
        .transpose()
        .map_err(|err| PipelineError::Input(err.to_string()))?;
    // Everything from the brightness estimate on reads repaired samples.
    let prepared_reader: &dyn TileReader = match &repair_reader {
        Some(repair) => repair,
        None => &first_reads,
    };
    let mut equalization_cached = false;
    // A fresh estimate, written to the stage cache once every hash is memoised.
    let mut pending_estimate: Option<(EqualizeKey, EqualizationReport)> = None;
    let equalization = match request.equalize {
        Some(settings) => {
            // A RAW stack's estimate reads no frame, so there is nothing to reuse.
            let estimate_key =
                (request.cache && stage_cache.is_some() && frame_reader.linear_means(0)?.is_none())
                    .then(|| {
                        EqualizeKey::new(&fingerprint, settings, defect_digest.clone())
                            .with_raw_precision(precision)
                    });
            let cached = estimate_key
                .as_ref()
                .zip(stage_cache)
                .and_then(|(key, cache)| cache.get_equalization(key, frame_hash));
            let report = if let Some(report) = cached {
                equalization_cached = true;
                control.set_stage(JobStage::Prepare);
                observer.stage(RunStage::Prepare {
                    frames: frame_reader.len(),
                    units: 0,
                    source: PrepareSource::Cached,
                });
                report
            } else {
                let units = equalize::prepare_units(
                    prepared_reader,
                    frame_reader.len(),
                    (width, height),
                    spp,
                )?;
                let frames_done = control.begin_prepare(units);
                control.set_stage(JobStage::Prepare);
                observer.stage(RunStage::Prepare {
                    frames: frame_reader.len(),
                    units,
                    source: PrepareSource::Computed,
                });
                let estimated = with_progress_ticks(observer, &control, request.poll, || {
                    let _prepare = equalize_scope();
                    equalize::estimate(
                        prepared_reader,
                        frame_reader.len(),
                        (width, height),
                        spp,
                        settings,
                        workers,
                        &frames_done,
                        &cancel_requested,
                    )
                });
                let report = match estimated {
                    Err(AlgorithmError::Cancelled) => {
                        return Ok(FuseOutcome::Cancelled {
                            units_done: 0,
                            unit_total: 0,
                        });
                    }
                    other => other?,
                };
                pending_estimate = estimate_key.map(|key| (key, report.clone()));
                report
            };
            for (frame, notice) in report.notices() {
                observer.frame_notice(frame, &notice);
            }
            Some(report)
        }
        None => None,
    };
    let recorded = equalization.as_ref().map(EqualizationReport::recorded);
    let prepared_gains: &[u32] = recorded.as_ref().map_or(&[], |e| e.gains.as_slice());
    // Every reader of a frame beneath this point -- alignment, host fuse,
    // device upload and the device-loss fallback -- sees the gained samples.
    let gain_reader = GainReader::new(prepared_reader, prepared_gains);

    timer.mark(Stage::Setup);

    let wanted_kinds = observer.preview_kinds();
    let feed = PreviewFeed::new(wanted_kinds, (width, height));
    // Held by whichever of the align thread and the tile job reaches a pause
    // first, so `observer.paused` runs once.
    let pause_gate = Mutex::new(());

    // The fuse phase: tiles, scheduler, device claim and output staging, run
    // to the end of the job. Sequentially it follows the alignment; overlapped
    // it starts while the alignment is estimated, and stages its outputs once
    // every transform exists.
    let phase = |timer: &mut StageTimer, mode: PhaseMode<'_>| -> Result<PhaseEnd, PipelineError> {
        let overlapped = matches!(mode, PhaseMode::Overlapped(_));
        let (aligned, alignment_recorded, align_loss) = match &mode {
            PhaseMode::Sequential {
                aligned,
                recorded,
                loss,
            } => (*aligned, *recorded, loss.clone()),
            PhaseMode::Overlapped(_) => (None, false, None),
        };
        let frame_count = frame_reader.len();
        // An overlapped run plans the crop against unit translations, the same
        // hint the tile size is planned with; the real transforms do not exist yet.
        let alignment_for_crop = (!overlapped).then(|| match aligned {
            Some((_, _, _, alignment)) => alignment.clone(),
            None => identity_alignment_for_crop(frame_count),
        });
        let transforms: Vec<Transform> = match &alignment_for_crop {
            Some(alignment) => alignment.frames.iter().map(|f| f.transform).collect(),
            None => vec![Transform::translation(1.0, 0.0)],
        };
        let slots = if overlapped {
            TransformSlots::new(frame_count)
        } else {
            TransformSlots::from(transforms.as_slice())
        };
        let warping_reader = WarpingReader::published(&gain_reader, (width, height), spp, &slots);

        // The scheduler's own per-tile rect: the largest read rect it plans.
        let (tile_width, tile_height) =
            (options.tile_size.min(width), options.tile_size.min(height));
        let gpu_fallback = align_loss.or_else(|| host_fallback.clone()).or_else(|| {
            device.and_then(|(b, method)| {
                b.tile_budget_shortfall(
                    tile_width,
                    tile_height,
                    spp,
                    method,
                    &transforms,
                    gain_reader.sample_format(),
                )
            })
        });
        // A hint that sends the run to the host leaves it sequential.
        if overlapped && gpu_fallback.is_some() && host_fallback.is_none() {
            return Ok(PhaseEnd::Declined);
        }
        let notify = || {
            if let Some(message) = &gpu_fallback {
                observer.notice(message);
            }
        };
        if !overlapped {
            notify();
        }
        let backend = device.filter(|_| gpu_fallback.is_none());

        let reader: &dyn TileReader = match &backend {
            Some(_) => &gain_reader,
            None => &warping_reader,
        };
        let scheduler = match TileScheduler::new(reader, stack_ctx, spp, &options) {
            Ok(scheduler) => scheduler,
            // The sequential run reports it after the alignment's own error.
            Err(_) if overlapped => return Ok(PhaseEnd::Declined),
            Err(err) => return Err(err.into()),
        };
        let align_budget = match &mode {
            PhaseMode::Overlapped(driver) => {
                let left = options
                    .budget
                    .reduced_by(scheduler.in_flight_limit() as u64 * scheduler.bytes_per_tile());
                if left.bytes() < driver.worker_bytes {
                    return Ok(PhaseEnd::Declined);
                }
                Some(left)
            }
            PhaseMode::Sequential { .. } => None,
        };
        if overlapped {
            notify();
        }
        let device_claim = backend.and_then(|(b, method)| {
            b.claim_device_budget(
                tile_width,
                tile_height,
                spp,
                method,
                &transforms,
                gain_reader.sample_format(),
                scheduler.in_flight_limit(),
            )
        });

        let ledger: LedgerSlot = Mutex::new(None);
        let pending = overlapped.then(|| {
            FusionConsumer::pending(
                request.algorithm,
                values.clone(),
                gain_reader.sample_format(),
            )
        });
        let mut sequential_staged = match &alignment_for_crop {
            Some(alignment) => Some(stage_output(
                OutputSetup {
                    request,
                    values: &values,
                    fingerprint: fingerprint.clone(),
                    extent: (width, height),
                    samples_per_pixel: spp,
                    frame_count,
                    format: gain_reader.sample_format(),
                    alignment,
                    transforms: &transforms,
                    aligned,
                    alignment_recorded,
                    equalization: recorded.as_ref(),
                    prepared_gains,
                    defects: defect_digest.as_ref(),
                    precision,
                    feed: feed.as_ref(),
                    wanted_kinds,
                    backend,
                },
                &scheduler,
                &ledger,
                None,
            )?),
            None => None,
        };
        let sink: &FusionConsumer = pending
            .as_ref()
            .or_else(|| sequential_staged.as_ref().and_then(|s| s.sink.as_ref()))
            .expect("the run has a pending or a created sink");
        if sequential_staged.is_some() {
            control.set_stage(JobStage::Fuse);
        }
        // `Job::with_control` is what credits `control` with the plan's real
        // unit/pixel totals (and any already-completed units on a resume);
        // constructing it before `observer.stage` fires means the very first
        // progress snapshot a front end reads already carries the true total,
        // never a transient `0/0`.
        let surviving = sequential_staged
            .as_ref()
            .and_then(|staged| staged.surviving.as_deref())
            .unwrap_or(&[]);
        let mut job = Job::with_control(&scheduler, surviving, Arc::clone(&control));
        if let Some(staged) = &sequential_staged {
            announce_fuse(observer, staged.heat_unavailable);
        }
        let chain = FuseChain {
            backend,
            reader: &gain_reader,
            extent: (width, height),
            slots: &slots,
            samples_per_pixel: spp,
            sink,
            ledger: &ledger,
            control: &control,
            observer,
            poll: request.poll,
            feed: feed.as_ref(),
            gate: overlapped.then_some(&pause_gate),
        };

        let (run, mut staged, accepted) = match &mode {
            PhaseMode::Sequential { .. } => {
                let run = chain.run(&mut job);
                let staged = sequential_staged
                    .take()
                    .expect("a sequential phase staged its output");
                (run, staged, None)
            }
            PhaseMode::Overlapped(driver) => {
                let align_budget =
                    align_budget.expect("an overlapped phase reduced the align budget");
                let parent = tracing::Span::current();
                let hook = |control: &JobControl| hold_pause(&pause_gate, control, observer);
                let (step, run) = std::thread::scope(|scope| {
                    let handle = scope.spawn(|| {
                        let _parent = parent.enter();
                        chain.run(&mut job)
                    });
                    let step = (|| {
                        let solved = (driver.solve)(Some(&slots), align_budget, &hook);
                        let accepted = (driver.accept)(solved)
                            .map_err(Rejection::Failed)?
                            .ok_or(Rejection::Cancelled)?;
                        if accepted.rerun {
                            return Err(Rejection::Rerun(Box::new(accepted)));
                        }
                        // Fuse time counts from here: the driver returned.
                        timer.mark(Stage::Align);
                        first_reads.close();
                        timer.enter(Stage::Fuse);
                        let (_, _, _, alignment) = &accepted.aligned;
                        let real: Vec<Transform> =
                            alignment.frames.iter().map(|f| f.transform).collect();
                        let staged = stage_output(
                            OutputSetup {
                                request,
                                values: &values,
                                fingerprint: fingerprint.clone(),
                                extent: (width, height),
                                samples_per_pixel: spp,
                                frame_count,
                                format: gain_reader.sample_format(),
                                alignment,
                                transforms: &real,
                                aligned: Some(&accepted.aligned),
                                alignment_recorded: false,
                                equalization: recorded.as_ref(),
                                prepared_gains,
                                defects: defect_digest.as_ref(),
                                precision,
                                feed: feed.as_ref(),
                                wanted_kinds,
                                backend,
                            },
                            &scheduler,
                            &ledger,
                            Some(sink),
                        )
                        .map_err(Rejection::Failed)?;
                        (driver.store)(&accepted.aligned.3);
                        control.set_stage(JobStage::Fuse);
                        announce_fuse(observer, staged.heat_unavailable);
                        Ok((staged, accepted))
                    })();
                    if step.is_err() {
                        // Tiles waiting for a transform or for the outputs
                        // are released, and the job ends.
                        slots.abort();
                        sink.abort();
                    }
                    (step, handle.join().expect("the fuse job must not panic"))
                });
                match step {
                    Ok((staged, accepted)) => (run, staged, Some(accepted)),
                    Err(Rejection::Cancelled) => {
                        return Ok(PhaseEnd::Cancelled(FuseOutcome::Cancelled {
                            units_done: 0,
                            unit_total: 0,
                        }));
                    }
                    Err(Rejection::Failed(err)) => return Err(err),
                    Err(Rejection::Rerun(accepted)) => return Ok(PhaseEnd::Rerun(*accepted)),
                }
            }
        };

        let outcome = match run.result {
            Ok(outcome) => outcome,
            Err(err) => {
                cleanup_staging(&staged.staging);
                let _ = discard_ledger(&ledger);
                return Err(err.into());
            }
        };
        if outcome == JobOutcome::Cancelled {
            let progress = control.progress();
            return Ok(PhaseEnd::Cancelled(FuseOutcome::Cancelled {
                units_done: progress.units_done,
                unit_total: progress.unit_total,
            }));
        }
        // The tile workers are done, on the device or after a fall back to the
        // host; the source hashes may now use the pool.
        fuse_ended.store(true, Ordering::Release);
        timer.mark(Stage::Fuse);
        timer.enter(Stage::Finalize);
        debug_assert_eq!(
            outcome,
            JobOutcome::Completed,
            "drive_job never returns Paused"
        );

        let tiles = control.progress().unit_total;
        let (frame_tiles_read, device_tiles, gpu_fallback, in_flight_reduced) = match &run.backend {
            Some(device_run) => {
                let steps = tiles_in_flight_steps(&device_run.reductions);
                let loss = device_run.first_host_tile.map(|first| {
                    match &device_run.out_of_memory {
                        Some(detail) => {
                            // A count cap of one has no tiles in flight to lower.
                            let lowered = if steps.is_empty() {
                                String::new()
                            } else {
                                format!(" tiles in flight {steps};")
                            };
                            format!(
                                "GPU ran out of device memory in fuse at tile index {first} ({detail});{lowered} the host fused {} of {tiles} tiles",
                                device_run.fallback_tiles,
                            )
                        }
                        None => format!(
                            "graphics device lost in fuse at tile index {first} ({}); the host fused {} of {tiles} tiles",
                            backend
                                .and_then(|(b, _)| b.device_lost_reason())
                                .as_deref()
                                .unwrap_or("no reason given"),
                            device_run.fallback_tiles,
                        ),
                    }
                });
                match (&device_run.out_of_memory, &loss) {
                    (Some(_), Some(line)) => observer.notice(line),
                    _ if !device_run.reductions.is_empty() => observer.notice(&format!(
                        "GPU ran out of device memory in fuse; tiles in flight {steps}; every tile fused on the device"
                    )),
                    _ => {}
                }
                (
                    device_run.fallback_tiles * frame_count,
                    device_run.device_tiles,
                    loss.or(gpu_fallback),
                    !device_run.reductions.is_empty(),
                )
            }
            None => (tiles * frame_count, 0, gpu_fallback, false),
        };
        let plan = scheduler.plan();
        let fuse_tiles = run.durations.map(|mut durations| {
            durations.sort_unstable_by_key(|&(index, _)| index);
            durations
                .into_iter()
                .map(|(index, duration_ns)| {
                    FuseTileTiming::new(&plan.tiles()[index], (width, height), duration_ns)
                })
                .collect()
        });
        let in_flight_limit = scheduler.in_flight_limit();
        let sink = staged
            .sink
            .take()
            .or(pending)
            .expect("the run has a pending or a created sink");
        Ok(PhaseEnd::Done(Box::new(Fused {
            staged,
            sink,
            ledger,
            accepted,
            tile_size: plan.tile_size(),
            levels: plan.levels(),
            margin: plan.margin(),
            tiles,
            in_flight_limit,
            in_flight_bound: scheduler.in_flight_bound(),
            band_columns: scheduler.band_columns(),
            page_cache_bytes_per_tile: scheduler.page_cache_bytes_per_tile(),
            max_bytes_in_flight: scheduler.budget().bytes(),
            budget_provenance: scheduler.budget().provenance(),
            accounted_bytes_in_flight: in_flight_limit as u64 * scheduler.bytes_per_tile(),
            backed_off: scheduler.final_in_flight_limit() < in_flight_limit,
            device_budget: device_claim
                .as_ref()
                .map(|claim| (claim.bytes(), claim.provenance())),
            frame_tiles_read,
            device_tiles,
            in_flight_reduced,
            read_pixels: plan
                .tiles()
                .iter()
                .map(|tile| u64::from(tile.read().width) * u64::from(tile.read().height))
                .sum(),
            gpu_fallback,
            fuse_tiles,
        })))
    };

    let mut alignment_result: Option<AlignedRun> = None;
    let mut used_peeked_alignment = false;
    let mut align_cached = false;
    let mut align_source = "skipped".to_string();
    let mut align_workers: Option<usize> = None;
    let mut peak_align_workers: Option<usize> = None;
    let mut align_accounted_bytes: Option<u64> = None;
    let mut align_backend_used = false;
    let mut align_loss: Option<String> = None;
    let mut fused: Option<Box<Fused>> = None;
    let mut overlapped = false;

    if let Some(align_req) = &request.align {
        timer.enter(Stage::Align);
        // The control exists before this stage starts (`Job::with_control`'s
        // whole point), so a poller reading `control.progress()` right now
        // sees `stage == Align`.
        control.set_stage(JobStage::Align);

        let align_resolved = params::resolve(
            align_req.algorithm.params(),
            &align_req.explicit,
            &stack_ctx,
        )
        .map_err(|err| PipelineError::Params(err.to_string()))?;
        let align_values = params::resolved_values(&align_resolved);
        let policy = if align_req.lax {
            FailurePolicy::IdentityFallback
        } else {
            FailurePolicy::Strict
        };
        let mut identity = AlignIdentity::new(
            align_req.algorithm.id(),
            align_values.clone(),
            policy,
            prepared_gains.to_vec(),
        );
        identity.defects = defect_digest.clone();
        identity.raw_precision = precision;

        let peeked = if request.resume {
            peek_resumable_alignment(
                &request.scratch_root,
                &fingerprint,
                options.tile_size,
                options.levels,
                request.algorithm.id(),
                &values,
                Some(&identity),
            )
        } else {
            None
        };

        if let Some(alignment) = peeked.flatten() {
            used_peeked_alignment = true;
            align_source = "resumed".to_string();
            alignment_result = Some((align_req.algorithm, align_resolved, policy, alignment));
        } else {
            let stage_key = StageKey::align(&fingerprint, &identity);
            let cache_hit = if request.cache {
                stage_cache.and_then(|cache| cache.get_alignment(&stage_key, frame_hash))
            } else {
                None
            };

            if let Some(alignment) = cache_hit {
                align_cached = true;
                align_source = "cached".to_string();
                observer.stage(RunStage::Align {
                    frames: frame_reader.len(),
                    source: AlignSource::Cached,
                });
                alignment_result = Some((align_req.algorithm, align_resolved, policy, alignment));
            } else {
                observer.stage(RunStage::Align {
                    frames: frame_reader.len(),
                    source: AlignSource::Computed,
                });
                let poll = request.poll;
                // Span context does not cross onto the watcher thread by
                // itself: the stage span current here is captured and
                // re-entered there, so every event it raises names the
                // stage that drives it.
                let parent = tracing::Span::current();
                let solve = |publish: Option<&TransformSlots>,
                             budget: HostBudget,
                             on_pause: &(dyn Fn(&JobControl) + Sync)| {
                    let frames_done = control.begin_align(frame_reader.len());
                    let done = AtomicBool::new(false);
                    std::thread::scope(|scope| {
                        let watcher = scope.spawn(|| {
                            let _parent = parent.enter();
                            // Pause and cancel both land at `align_stack_with`'s
                            // next frame boundary, after the registrations in
                            // flight finish. While a hold is in effect this
                            // thread stops ticking, so `observer.paused` (run on
                            // the caller's thread, below) is the only reader of
                            // a front end's resume signal during the hold.
                            let mut warned = false;
                            tick_until_done(&done, poll, || {
                                if control.state() == ControlState::PauseRequested {
                                    return;
                                }
                                observer.tick(&control.progress());
                                if let Some(feed) = &feed {
                                    feed.deliver(
                                        |preview| observer.preview(preview),
                                        || observer.previews_delivered(),
                                    );
                                }
                                if control.state() == ControlState::CancelRequested {
                                    // Tiles waiting for a transform stop with
                                    // the alignment.
                                    if let Some(slots) = publish {
                                        slots.abort();
                                    }
                                    if !warned {
                                        observer.notice(
                                            "cancel requested -- stopping alignment once the frames \
                                             in flight finish (Ctrl-C again to abort now)",
                                        );
                                        warned = true;
                                    }
                                }
                            });
                            if control.state() != ControlState::PauseRequested {
                                observer.tick(&control.progress());
                            }
                            if let Some(feed) = &feed {
                                feed.deliver(
                                    |preview| observer.preview(preview),
                                    || observer.previews_delivered(),
                                );
                            }
                        });
                        let wake = WakeOnDrop::new(&done, watcher.thread().clone());
                        let result = align_stack_with(
                            align_req.algorithm,
                            stack_ctx,
                            &gain_reader,
                            &align_values,
                            policy,
                            &AlignDriverOptions {
                                budget,
                                frames_done: Some(frames_done),
                                control: Some(Arc::clone(&control)),
                                on_pause: Some(on_pause),
                                align_backend,
                                preview: feed.as_ref().and_then(PreviewFeed::aligned_sink),
                                publish,
                            },
                        );
                        drop(wake);
                        watcher.join().expect("align watcher thread must not panic");
                        result
                    })
                };
                // A cache write failure costs a missed optimisation next
                // run, never this one -- it must not turn a completed
                // alignment into a failed run. The overlap writes it once the
                // outputs are staged, so a run they reject leaves no file.
                let store = |alignment: &StackAlignment| {
                    if request.cache
                        && let Some(cache) = stage_cache
                        && let Some(content) = (0..request.frames.len())
                            .map(frame_hash)
                            .collect::<Option<Vec<_>>>()
                        && let Err(err) =
                            cache.put_alignment(&stage_key, &request.frames, &content, alignment)
                    {
                        observer.notice(&format!("warning: {err}"));
                    }
                };
                // What the run decides once the driver returns, before
                // anything is written.
                let accept = |solved: Result<AlignRun, AlgorithmError>| {
                    // The driver reports a cancel it read at a frame boundary;
                    // one requested after the last registration started lands
                    // here, before the alignment reaches the stage cache.
                    if matches!(solved, Err(AlgorithmError::Cancelled))
                        || control.state() == ControlState::CancelRequested
                    {
                        return Ok(None);
                    }
                    let run = solved.map_err(|err| PipelineError::Align(err.to_string()))?;
                    let rerun = run.rerun_reason.is_some();
                    let mut loss = None;
                    if let Some(reason) = &run.rerun_reason {
                        observer.notice(&format!("{reason}{ALIGN_RERUN_NOTICE}"));
                        // A rerun after a healthy device ran out of memory is not
                        // a loss.
                        if let Some(backend) = request.backend.filter(|b| b.device_lost()) {
                            let why = backend.device_lost_reason();
                            loss = Some(format!(
                                "graphics device lost in align ({}); alignment and fusion ran on the CPU",
                                why.as_deref().unwrap_or(reason)
                            ));
                        }
                    }
                    let alignment = run.alignment;
                    if !align_req.lax && alignment.failure_count() > 0 {
                        return Err(PipelineError::Align(describe_align_failure(
                            &alignment,
                            &frame_names,
                        )));
                    }
                    Ok(Some(Accepted {
                        aligned: (
                            align_req.algorithm,
                            align_resolved.clone(),
                            policy,
                            alignment,
                        ),
                        workers: run.worker_limit,
                        peak_workers: run.peak_workers,
                        accounted_bytes: run.accounted_bytes,
                        backend_used: run.backend_used,
                        rerun,
                        loss,
                    }))
                };

                let mut accepted = None;
                if !request.resume
                    && !SEQUENTIAL_OVERLAP.contains(&(request.algorithm.id(), device.is_some()))
                    && let Some(worker_bytes) =
                        align_overlap_bytes(&align_values, stack_ctx, &gain_reader)
                {
                    let driver = OverlapDriver {
                        solve: &solve,
                        accept: &accept,
                        store: &store,
                        worker_bytes,
                    };
                    match phase(&mut timer, PhaseMode::Overlapped(&driver))? {
                        PhaseEnd::Done(mut done) => {
                            accepted = done.accepted.take();
                            fused = Some(done);
                            overlapped = true;
                        }
                        PhaseEnd::Rerun(rerun) => {
                            store(&rerun.aligned.3);
                            accepted = Some(rerun);
                        }
                        PhaseEnd::Cancelled(outcome) => return Ok(outcome),
                        PhaseEnd::Declined => {}
                    }
                }
                if fused.is_none() && accepted.is_none() {
                    let solved = solve(None, options.budget, &|control| observer.paused(control));
                    match accept(solved)? {
                        Some(sequential) => {
                            store(&sequential.aligned.3);
                            accepted = Some(sequential);
                        }
                        None => {
                            return Ok(FuseOutcome::Cancelled {
                                units_done: 0,
                                unit_total: 0,
                            });
                        }
                    }
                }
                let accepted = accepted.expect("an alignment was accepted");
                align_workers = Some(accepted.workers);
                peak_align_workers = Some(accepted.peak_workers);
                align_accounted_bytes = Some(accepted.accounted_bytes);
                align_backend_used = accepted.backend_used;
                align_loss = accepted.loss;
                align_source = "computed".to_string();
                alignment_result = Some(accepted.aligned);
            }
        }
        if fused.is_none() {
            timer.mark(Stage::Align);
        }
    }
    let fused = match fused {
        Some(fused) => fused,
        None => {
            first_reads.close();
            timer.enter(Stage::Fuse);
            let mode = PhaseMode::Sequential {
                aligned: alignment_result.as_ref(),
                recorded: used_peeked_alignment,
                loss: align_loss,
            };
            match phase(&mut timer, mode)? {
                PhaseEnd::Done(fused) => fused,
                PhaseEnd::Cancelled(outcome) => return Ok(outcome),
                PhaseEnd::Rerun(_) | PhaseEnd::Declined => {
                    unreachable!("a sequential phase neither reruns nor declines")
                }
            }
        }
    };
    let Fused {
        staged:
            StagedOutput {
                crop: applied_crop,
                description,
                composite_description,
                registration,
                staging,
                staged_composite,
                staged_zmap,
                surviving,
                ..
            },
        sink,
        ledger,
        accepted: _,
        tile_size,
        levels,
        margin,
        tiles,
        in_flight_limit,
        in_flight_bound,
        band_columns,
        page_cache_bytes_per_tile,
        max_bytes_in_flight,
        budget_provenance,
        accounted_bytes_in_flight,
        backed_off,
        device_budget,
        frame_tiles_read,
        device_tiles,
        in_flight_reduced,
        read_pixels,
        gpu_fallback,
        fuse_tiles,
    } = *fused;

    if let Err(err) = sink.finish() {
        cleanup_staging(&staging);
        let _ = discard_ledger(&ledger);
        return Err(err.into());
    }

    observer.stage(RunStage::Seal);
    let _ = source_hashes.join();
    // A cache write failure costs a missed optimisation next run, never this
    // one.
    if let Some((key, report)) = &pending_estimate
        && let Some(cache) = stage_cache
        && let Some(content) = (0..request.frames.len())
            .map(frame_hash)
            .collect::<Option<Vec<_>>>()
        && let Err(err) = cache.put_equalization(key, &request.frames, &content, report)
    {
        observer.notice(&format!("warning: {err}"));
    }
    let metrics = measure_metrics(
        &staged_composite,
        frame_reader,
        &gain_reader,
        workers,
        seal_metrics_budget(develop_budget, options.host.probe.as_ref()),
    );
    let align_record =
        alignment_result
            .as_ref()
            .map(|(align_algo, align_resolved, _, alignment)| AlignRecord {
                algorithm: align_algo.id().to_string(),
                params: params::resolved_values(align_resolved),
                reference: alignment.reference,
            });
    let product = match &request.output {
        FuseOutput::Append(project_path) => project::append_at_precision(
            AppendRequest {
                project_path,
                staged_composite: &staged_composite,
                staged_zmap: &staged_zmap,
                sources: &request.frames,
                algorithm: request.algorithm.id(),
                params: &values,
                align: align_record,
                registration: registration.clone(),
                composite_description,
                label: None,
                metrics,
            },
            project::now_unix(),
            Some(precision),
        )
        .map(FuseProduct::Sealed)
        .map_err(PipelineError::from),
        FuseOutput::Seal(project_path) => project::seal_at_precision(
            SealRequest {
                project_path,
                staged_composite: &staged_composite,
                staged_zmap: &staged_zmap,
                sources: &request.frames,
                algorithm: request.algorithm.id(),
                params: &values,
                align: align_record,
                registration: registration.clone(),
                composite_description,
                label: None,
                metrics,
            },
            project::now_unix(),
            precision,
        )
        .map(FuseProduct::Sealed)
        .map_err(PipelineError::from),
        FuseOutput::Hold(dir) => hold(
            dir,
            &staged_composite,
            &staged_zmap,
            HeldCheckpoint {
                composite: dir.join(COMPOSITE_FILENAME),
                zmap: dir.join(ZMAP_FILENAME),
                width: applied_crop.map(|r| r.width).unwrap_or(width),
                height: applied_crop.map(|r| r.height).unwrap_or(height),
                sources: request.frames.clone(),
                algorithm: request.algorithm.id().to_string(),
                params: values.clone(),
                align: align_record,
                registration: registration.clone(),
                composite_description,
                metrics,
                created_at: project::seal::now_unix(),
                raw_precision: precision,
                compressed_composite: None,
            },
        )
        .map(FuseProduct::Held),
    };
    let product = match product {
        Ok(product) => product,
        Err(err) => {
            cleanup_staging(&staging);
            let _ = discard_ledger(&ledger);
            return Err(err);
        }
    };
    cleanup_staging(&staging);
    discard_ledger(&ledger)?;
    observer.stage(RunStage::Finished);

    timer.mark(Stage::Finalize);
    let wall_seconds = timer.total_seconds();
    let stages = timer.finish();
    // A resume, a fallback and tiles the other side finished leave a rate
    // that is not the chosen path's, and an overlapped fuse's seconds start
    // only once the alignment returns.
    if let Some(((key, on_device), backend)) = rate_report
        && tiles > 0
        && !overlapped
        && surviving.as_ref().is_none_or(Vec::is_empty)
        && gpu_fallback.is_none()
        && !in_flight_reduced
        && device_tiles == if on_device { tiles } else { 0 }
        && let Some(fuse) = stages.fuse.filter(|seconds| *seconds > 0.0)
    {
        backend.run_rate(
            key,
            &RunRate {
                device: on_device,
                mpx_per_s: read_pixels as f64 / 1e6 / fuse,
                pixel_frames_per_s: frame_reader.len() as f64
                    * f64::from(width)
                    * f64::from(height)
                    / 1e6
                    / fuse,
            },
        );
    }

    let align_report =
        alignment_result.map(
            |(align_algo, align_resolved, policy, alignment)| FuseAlignReport {
                algorithm_id: align_algo.id().to_string(),
                display_name: align_algo.display_name().to_string(),
                params: align_resolved,
                failure_policy: policy,
                alignment,
            },
        );

    Ok(FuseOutcome::Completed(Box::new(FuseReport {
        product,
        frame_count: frame_reader.len(),
        frames: frame_names,
        width,
        height,
        samples_per_pixel: spp,
        working_space: working_space(opened.kind),
        stack_params: resolved,
        tile_size,
        tile_size_source: planned.source,
        levels,
        margin,
        tiles,
        frame_tiles_read,
        in_flight_limit,
        in_flight_bound,
        band_columns,
        page_cache_bytes_per_tile,
        max_bytes_in_flight,
        device_budget,
        developed_store,
        accounted_bytes_in_flight,
        budget_provenance,
        backed_off,
        gpu_fallback,
        device_choice,
        device_tiles,
        output_width: applied_crop.map(|r| r.width).unwrap_or(width),
        output_height: applied_crop.map(|r| r.height).unwrap_or(height),
        crop: applied_crop,
        description,
        align: align_report,
        equalization,
        equalization_cached,
        defects: defect_report,
        align_cached,
        align_source,
        align_workers,
        peak_align_workers,
        align_accounted_bytes,
        align_backend_used,
        stages,
        develop_counts: frame_reader.develop_counts(),
        fuse_tiles,
        resumed_units: surviving.as_ref().map_or(0, Vec::len),
        wall_seconds,
        metrics,
        preview_cost: feed.as_ref().map(PreviewFeed::cost).unwrap_or_default(),
    })))
}

/// What [`stage_output`] reads from the run once every transform exists.
struct OutputSetup<'a> {
    request: &'a FuseRequest,
    values: &'a ParamValues,
    fingerprint: StackFingerprint,
    extent: (u32, u32),
    samples_per_pixel: u32,
    frame_count: usize,
    format: SampleFormat,
    /// What the auto-crop measures.
    alignment: &'a StackAlignment,
    transforms: &'a [Transform],
    aligned: Option<&'a AlignedRun>,
    /// The ledger already holds the alignment (a resume peeked it).
    alignment_recorded: bool,
    equalization: Option<&'a Equalization>,
    prepared_gains: &'a [u32],
    defects: Option<&'a String>,
    precision: RawPrecision,
    feed: Option<&'a PreviewFeed>,
    wanted_kinds: PreviewKinds,
    backend: Option<(&'static dyn TileBackend, FuseMethod)>,
}

/// The alignment algorithm, its resolved parameters, the failure policy and
/// the alignment a run fuses against.
type AlignedRun = (
    &'static dyn AlignAlgorithm,
    ResolvedParams,
    FailurePolicy,
    StackAlignment,
);

/// What the run writes and declares once its output extent is known.
struct StagedOutput {
    crop: Option<Rect>,
    description: Option<String>,
    composite_description: String,
    registration: Registration,
    staging: PathBuf,
    staged_composite: PathBuf,
    staged_zmap: PathBuf,
    /// The sink this call created; `None` when it opened a pending one.
    sink: Option<FusionConsumer>,
    surviving: Option<Vec<usize>>,
    heat_unavailable: bool,
}

/// The run's resume ledger, once it exists.
type LedgerSlot = Mutex<Option<Ledger>>;

fn discard_ledger(slot: &LedgerSlot) -> Result<(), PipelineError> {
    let held = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
    match held {
        Some(ledger) => ledger.discard().map_err(PipelineError::from),
        None => Ok(()),
    }
}

/// Tells the observer the fuse stage began.
fn announce_fuse(observer: &dyn StageObserver, heat_unavailable: bool) {
    observer.stage(RunStage::Fuse);
    if heat_unavailable {
        observer.preview_unavailable(PreviewKinds {
            heat: true,
            ..PreviewKinds::default()
        });
    }
}

/// Everything that needs every transform and writes or declares output: the
/// auto-crop and its no-interior error, previews, description, registration,
/// staging directory, resume ledger and sink. The ledger lands in
/// `ledger_slot` before the outputs open. A `pending` sink is opened here and
/// the caller keeps it; otherwise it is created or reopened and handed back.
fn stage_output(
    setup: OutputSetup<'_>,
    scheduler: &TileScheduler<'_>,
    ledger_slot: &LedgerSlot,
    pending: Option<&FusionConsumer>,
) -> Result<StagedOutput, PipelineError> {
    let OutputSetup {
        request,
        values,
        fingerprint,
        extent: (width, height),
        samples_per_pixel: spp,
        frame_count,
        format,
        alignment,
        transforms,
        aligned,
        alignment_recorded,
        equalization,
        prepared_gains,
        defects,
        precision,
        feed,
        wanted_kinds,
        backend,
    } = setup;

    let crop_rect_value = auto_crop(alignment, (width, height))
        .map_err(|err| PipelineError::Align(err.to_string()))?;
    if request.crop && crop_rect_value.is_none() {
        return Err(PipelineError::Align(
            "the aligned frames' overlap leaves no interior once the kernel margin is trimmed; \
             turn off auto-crop to keep the full frame extent"
                .to_string(),
        ));
    }
    let applied_crop = if request.crop { crop_rect_value } else { None };
    let output_extent = applied_crop.unwrap_or(Rect::new(0, 0, width, height));
    let mosaic = feed.and_then(|feed| feed.begin_composite(output_extent, spp));
    let heat_scale = wanted_kinds
        .heat
        .then(|| request.algorithm.heat_scale(values, spp))
        .flatten();
    let heat = heat_scale.and_then(|max_score| {
        let mosaic = feed?.begin_heat(output_extent)?;
        Some((mosaic, max_score))
    });
    let heat_unavailable = wanted_kinds.heat && heat_scale.is_none();

    let description = aligned.map(|(align_algo, align_resolved, _, solved)| {
        let align_values = params::resolved_values(align_resolved);
        let mode = align_values
            .get("mode")
            .and_then(ParamValue::as_enum)
            .unwrap_or("n/a");
        format_composite_description(
            align_algo.id(),
            solved.reference,
            mode,
            crop_rect_value.map(|r| (r, request.crop)),
        )
    });

    let registration = Registration {
        transforms: transforms.to_vec(),
        crop: applied_crop,
        equalization: equalization.cloned(),
    };

    if let Some(feed) = feed {
        feed.set_tiles(
            scheduler
                .plan()
                .tiles()
                .iter()
                .filter_map(|tile| written_rect(tile.interior(), applied_crop))
                .collect(),
        );
    }

    let staging = request
        .scratch_root
        .join("projects")
        .join(&request.staging_key);
    std::fs::create_dir_all(&staging)
        .map_err(|err| PipelineError::io_at(format!("creating {}", staging.display()), err))?;
    let staged_composite = staging.join(COMPOSITE_FILENAME);
    let staged_zmap = staging.join(ZMAP_FILENAME);

    let geometry = FusionGeometry {
        width,
        height,
        samples_per_pixel: spp,
        frame_count: frame_count as u32,
        crop: applied_crop,
        description: description.clone(),
    };
    let composite_description = description
        .clone()
        .unwrap_or_else(crate::io::TiffSpec::default_description);
    let backend_id = backend
        .map(|(b, _)| b.info().to_string())
        .unwrap_or_else(|| "cpu".to_string());

    let record = JobRecord {
        fingerprint,
        width,
        height,
        samples_per_pixel: spp,
        frame_count,
        tile_size: scheduler.plan().tile_size(),
        levels: scheduler.plan().levels(),
        stack_algorithm: request.algorithm.id().to_string(),
        stack_params: values.clone(),
        backend: backend_id,
        align: aligned.map(|(align_algo, align_resolved, policy, _)| {
            let mut identity = AlignIdentity::new(
                align_algo.id(),
                params::resolved_values(align_resolved),
                *policy,
                prepared_gains.to_vec(),
            );
            identity.defects = defects.cloned();
            identity.raw_precision = precision;
            identity
        }),
        crop: applied_crop,
        equalization: equalization.cloned(),
        defects: defects.cloned(),
        range_projection_revision: crate::fuse::range_projection::revision(values),
        raw_precision: precision,
        composite_output: staged_composite.clone(),
        zmap_output: Some(staged_zmap.clone()),
    };
    let resume_store = ResumeStore::open(&request.scratch_root)?;
    let ledger = if request.resume {
        match resume_store.find(&record)? {
            Resumable::None => {
                return Err(PipelineError::ResumeMismatch(format!(
                    "no resumable state for this stack under {}",
                    request.scratch_root.join("resume").display()
                )));
            }
            Resumable::Mismatch(mismatch) => {
                return Err(PipelineError::ResumeMismatch(mismatch.to_string()));
            }
            Resumable::Ledger(ledger) => ledger,
        }
    } else {
        if let Resumable::Ledger(stale) = resume_store.find(&record)? {
            stale.discard()?;
        }
        resume_store.begin(&record)?
    };

    if !alignment_recorded
        && let Some((_, _, _, solved)) = aligned
        && let Err(err) = ledger.record_alignment(solved)
    {
        cleanup_staging(&staging);
        let _ = ledger.discard();
        return Err(err.into());
    }

    let completed = ledger.completed().to_vec();
    *ledger_slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(ledger);
    let fail = |err: AlgorithmError| {
        cleanup_staging(&staging);
        let _ = discard_ledger(ledger_slot);
        PipelineError::from(err)
    };

    let preview_clip = mosaic.as_ref().and_then(|_| {
        document_clip(
            request.frames.first().map(PathBuf::as_path),
            prepared_gains,
            format,
            spp,
        )
    });
    let (sink, surviving) = match pending {
        Some(sink) => {
            sink.set_preview(mosaic, preview_clip, heat);
            sink.open_outputs(&staged_composite, Some(&staged_zmap), geometry)
                .map_err(fail)?;
            (None, None)
        }
        None if !completed.is_empty() => {
            let (sink, surviving) = FusionConsumer::resume_as(
                scheduler.plan(),
                &completed,
                request.algorithm,
                values.clone(),
                &staged_composite,
                Some(&staged_zmap),
                geometry,
                format,
            )
            .map_err(fail)?;
            (
                Some(sink.with_preview(mosaic, preview_clip, heat)),
                Some(surviving),
            )
        }
        None => {
            let sink = FusionConsumer::create_as(
                request.algorithm,
                values.clone(),
                &staged_composite,
                Some(&staged_zmap),
                geometry,
                format,
            )
            .map_err(fail)?;
            (Some(sink.with_preview(mosaic, preview_clip, heat)), None)
        }
    };

    Ok(StagedOutput {
        crop: applied_crop,
        composite_description,
        description,
        registration,
        staging,
        staged_composite,
        staged_zmap,
        sink,
        surviving,
        heat_unavailable,
    })
}

/// Paths that align first, as (algorithm id, runs on the device). A device
/// fuse starts its tiles only once every transform exists, so overlapping
/// gains nothing there. The host depth map competes with the align pool for
/// the cores: on an 8-thread laptop its overlapped runs were all slower
/// (median 190.7 s against 186.8 s over 3 reruns on a 61-frame stack).
const SEQUENTIAL_OVERLAP: &[(&str, bool)] = &[
    ("laplacian", true),
    ("weighted-average", true),
    ("depth-map", true),
    ("depth-map", false),
];

/// Where a fuse phase gets its transforms from.
enum PhaseMode<'m> {
    /// An alignment that already exists, or none.
    Sequential {
        aligned: Option<&'m AlignedRun>,
        recorded: bool,
        loss: Option<String>,
    },
    /// The alignment still being estimated: tiles read each frame's
    /// transform as it is published.
    Overlapped(&'m OverlapDriver<'m>),
}

type SolveFn<'a> = dyn Fn(
        Option<&TransformSlots>,
        HostBudget,
        &(dyn Fn(&JobControl) + Sync),
    ) -> Result<AlignRun, AlgorithmError>
    + 'a;
type AcceptFn<'a> =
    dyn Fn(Result<AlignRun, AlgorithmError>) -> Result<Option<Accepted>, PipelineError> + 'a;

/// The alignment stage as the overlap runs it: the driver with its watcher,
/// and what the run decides once the driver returns.
struct OverlapDriver<'a> {
    solve: &'a SolveFn<'a>,
    accept: &'a AcceptFn<'a>,
    /// Writes the alignment to the stage cache.
    store: &'a dyn Fn(&StackAlignment),
    /// The host bytes one align worker needs.
    worker_bytes: u64,
}

/// An alignment the run accepted: no cancel, no strict failure, cached.
struct Accepted {
    aligned: AlignedRun,
    workers: usize,
    peak_workers: usize,
    accounted_bytes: u64,
    backend_used: bool,
    /// The accelerator was lost and the CPU computed this alignment.
    rerun: bool,
    loss: Option<String>,
}

/// Why an overlapped run did not reach its fuse.
enum Rejection {
    Cancelled,
    Failed(PipelineError),
    Rerun(Box<Accepted>),
}

enum PhaseEnd {
    Done(Box<Fused>),
    Cancelled(FuseOutcome),
    /// The overlapped job was discarded; the caller fuses sequentially
    /// against this alignment.
    Rerun(Accepted),
    /// The overlap does not apply here; nothing ran.
    Declined,
}

/// What a finished fuse phase hands to the seal.
struct Fused {
    staged: StagedOutput,
    sink: FusionConsumer,
    ledger: LedgerSlot,
    accepted: Option<Accepted>,
    tile_size: u32,
    levels: u32,
    margin: u32,
    tiles: usize,
    in_flight_limit: usize,
    in_flight_bound: crate::tile::InFlightBound,
    band_columns: Option<usize>,
    page_cache_bytes_per_tile: Option<u64>,
    max_bytes_in_flight: u64,
    budget_provenance: Provenance,
    accounted_bytes_in_flight: u64,
    backed_off: bool,
    device_budget: Option<(u64, Provenance)>,
    frame_tiles_read: usize,
    device_tiles: usize,
    /// Whether a refusal lowered the tiles in flight, which leaves the run's
    /// rate no figure of the chosen path.
    in_flight_reduced: bool,
    /// The pixels the plan's tiles read from one frame, overlaps counted.
    read_pixels: u64,
    gpu_fallback: Option<String>,
    fuse_tiles: Option<Vec<FuseTileTiming>>,
}

/// What the tiles of one fuse run share. `run` drives the job to the end of
/// its segments.
struct FuseChain<'a> {
    backend: Option<(&'static dyn TileBackend, FuseMethod)>,
    reader: &'a dyn TileReader,
    extent: (u32, u32),
    slots: &'a TransformSlots,
    samples_per_pixel: u32,
    sink: &'a FusionConsumer,
    ledger: &'a LedgerSlot,
    control: &'a Arc<JobControl>,
    observer: &'a dyn StageObserver,
    poll: Duration,
    feed: Option<&'a PreviewFeed>,
    gate: Option<&'a Mutex<()>>,
}

struct FuseRun {
    result: Result<JobOutcome, TileError>,
    backend: Option<BackendRun>,
    durations: Option<Vec<(usize, u64)>>,
}

struct BackendRun {
    fallback_tiles: usize,
    first_host_tile: Option<usize>,
    device_tiles: usize,
    out_of_memory: Option<String>,
    reductions: Vec<(usize, usize)>,
}

/// The tiles in flight of each lowering, as `4 → 2 → 1`.
fn tiles_in_flight_steps(reductions: &[(usize, usize)]) -> String {
    let Some(&(first, _)) = reductions.first() else {
        return String::new();
    };
    reductions
        .iter()
        .fold(first.to_string(), |steps, (_, limit)| {
            format!("{steps} → {limit}")
        })
}

impl FuseChain<'_> {
    fn run(&self, job: &mut Job<'_>) -> FuseRun {
        let backend_consumer = self.backend.map(|(backend, method)| {
            BackendFusionConsumer::new(
                backend,
                self.reader,
                self.extent,
                self.slots,
                self.samples_per_pixel,
                method,
                self.sink,
            )
        });
        let consumer: &dyn TileConsumer = match &backend_consumer {
            Some(consumer) => consumer,
            None => self.sink,
        };
        let durations = timing_enabled().then(|| Mutex::new(Vec::new()));
        let timed = durations.as_ref().map(|durations| TimingConsumer {
            inner: consumer,
            durations,
        });
        let recording = LedgerRecording {
            inner: match &timed {
                Some(timed) => timed,
                None => consumer,
            },
            ledger: self.ledger,
        };
        // A list left by an earlier run is dropped, and the limit restored.
        if let Some((backend, _)) = self.backend {
            backend.take_in_flight_reductions();
        }
        let result = drive_job(
            job,
            self.control,
            &recording,
            self.observer,
            self.poll,
            self.feed,
            self.gate,
        );
        FuseRun {
            result,
            backend: backend_consumer.as_ref().map(|consumer| BackendRun {
                fallback_tiles: consumer.fallback_tiles(),
                first_host_tile: consumer.first_host_tile(),
                device_tiles: consumer.device_tiles(),
                out_of_memory: consumer.out_of_memory().map(str::to_owned),
                reductions: self
                    .backend
                    .map(|(backend, _)| backend.take_in_flight_reductions())
                    .unwrap_or_default(),
            }),
            durations: durations.map(|durations| {
                durations
                    .into_inner()
                    .expect("no thread panicked while noting a tile duration")
            }),
        }
    }
}

/// Records each tile's completion into the run's ledger once the inner
/// consumer's write returned. The ledger exists before the outputs open, and
/// a tile finishes only after its write.
struct LedgerRecording<'a> {
    inner: &'a dyn TileConsumer,
    ledger: &'a LedgerSlot,
}

impl TileConsumer for LedgerRecording<'_> {
    fn consume(&self, job: &TileJob<'_>) -> Result<(), AlgorithmError> {
        self.inner.consume(job)?;
        self.ledger
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .expect("the ledger exists before the first tile completes")
            .record_unit(job.tile().index())
            .map_err(|source| AlgorithmError::Failed {
                algorithm: "resume-ledger".to_string(),
                detail: source.to_string(),
            })
    }

    fn abort(&self) {
        self.inner.abort();
    }

    fn supplies_own_pixels(&self) -> bool {
        self.inner.supplies_own_pixels()
    }
}

/// Serves a pause once when two threads reach it: whoever takes the gate
/// first holds, the other finds the control no longer paused and returns.
fn hold_pause(gate: &Mutex<()>, control: &JobControl, observer: &dyn StageObserver) {
    let _held = gate.lock().unwrap_or_else(PoisonError::into_inner);
    if control.state() == ControlState::PauseRequested {
        observer.paused(control);
    }
}

/// Moves the staged planes into `dir`, where `held` already names them.
fn hold(
    dir: &Path,
    staged_composite: &Path,
    staged_zmap: &Path,
    held: HeldCheckpoint,
) -> Result<HeldCheckpoint, PipelineError> {
    let io = |path: &Path, err: std::io::Error| PipelineError::io_at(path.display(), err);
    std::fs::create_dir_all(dir).map_err(|err| io(dir, err))?;
    std::fs::rename(staged_composite, &held.composite).map_err(|err| io(&held.composite, err))?;
    std::fs::rename(staged_zmap, &held.zmap).map_err(|err| io(&held.zmap, err))?;
    Ok(held)
}

/// Runs `job` to completion, one segment at a time: [`StageObserver::tick`]
/// every [`FuseRequest::poll`] while a segment executes, and
/// [`StageObserver::paused`] (blocking until it returns) whenever a segment
/// reports [`JobOutcome::Paused`] -- the one segment/resume contract every
/// caller drives against, whatever wakes it. A `pause_gate` marks a job that
/// overlaps the alignment: like the align watcher, it reports nothing while a
/// pause is requested.
fn drive_job(
    job: &mut Job<'_>,
    control: &Arc<JobControl>,
    consumer: &dyn TileConsumer,
    observer: &dyn StageObserver,
    poll: Duration,
    feed: Option<&PreviewFeed>,
    pause_gate: Option<&Mutex<()>>,
) -> Result<JobOutcome, TileError> {
    loop {
        let outcome = run_segment(
            job,
            control,
            consumer,
            poll,
            observer,
            feed,
            pause_gate.is_some(),
        )?;
        match outcome {
            JobOutcome::Completed | JobOutcome::Cancelled => return Ok(outcome),
            JobOutcome::Paused => {
                if control.state() == ControlState::CancelRequested {
                    // A cancel raced the pause within the same segment.
                    continue;
                }
                match pause_gate {
                    Some(gate) => hold_pause(gate, control, observer),
                    None => observer.paused(control),
                }
            }
        }
    }
}

/// Runs exactly one [`Job::run`] segment on a scoped thread, polling
/// `control.progress()` onto `observer.tick` from this thread every `poll`,
/// and once more as the segment ends. An `overlapped` job reports nothing
/// while a pause is requested, as the align watcher does: the registrations
/// still finishing would otherwise move the alignment's progress during the
/// hold.
fn run_segment(
    job: &mut Job<'_>,
    control: &Arc<JobControl>,
    consumer: &dyn TileConsumer,
    poll: Duration,
    observer: &dyn StageObserver,
    feed: Option<&PreviewFeed>,
    overlapped: bool,
) -> Result<JobOutcome, TileError> {
    // Span context does not cross onto the segment thread by itself: the
    // stage span current here is captured and re-entered there, so every
    // event the scheduler raises names the stage that drives it.
    let parent = tracing::Span::current();
    let done = AtomicBool::new(false);
    let waiter = std::thread::current();
    let report = || {
        if overlapped && control.state() == ControlState::PauseRequested {
            return;
        }
        observer.tick(&control.progress());
        if let Some(feed) = feed {
            feed.deliver(
                |preview| observer.preview(preview),
                || observer.previews_delivered(),
            );
        }
    };
    std::thread::scope(|scope| {
        let handle = scope.spawn(|| {
            let _parent = parent.enter();
            let _wake = WakeOnDrop::new(&done, waiter);
            job.run(consumer)
        });
        tick_until_done(&done, poll, &report);
        // The last tiles land between the final poll and the job ending.
        report();
        handle.join().expect("job segment thread must not panic")
    })
}

/// Names the lowest-indexed diverged frame and its divergence reason in
/// plain words. States the total number of diverged frames only when more
/// than one diverged.
fn describe_align_failure(alignment: &StackAlignment, frame_names: &[String]) -> String {
    use crate::algorithm::AlignStatus;

    let mut failed = alignment.failed();
    let first = failed
        .next()
        .expect("caller checks failure_count() > 0 before building this message");
    let AlignStatus::Diverged(reason) = first.status else {
        unreachable!("StackAlignment::failed only yields Diverged entries")
    };
    let name = frame_names
        .get(first.frame)
        .map(String::as_str)
        .unwrap_or("<unnamed frame>");
    let phrase = divergence_phrase(reason);
    match failed.count() {
        0 => format!("{name} failed to align: {phrase}"),
        more => format!(
            "{name} failed to align: {phrase} ({} frames total)",
            more + 1
        ),
    }
}

/// Short, user-facing wording for each way a registration can diverge.
fn divergence_phrase(reason: crate::align::DivergenceReason) -> &'static str {
    use crate::align::DivergenceReason;

    match reason {
        DivergenceReason::SingularHessian => "the frame has too little texture to register",
        DivergenceReason::LemmaOneRegion => "no further step would improve the match",
        DivergenceReason::NonInvertibleIncrement => "the computed correction could not be inverted",
        DivergenceReason::CorrelationDecreased => "the match grew worse instead of better",
        DivergenceReason::TooFewValidSamples => "too few pixels overlapped to measure a match",
        DivergenceReason::NonFiniteUpdate => "the computation produced an invalid result",
        DivergenceReason::ValidationFailed => {
            "the alignment does not hold away from the centre of the frame"
        }
        DivergenceReason::WeakMatch => "the best match found is too weak to be the right one",
    }
}

/// An all-identity [`StackAlignment`] over `frame_count` frames -- what a
/// request with no [`AlignRequest`] feeds to [`auto_crop`] and the
/// [`WarpingReader`], so a crop still trims the kernel-radius margin with
/// alignment off, and the reader stays bit-identical to a direct read
/// either way (`WarpingReader`'s own identity short-circuit).
fn identity_alignment_for_crop(frame_count: usize) -> StackAlignment {
    use crate::algorithm::AlignStatus;
    StackAlignment {
        reference: 0,
        policy: ReferencePolicy::Anchor,
        frames: (0..frame_count)
            .map(|i| FrameAlignment {
                frame: i,
                transform: Transform::identity(),
                status: AlignStatus::Converged,
                iterations: 0,
                residual: 1.0,
                fallback: false,
            })
            .collect(),
    }
}

/// A resumable candidate's already-recorded [`StackAlignment`], read
/// directly off a matching `<scratch_base>/resume/*/job.json` (and that
/// same directory's `alignment.json`, when present) so a resumed run can
/// build a correct [`JobRecord`] without first running [`align_stack_with`].
/// A `None` return costs only a missed optimisation -- the caller falls
/// back to computing alignment normally -- never a wrong resume, since
/// nothing downstream trusts this peek's verdict on its own.
fn peek_resumable_alignment(
    scratch_base: &Path,
    fingerprint: &StackFingerprint,
    tile_size: u32,
    levels: u32,
    stack_algorithm: &str,
    stack_params: &ParamValues,
    align_identity: Option<&AlignIdentity>,
) -> Option<Option<StackAlignment>> {
    let (dir, _) = resume_candidates(
        scratch_base,
        fingerprint,
        levels,
        stack_algorithm,
        stack_params,
    )
    .find(|(_, candidate)| {
        candidate.tile_size == tile_size && candidate.align.as_ref() == align_identity
    })?;
    Some(read_alignment(&dir.join("alignment.json")).ok().flatten())
}

/// The tile size of an interrupted run under `<scratch_base>/resume` over the
/// same stack, depth, method and parameters, if there is one.
fn resumed_tile_size(
    scratch_base: &Path,
    fingerprint: &StackFingerprint,
    levels: u32,
    stack_algorithm: &str,
    stack_params: &ParamValues,
) -> Option<u32> {
    resume_candidates(
        scratch_base,
        fingerprint,
        levels,
        stack_algorithm,
        stack_params,
    )
    .next()
    .map(|(_, candidate)| candidate.tile_size)
}

/// The `<scratch_base>/resume/*` directories with a readable job record and a
/// staged composite, for the same stack, depth, method and parameters.
fn resume_candidates<'a>(
    scratch_base: &Path,
    fingerprint: &'a StackFingerprint,
    levels: u32,
    stack_algorithm: &'a str,
    stack_params: &'a ParamValues,
) -> impl Iterator<Item = (PathBuf, JobRecord)> + 'a {
    let entries = std::fs::read_dir(scratch_base.join("resume")).ok();
    entries
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| dir.is_dir())
        .filter_map(|dir| {
            let text = std::fs::read_to_string(dir.join("job.json")).ok()?;
            let candidate = serde_json::from_str::<JobRecord>(&text).ok()?;
            Some((dir, candidate))
        })
        .filter(move |(_, candidate)| {
            candidate.composite_output.exists()
                && &candidate.fingerprint == fingerprint
                && candidate.levels == levels
                && candidate.stack_algorithm == stack_algorithm
                && &candidate.stack_params == stack_params
        })
}

/// Best-effort removal of one run's staging directory and both staged
/// planes. Never fails the caller: a missing directory (the common case) is
/// not itself an error. Called on failure and on success, never on cancel --
/// a cancelled run keeps its staged planes and its ledger so a resume can
/// continue.
fn cleanup_staging(staging: &Path) {
    let _ = std::fs::remove_dir_all(staging);
}

/// The maximum side of the sharpness window [`measure_metrics`] reads --
/// bounded memory, one tile read per source frame.
const LAPVAR_WINDOW: u32 = 2048;

/// The composite's and the sharpest source frame's Laplacian variance over
/// one central window, measured identically on both. Every failure is
/// silence rather than a refusal: a metric that could not be measured must
/// not turn a completed run into a failed one. `gained` reads `sources` with
/// the run's equalization gains applied, so the comparison is against the
/// frames the fuse used.
fn measure_metrics(
    composite: &Path,
    sources: &dyn FrameReader,
    gained: &dyn TileReader,
    workers: usize,
    budget_bytes: u64,
) -> Metrics {
    let Ok(stack) = TiffStack::open_staged(composite) else {
        return Metrics::default();
    };
    let (width, height) = FrameReader::dimensions(&stack);
    let spp = stack.frame(0).samples_per_pixel;
    let side_w = LAPVAR_WINDOW.min(width);
    let side_h = LAPVAR_WINDOW.min(height);
    let window = centered(width, height, side_w, side_h);
    let composite_lapvar = lapvar(&stack, 0, window, spp);

    let spps: Vec<u32> = (0..sources.len())
        .map(|index| sources.frame(index).samples_per_pixel)
        .collect();
    let max_spp = spps.iter().copied().max().unwrap_or(0) as usize;
    let side = (side_w, side_h);
    let workers = metrics_workers(workers, budget_bytes, side, max_spp);
    let max_input_lapvar = max_input_lapvar(
        gained,
        sources.len(),
        sources.dimensions(),
        &spps,
        side,
        workers,
    );

    Metrics {
        composite_lapvar,
        max_input_lapvar,
        lapvar_window: composite_lapvar.map(|_| window),
    }
}

fn centered(width: u32, height: u32, side_w: u32, side_h: u32) -> Rect {
    Rect::new((width - side_w) / 2, (height - side_h) / 2, side_w, side_h)
}

fn lapvar(reader: &dyn TileReader, frame: usize, rect: Rect, spp: u32) -> Option<f64> {
    let mut samples = vec![0u16; rect.width as usize * rect.height as usize * spp as usize];
    lapvar_into(reader, frame, rect, spp, &mut samples)
}

/// [`lapvar`] reading into the front of a caller-owned buffer of at least
/// `rect.width * rect.height * spp` samples.
fn lapvar_into(
    reader: &dyn TileReader,
    frame: usize,
    rect: Rect,
    spp: u32,
    buf: &mut [u16],
) -> Option<f64> {
    let samples = &mut buf[..rect.width as usize * rect.height as usize * spp as usize];
    reader
        .read(ReadReq::plain(frame, rect), ReadBuf::U16(samples))
        .ok()?;
    Some(crate::fuse::metrics::laplacian_variance(
        samples,
        rect.width,
        rect.height,
        spp,
    ))
}

/// Bytes the seal's metrics pool may hold. A host-derived budget has this
/// process's live anonymous memory taken off, read once here, so the pool
/// and what the run already holds stay within the budget together; any other
/// budget is used whole.
fn seal_metrics_budget(budget: HostBudget, probe: &dyn HostProbe) -> u64 {
    if !budget.arms_back_off() {
        return budget.bytes();
    }
    let live = probe.facts().process_rss().unwrap_or(0);
    budget.bytes().saturating_sub(live)
}

/// How many of `workers` metrics threads fit `budget_bytes`, at least one.
/// A worker holds the `u16` window, the `f64` luma plane and the `f64`
/// Laplacian values of [`crate::fuse::metrics::laplacian_variance`].
fn metrics_workers(workers: usize, budget_bytes: u64, side: (u32, u32), max_spp: usize) -> usize {
    let (w, h) = (u64::from(side.0), u64::from(side.1));
    let window = w * h * max_spp as u64 * 2;
    let luma = w * h * 8;
    let values = w.saturating_sub(2) * h.saturating_sub(2) * 8;
    let fit = budget_bytes / (window + luma + values).max(1);
    workers
        .min(usize::try_from(fit).unwrap_or(usize::MAX))
        .max(1)
}

/// The largest [`lapvar_into`] over the central `side` window of every frame
/// of `frame_count` frames of size `frame_dims`, measured on `workers`
/// threads. Frames smaller than the window are not read; frames that fail to
/// read are skipped. `None` when no frame was measured.
fn max_input_lapvar(
    gained: &dyn TileReader,
    frame_count: usize,
    frame_dims: (u32, u32),
    spps: &[u32],
    side: (u32, u32),
    workers: usize,
) -> Option<f64> {
    let (fw, fh) = frame_dims;
    if fw < side.0 || fh < side.1 {
        return None;
    }
    let rect = centered(fw, fh, side.0, side.1);
    let max_spp = spps.iter().copied().max().unwrap_or(0) as usize;
    let buffer_len = side.0 as usize * side.1 as usize * max_spp;
    let measure =
        |buf: &mut Vec<u16>, index: usize| lapvar_into(gained, index, rect, spps[index], buf);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers.max(1))
        .thread_name(|i| format!("focusforge-metrics-{i}"))
        .panic_handler(crate::pool::log_worker_panic)
        .build();
    match pool {
        Ok(pool) => pool.install(|| {
            (0..frame_count)
                .into_par_iter()
                .map_init(|| vec![0u16; buffer_len], measure)
                .flatten()
                .reduce_with(f64::max)
        }),
        Err(_) => {
            let mut buf = vec![0u16; buffer_len];
            (0..frame_count)
                .filter_map(|index| measure(&mut buf, index))
                .reduce(f64::max)
        }
    }
}

/// Compare reader-provided layout fragments and report the outlier against
/// the majority. Ties favor the most-recently-seen group.
pub fn uniform_check(frames: &[(&str, &FrameDesc)]) -> (bool, Option<String>) {
    if frames.len() < 2 {
        return (true, None);
    }

    let mut groups: Vec<(&Vec<String>, usize)> = Vec::new();
    for (_, desc) in frames {
        if let Some(group) = groups
            .iter_mut()
            .find(|(signature, _)| **signature == desc.layout_signature)
        {
            group.1 += 1;
        } else {
            groups.push((&desc.layout_signature, 1));
        }
    }

    if groups.len() == 1 {
        return (true, None);
    }

    let mut majority = groups[0];
    for group in groups.iter().skip(1) {
        if group.1 >= majority.1 {
            majority = *group;
        }
    }
    let majority_sig = majority.0;

    let outlier = frames
        .iter()
        .find(|(_, desc)| &desc.layout_signature != majority_sig)
        .expect("groups.len() > 1 implies at least one non-majority frame");
    let majority_desc = frames
        .iter()
        .find(|(_, desc)| &desc.layout_signature == majority_sig)
        .expect("majority signature came from one of these frames");

    let mut outlier_detail = outlier.1.layout_label.clone();
    for i in 2..outlier.1.layout_signature.len() {
        if outlier.1.layout_signature[i]
            != majority_desc
                .1
                .layout_signature
                .get(i)
                .map(String::as_str)
                .unwrap_or("")
        {
            outlier_detail.push('/');
            outlier_detail.push_str(&outlier.1.layout_signature[i]);
        }
    }

    let detail = format!(
        "{} is {}, others {}",
        outlier.0, outlier_detail, majority_desc.1.layout_label
    );
    (false, Some(detail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{FixedFacts, HostFacts};
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct TickLog(Mutex<Vec<JobProgress>>);

    impl StageObserver for TickLog {
        fn tick(&self, progress: &JobProgress) {
            self.0.lock().unwrap().push(*progress);
        }
    }

    #[test]
    fn progress_ticks_once_after_instant_work() {
        for call in 0..1000 {
            let units = 1 + call % 7;
            let control = JobControl::new();
            let log = TickLog::default();
            with_progress_ticks(&log, &control, Duration::from_millis(1), || {
                control.begin_prepare(units).store(units, Ordering::SeqCst);
            });
            let ticks = log.0.lock().unwrap();
            let last = ticks
                .last()
                .unwrap_or_else(|| panic!("call {call} got no tick"));
            assert_eq!(last.prepare_done, units, "call {call}: last tick's tally");
        }
    }

    #[test]
    fn watcher_ends_with_its_stage() {
        // (a) Work that ends while the watcher waits, under a 5 s poll, gets
        // only the closing tick. The pause lets the watcher reach its wait.
        for units in 1..=7 {
            let control = JobControl::new();
            let log = TickLog::default();
            with_progress_ticks(&log, &control, Duration::from_secs(5), || {
                std::thread::sleep(Duration::from_millis(50));
                control.begin_prepare(units).store(units, Ordering::SeqCst);
            });
            let ticks = log.0.lock().unwrap();
            assert_eq!(ticks.len(), 1, "units {units}: tick count");
            assert_eq!(ticks[0].prepare_done, units, "units {units}: final tally");
        }

        // (b) A finish signalled before the first wait ends the loop untouched.
        let done = AtomicBool::new(true);
        std::thread::current().unpark();
        let mut ticks = 0;
        tick_until_done(&done, Duration::from_secs(5), || ticks += 1);
        assert_eq!(ticks, 0, "finish set before the wait");

        // (c) Unparks while the work runs neither tick nor end the loop.
        let done = AtomicBool::new(false);
        let ended = AtomicBool::new(false);
        let ticks = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                tick_until_done(&done, Duration::from_secs(5), || {
                    ticks.fetch_add(1, Ordering::SeqCst);
                });
                ended.store(true, Ordering::SeqCst);
            });
            for _ in 0..3 {
                waiter.thread().unpark();
                std::thread::yield_now();
            }
            assert!(
                !ended.load(Ordering::SeqCst),
                "spurious unpark ended the loop"
            );
            drop(WakeOnDrop::new(&done, waiter.thread().clone()));
            waiter.join().unwrap();
        });
        assert_eq!(ticks.load(Ordering::SeqCst), 0, "spurious unpark ticked");
        assert!(
            ended.load(Ordering::SeqCst),
            "guard drop did not end the loop"
        );
    }

    #[test]
    fn watcher_ticks_while_work_runs() {
        let units = 9;
        let control = JobControl::new();
        let log = TickLog::default();
        let during = AtomicUsize::new(0);
        with_progress_ticks(&log, &control, Duration::from_millis(20), || {
            let tally = control.begin_prepare(units);
            let deadline = Instant::now() + Duration::from_secs(10);
            while log.0.lock().unwrap().len() < 5 {
                assert!(Instant::now() < deadline, "fewer than five ticks in 10 s");
                std::thread::sleep(Duration::from_millis(1));
            }
            during.store(log.0.lock().unwrap().len(), Ordering::SeqCst);
            tally.store(units, Ordering::SeqCst);
        });
        let ticks = log.0.lock().unwrap();
        let during = during.load(Ordering::SeqCst);
        assert!(during >= 5, "ticks while the work ran");
        assert!(ticks.len() > during, "no closing tick after the work");
        assert!(
            ticks[..during].iter().all(|t| t.prepare_done == 0),
            "in-run ticks saw the tally early"
        );
        assert_eq!(ticks.last().unwrap().prepare_done, units, "closing tally");
    }

    /// In-memory frames whose checkerboard contrast is `amps[frame]`; reads of
    /// the frames in `failing` error out and every read is counted.
    struct Frames {
        amps: Vec<u16>,
        spp: u32,
        failing: Vec<usize>,
        reads: AtomicUsize,
    }

    impl Frames {
        /// Contrast rises to the middle frame.
        fn graded(count: usize, spp: u32) -> Self {
            let amps = (0..count)
                .map(|i| 500 * (1 + i.min(count - 1 - i) as u16))
                .collect();
            Frames {
                amps,
                spp,
                failing: Vec::new(),
                reads: AtomicUsize::new(0),
            }
        }
    }

    impl TileReader for Frames {
        fn read_plain(
            &self,
            frame: usize,
            rect: Rect,
            out: &mut [u16],
        ) -> Result<(), AlgorithmError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.failing.contains(&frame) {
                return Err(AlgorithmError::Failed {
                    algorithm: "test".to_string(),
                    detail: format!("frame {frame} unreadable"),
                });
            }
            let spp = self.spp as usize;
            assert_eq!(out.len(), (rect.width * rect.height) as usize * spp);
            let mut at = 0;
            for y in rect.y..rect.y + rect.height {
                for x in rect.x..rect.x + rect.width {
                    out[at..at + spp].fill(20_000 + self.amps[frame] * ((x + y) % 2) as u16);
                    at += spp;
                }
            }
            Ok(())
        }
    }

    const FRAME: (u32, u32) = (40, 24);
    const SIDE: (u32, u32) = (16, 12);

    fn serial_max(reader: &Frames, count: usize) -> Option<f64> {
        let rect = centered(FRAME.0, FRAME.1, SIDE.0, SIDE.1);
        (0..count)
            .filter_map(|i| lapvar(reader, i, rect, reader.spp))
            .fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))))
    }

    /// What `hash_sources` hashes, in order, while the passes read `reads`
    /// (a `None` closes the report) and `hash` answers each frame.
    fn hash_order(
        count: usize,
        reads: &[Option<usize>],
        mut hash: impl FnMut(usize) -> Result<(), ()> + Send + 'static,
    ) -> Vec<usize> {
        let frames = Frames::graded(count, 3);
        let (paced, order) = FirstRead::new(&frames, count);
        let walker = std::thread::spawn(move || {
            let mut hashed = Vec::new();
            hash_sources(count, order, &AtomicBool::new(false), |frame, _| {
                hashed.push(frame);
                hash(frame)
            });
            hashed
        });
        let mut out = vec![0u16; 4 * 4 * 3];
        let rect = Rect::new(0, 0, 4, 4);
        for read in reads {
            match read {
                Some(frame) => paced
                    .read(ReadReq::plain(*frame, rect), ReadBuf::U16(&mut out))
                    .map(drop)
                    .expect("the test frames read"),
                None => paced.close(),
            }
        }
        paced.close();
        walker.join().expect("the hash walk ends")
    }

    #[test]
    fn source_hash_rides_on_the_first_frame_pass() {
        let reads = [3, 3, 0, 3, 4].map(Some);
        assert_eq!(
            hash_order(5, &reads, |_| Ok(())),
            [3, 0, 4, 1, 2],
            "first reads lead, each frame once, unread frames follow in index order"
        );
        assert_eq!(
            hash_order(5, &[None, Some(3)], |_| Ok(())),
            [0, 1, 2, 3, 4],
            "a report closed before any read leaves the index order"
        );
    }

    #[test]
    fn source_hash_goes_parallel_once_the_fuse_ends() {
        let dir = tempfile::tempdir().expect("scratch directory");
        let contents: Vec<Vec<u8>> = (0..5u8).map(|i| vec![i; 4096 + usize::from(i)]).collect();
        let paths: Vec<_> = contents
            .iter()
            .enumerate()
            .map(|(i, bytes)| {
                let path = dir.path().join(format!("frame-{i}.bin"));
                std::fs::write(&path, bytes).expect("the source is written");
                path
            })
            .collect();
        let (reads, order) = mpsc::channel();
        for frame in [3, 1] {
            reads.send(frame).expect("the walk listens");
        }
        drop(reads);
        let fuse_ended = AtomicBool::new(false);
        let mut walked = Vec::new();
        hash_sources(5, order, &fuse_ended, |frame, parallel| {
            walked.push((frame, parallel, hash_source(&paths[frame], parallel)));
            // The fuse ends while the walk is on its first file.
            fuse_ended.store(true, Ordering::Release);
        });
        let modes: Vec<_> = walked
            .iter()
            .map(|(frame, mode, _)| (*frame, *mode))
            .collect();
        assert_eq!(
            modes,
            [(3, false), (1, true), (0, true), (2, true), (4, true)],
            "a file before the switch is hashed on one thread, one after it in parallel, \
             each once, in read order"
        );
        for (frame, _, hash) in &walked {
            assert_eq!(
                hash.as_deref(),
                Some(blake3::hash(&contents[*frame]).to_hex().as_str()),
                "frame {frame}: both modes give the content hash"
            );
        }
    }

    #[test]
    fn source_hash_thread_continues_past_a_failed_frame() {
        let reads = [3, 0, 4].map(Some);
        assert_eq!(
            hash_order(5, &reads, |frame| if frame == 1 { Err(()) } else { Ok(()) }),
            [3, 0, 4, 1, 2],
            "frame 1 fails and every other frame is still hashed"
        );
    }

    #[test]
    fn develop_share_adds_the_identity_warp_scratch() {
        let reader = Frames::graded(3, 3);
        let mut options = TileSchedulerOptions::explicit_budget(".", 1 << 30);
        options.tile_size = 160;
        let frame = (300, 200);
        let share = |aligned, gpu| develop_tile_share(&options, &reader, frame, 3, aligned, gpu);
        let unwarped = share(false, false);
        assert_eq!(
            unwarped,
            options.tile_bytes(&reader, frame, 3) * pool_threads() as u64
        );
        assert_eq!(share(false, true), unwarped, "no alignment, GPU run");
        assert_eq!(share(true, true), unwarped, "aligned GPU run");
        // u16 samples: the warped samples with coverage, and a source read
        // as large as the destination.
        let destination = 160 * 160;
        let identity_warp = destination * (3 * 2 + 1) + destination * 3 * 2;
        assert_eq!(
            share(true, false),
            unwarped + identity_warp * pool_threads() as u64,
            "aligned CPU run"
        );
    }

    #[test]
    fn parallel_input_metrics_match_the_serial_loop() {
        for count in [1usize, 5, 7] {
            let reader = Frames::graded(count, 3);
            let expected = serial_max(&reader, count).expect("frames measure");
            for workers in [1usize, 4] {
                let got = max_input_lapvar(&reader, count, FRAME, &vec![3; count], SIDE, workers)
                    .expect("frames measure");
                assert_eq!(
                    got.to_bits(),
                    expected.to_bits(),
                    "{count} frames, {workers} workers"
                );
            }
        }
    }

    #[test]
    fn input_metrics_workers_fit_the_host_budget() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        for (side, spp) in [
            ((2048u32, 2048u32), 3usize),
            ((512, 512), 1),
            ((512, 512), 3),
        ] {
            let per_worker = (side.0 as u64 * side.1 as u64 * spp as u64 * 2)
                + side.0 as u64 * side.1 as u64 * 8
                + (side.0 as u64 - 2) * (side.1 as u64 - 2) * 8;
            for budget in [GIB, 64 * MIB, per_worker - 1] {
                for workers in [4usize, 32] {
                    let got = metrics_workers(workers, budget, side, spp);
                    let case = format!("{side:?} spp {spp}, {budget} B, {workers} workers");
                    assert!((1..=workers).contains(&got), "{case}: {got}");
                    if got > 1 {
                        assert!(got as u64 * per_worker <= budget, "{case}: {got}");
                    }
                    if budget < per_worker {
                        assert_eq!(got, 1, "{case}");
                    } else {
                        assert_eq!(
                            got as u64,
                            (budget / per_worker).min(workers as u64),
                            "{case}"
                        );
                    }
                }
            }
        }
        assert_eq!(metrics_workers(32, GIB, (2048, 2048), 3), 11);
        // A live baseline of 400 MiB leaves room for 7 of those 11, and a
        // baseline at or above the budget still leaves 1.
        assert_eq!(metrics_workers(32, GIB - 400 * MIB, (2048, 2048), 3), 7);
        assert_eq!(metrics_workers(32, 0, (2048, 2048), 3), 1);
    }

    #[test]
    fn seal_metrics_budget_takes_the_live_baseline_off_a_host_derived_budget() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        let facts = |rss: Option<u64>| {
            HostFacts::new(64 * GIB, 32 * GIB, None, None, 8).with_process_rss(rss)
        };
        let derived = HostBudget::host_derived(&facts(None)).capped_to(Some(GIB));
        assert!(derived.arms_back_off());
        let budget = |rss: Option<u64>| seal_metrics_budget(derived, &FixedFacts(facts(rss)));
        assert_eq!(budget(Some(400 * MIB)), GIB - 400 * MIB);
        assert_eq!(budget(Some(GIB)), 0);
        assert_eq!(budget(Some(2 * GIB)), 0);
        assert_eq!(budget(None), GIB);

        let explicit = HostBudget::explicit(GIB);
        assert_eq!(
            seal_metrics_budget(explicit, &FixedFacts(facts(Some(400 * MIB)))),
            GIB
        );
    }

    #[test]
    fn input_metrics_skip_a_frame_that_fails_to_read() {
        let mut reader = Frames::graded(5, 3);
        let rect = centered(FRAME.0, FRAME.1, SIDE.0, SIDE.1);
        let second_sharpest = lapvar(&reader, 1, rect, 3).expect("frame 1 measures");
        reader.failing = vec![2];
        for workers in [1usize, 4] {
            let got = max_input_lapvar(&reader, 5, FRAME, &[3; 5], SIDE, workers);
            assert_eq!(got.map(f64::to_bits), Some(second_sharpest.to_bits()));
        }
        reader.failing = (0..5).collect();
        assert_eq!(max_input_lapvar(&reader, 5, FRAME, &[3; 5], SIDE, 4), None);
    }

    #[test]
    fn input_metrics_skip_frames_smaller_than_the_window() {
        for frame in [(SIDE.0 - 1, 24), (40, SIDE.1 - 1)] {
            let reader = Frames::graded(3, 3);
            assert_eq!(max_input_lapvar(&reader, 3, frame, &[3; 3], SIDE, 4), None);
            assert_eq!(reader.reads.load(Ordering::SeqCst), 0, "{frame:?}");
        }
    }

    #[test]
    fn peek_resumable_alignment_skips_a_ledger_missing_raw_identity() {
        let scratch = tempfile::tempdir().expect("scratch directory");
        let composite = scratch.path().join("out.tif");
        std::fs::write(&composite, []).expect("output marker");
        let fingerprint = StackFingerprint {
            frames: vec![FrameFingerprint {
                path: PathBuf::from("frame.tif"),
                file_size: 1,
                image_description: None,
                orientation: 1,
                width: 1,
                height: 1,
                samples_per_pixel: 3,
                strip_offsets: vec![8],
                strip_byte_counts: vec![3],
                raw_identity: None,
            }],
        };
        let record = JobRecord {
            fingerprint: fingerprint.clone(),
            width: 1,
            height: 1,
            samples_per_pixel: 3,
            frame_count: 1,
            tile_size: 64,
            levels: 1,
            stack_algorithm: "test".to_string(),
            stack_params: ParamValues::new(),
            backend: "cpu".to_string(),
            align: None,
            crop: None,
            equalization: None,
            defects: None,
            range_projection_revision: None,
            raw_precision: RawPrecision::default(),
            composite_output: composite,
            zmap_output: None,
        };
        let ledger = scratch.path().join("resume").join("candidate");
        std::fs::create_dir_all(&ledger).expect("ledger directory");
        std::fs::write(
            ledger.join("job.json"),
            serde_json::to_vec(&record).expect("record serializes"),
        )
        .expect("job record writes");

        assert_eq!(
            peek_resumable_alignment(
                scratch.path(),
                &fingerprint,
                64,
                1,
                "test",
                &ParamValues::new(),
                None,
            ),
            Some(None)
        );

        let path = ledger.join("job.json");
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("job record reads"))
                .expect("job record is JSON");
        value["fingerprint"]["frames"][0]
            .as_object_mut()
            .expect("frame is an object")
            .remove("raw_identity");
        std::fs::write(path, serde_json::to_vec(&value).expect("record serializes"))
            .expect("job record writes");

        assert_eq!(
            peek_resumable_alignment(
                scratch.path(),
                &fingerprint,
                64,
                1,
                "test",
                &ParamValues::new(),
                None,
            ),
            None
        );
    }

    #[test]
    fn working_space_names_the_transfer_each_reader_delivers() {
        for (kind, expected) in [
            (ReaderKind::Raw, "encoded-srgb"),
            (ReaderKind::Mmap, "encoded-unknown-transfer"),
            (ReaderKind::Decoded, "encoded-unknown-transfer"),
            (ReaderKind::Jpeg, "encoded-unknown-transfer"),
        ] {
            assert_eq!(working_space(kind), expected, "{kind:?}");
        }
    }

    #[test]
    fn validation_failed_has_its_own_phrase() {
        use crate::align::DivergenceReason;

        let reasons = [
            DivergenceReason::SingularHessian,
            DivergenceReason::LemmaOneRegion,
            DivergenceReason::NonInvertibleIncrement,
            DivergenceReason::CorrelationDecreased,
            DivergenceReason::TooFewValidSamples,
            DivergenceReason::NonFiniteUpdate,
            DivergenceReason::ValidationFailed,
            DivergenceReason::WeakMatch,
        ];
        for (i, &a) in reasons.iter().enumerate() {
            for &b in &reasons[i + 1..] {
                assert_ne!(divergence_phrase(a), divergence_phrase(b), "{a:?} {b:?}");
            }
        }
        let phrase = divergence_phrase(DivergenceReason::ValidationFailed);
        assert!(phrase.contains("away from the centre"), "{phrase}");
        let weak = divergence_phrase(DivergenceReason::WeakMatch);
        assert!(weak.contains("too weak"), "{weak}");
    }

    fn desc(label: &str, signature: &[&str]) -> FrameDesc {
        FrameDesc {
            path: label.into(),
            file_size: 0,
            image_description: None,
            orientation: 1,
            width: 1,
            height: 1,
            samples_per_pixel: 1,
            strip_offsets: Vec::new(),
            strip_byte_counts: Vec::new(),
            raw_identity: None,
            layout_label: signature[..2.min(signature.len())].join("/"),
            layout_signature: signature.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn uniform_check_reports_raw_geometry_in_both_majority_directions_and_ties() {
        let raw = desc("raw", &["raw/dng", "output=8x8"]);
        let tiff = desc("tiff", &["II", "rps=1", "compression=1", "8x8"]);
        let raw_other = desc("raw-other", &["raw/dng", "output=4x3"]);
        for (frames, outlier) in [
            (
                vec![("raw", &raw), ("raw-again", &raw), ("tiff", &tiff)],
                "tiff",
            ),
            (
                vec![("tiff", &tiff), ("tiff-again", &tiff), ("raw", &raw)],
                "raw",
            ),
            (vec![("raw", &raw), ("tiff", &tiff)], "raw"),
            (vec![("tiff", &tiff), ("raw", &raw)], "tiff"),
            (vec![("raw", &raw), ("raw-other", &raw_other)], "raw"),
        ] {
            let (uniform, detail) = uniform_check(&frames);
            assert!(!uniform);
            let detail = detail.expect("mixed layouts have a detail");
            assert!(detail.contains(outlier));
            if outlier == "raw" {
                assert!(detail.contains("output="));
            }
        }
    }

    fn shape(width: u32, height: u32, spp: u32, format: SampleFormat) -> RunShape {
        RunShape {
            width,
            height,
            samples_per_pixel: spp,
            format,
            frames: 3,
            units: 4,
            fingerprint_len: 100,
        }
    }

    #[test]
    fn run_space_overflow_is_an_error() {
        let big = |height| shape(u32::MAX, height, 4, SampleFormat::F32);
        // A plane of u32::MAX four-sample f32 columns still fits a byte count
        // at height 2^28; one more row overflows it. The header is the file
        // header, entry count, 13 entries and next-IFD offset, then the
        // out-of-line bits per sample, padded description and sample format.
        let header = 8 + 2 + 13 * 12 + 4 + 8 + 6 + 8;
        assert_eq!(
            file_len(u32::MAX, 1, 4, SampleFormat::F32, 5),
            Some(header + 16 * u64::from(u32::MAX))
        );
        // Two strip tables of four bytes per row join the header.
        assert_eq!(
            file_len(u32::MAX, 1 << 28, 4, SampleFormat::F32, 5),
            Some(header + 2 * 4 * (1 << 28) + 16 * u64::from(u32::MAX) * (1 << 28))
        );
        for (width, height, spp) in [(u32::MAX, u32::MAX, 3), (u32::MAX, (1 << 28) + 1, 4)] {
            assert_eq!(file_len(width, height, spp, SampleFormat::F32, 5), None);
            let error = run_space(&shape(width, height, spp, SampleFormat::F32), true)
                .expect_err("an overflowing plane must not produce a figure");
            assert!(matches!(error, PipelineError::Input(_)), "{error:?}");
        }
        let fits = run_space(&big(1), true).expect("one row fits");
        assert!(fits.scratch > 16 * u64::from(u32::MAX));
    }

    #[test]
    fn host_workers_respect_frames_and_cap() {
        let host = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        assert_eq!(host_workers(1, 2), 1);
        assert_eq!(host_workers(100_000, usize::MAX), host);
        assert_eq!(host_workers(100_000, 1), 1);
        assert_eq!(host_workers(0, usize::MAX), 1);
    }
}
