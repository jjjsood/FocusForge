// SPDX-License-Identifier: GPL-3.0-only

//! The window's own fuse worker: owns a background thread over
//! `focusforge_core::pipeline::run`, never `focusforge_core::job::Job`
//! directly -- a separate wake source from any other caller (a button, not
//! a signal), the same segment/resume contract.
//!
//! The one module in this crate besides `entry.rs`/`settings_panel.rs`/the
//! canvas files allowed to name `focusforge_core`.

use std::collections::{BTreeSet, HashMap};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak, mpsc};
use std::time::Duration;

use crate::brush::RunningDistance;
use crate::diagnostics::{EditSpanFields, measurement_scope, measurement_scope_with_edit};
use crate::source_previews::PreviewPixels;
use crate::texts::{Text, TextKey};
use focusforge_core::algorithm::{
    AlignAlgorithm, AlignStatus, ReadReq, StackAlgorithm, TileReader,
};
use focusforge_core::align::WarpingReader;
use focusforge_core::defect_repair::DefectSettings;
pub use focusforge_core::display::PreviewKinds;
use focusforge_core::display::{PreviewKind, StagePreview};
use focusforge_core::equalize::{EqualizeSettings, GainReader};
use focusforge_core::gpu::{AlignBackend, TileBackend};
use focusforge_core::io::{
    COMPOSITE_FILENAME, FrameError, FrameReader, TiffStack, ZMAP_FILENAME, open_frame_set_with,
};
pub use focusforge_core::io::{JPEG_EXTENSIONS, PNG_EXTENSIONS, RawPrecision, TIFF_EXTENSIONS};
use focusforge_core::job::StageCache;
use focusforge_core::params::ParamValues;
use focusforge_core::pipeline::{
    self, AlignRequest, AlignSource, FuseOutput, FuseProduct, FuseReport, FuseRequest, RunStage,
    StageObserver,
};
pub use focusforge_core::project::PendingState;
pub use focusforge_core::project::ProjectSnapshot;
pub use focusforge_core::project::export::{
    ExportFormat, ExportOptions, JpegSubsampling, MetadataOptions, PngBits, PngCompression,
    params_for, proposed_export_name,
};
use focusforge_core::project::{self, Project, ProjectError};
use focusforge_core::registry::{self, LookupError};
use focusforge_core::retouch::blend;
use focusforge_core::retouch::blend::Blend;
use focusforge_core::retouch::replay_mode_conditions;
use focusforge_core::tile::SampleFormat;
pub use focusforge_core::tile::{HostBudget, Rect};
use focusforge_core::zmap::{ZMapError, ZMapInfo, ZMapReader};
use focusforge_gpu::blend::Blender;
use focusforge_gpu::harness::LazyAlignBackend;

/// Re-exported so `crate::controller` -- which names no algorithm crate --
/// can hold and drive these through the `job::` path alone.
pub use focusforge_core::align::{Registration, Transform};
pub use focusforge_core::equalize::UNIT_GAIN;
pub use focusforge_core::io::DevelopedStore;
pub use focusforge_core::job::{ControlState, JobControl, JobProgress, JobStage, StageCacheError};
pub use focusforge_core::pipeline::{
    FreeSpaceProbe, FuseOutcome, PipelineError, VolumeShortfall, check_free_space, free_space,
};
pub use focusforge_core::project::entry_colour_index;
pub use focusforge_core::project::strokes_using_in;
pub use focusforge_core::project::{BrushMode, GridMismatch, Op, PixelGrid, StrokeSource};
pub use focusforge_core::project::{
    GONE_KEY, HeldCheckpoint, InMemoryCheckpoint, InMemoryKind, ParentRef, kept_entries, now_unix,
};
pub use focusforge_core::retouch::{
    ModeConditions, RetouchError, footprint, needs_mode_conditions, source_frame, top_source,
};
pub use focusforge_core::update::{
    CheckFailure, HttpReleaseSource, UpdateCheck, check as check_for_update, parse_version,
};
pub use focusforge_core::zmap::{NO_SOURCE, checkpoint_color, source_color};

/// Which operation a failure belongs to, classified from the typed
/// [`PipelineError`] variant rather than from [`JobStage`] or the message
/// text: the control still reads [`JobStage::Align`] well past the align
/// stage itself (crop, staging, the resume ledger and fusion-consumer
/// creation all run under it too), and a raw error string is never parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailedOperation {
    /// The frames could not be opened, or the run's settings were rejected,
    /// before any align or fuse work started.
    Setup,
    Alignment,
    Fusion,
    Save,
}

impl FailedOperation {
    /// The failure toast's own short summary -- never the full error text.
    pub fn summary(self) -> Text {
        Text::new(match self {
            FailedOperation::Setup => TextKey::SetupFailed,
            FailedOperation::Alignment => TextKey::AlignmentFailed,
            FailedOperation::Fusion => TextKey::FusionFailed,
            FailedOperation::Save => TextKey::SaveFailed,
        })
    }
}

/// The words a failed run shows: the notification's title, the project card's
/// stage line and the plain sentence the notification's message opens with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureCopy {
    pub title: Text,
    pub stage: Text,
    pub lead: Text,
}

/// The card stage of a run cancelled while on `phase`: `Stopped while fusing`.
pub fn cancelled_stage(phase: Phase) -> Text {
    Text::new(match phase {
        Phase::Developing => TextKey::CardStoppedDeveloping,
        Phase::Preparing => TextKey::CardStoppedPreparing,
        Phase::Aligning => TextKey::CardStoppedAligning,
        Phase::Fusing => TextKey::CardStoppedFusing,
        Phase::Writing => TextKey::CardStoppedFinishing,
    })
}

/// Title, card stage and lead sentence for a run that failed in `operation`
/// while on `phase`, derived together so they always name the same stage. A
/// setup or alignment failure names that class; any other names the phase,
/// with the align phase read as fusing (crop, staging and the resume ledger
/// run under it). `file` is the run's frame the error names, if any;
/// `disk_full` leads with the full disk instead of the stage, unless a frame
/// is named.
pub fn failure_copy(
    operation: FailedOperation,
    phase: Phase,
    file: Option<&str>,
    disk_full: bool,
) -> FailureCopy {
    use TextKey::*;
    let (title, stopped, stage) = match (operation, phase) {
        (FailedOperation::Setup, _) => (SetupFailed, RunNotStarted, CardFailedSettingUp),
        (FailedOperation::Alignment, _) => {
            (AlignmentFailed, StoppedWhileAlignment, CardFailedAligning)
        }
        (_, Phase::Aligning | Phase::Fusing) => {
            (FusingFailed, StoppedWhileFusing, CardFailedFusing)
        }
        (_, Phase::Developing) => (
            DevelopingFailed,
            StoppedWhileDeveloping,
            CardFailedDeveloping,
        ),
        (_, Phase::Preparing) => (PreparingFailed, StoppedWhilePreparing, CardFailedPreparing),
        (_, Phase::Writing) => (WritingFailed, StoppedWhileWriting, CardFailedWriting),
    };
    let lead = match file {
        Some(file) => Text::new(FrameUnreadable).value(file),
        None if disk_full => Text::new(WorkingFolderDiskFull),
        None => Text::new(stopped),
    };
    FailureCopy {
        title: Text::new(title),
        stage: Text::new(stage),
        lead,
    }
}

impl From<&PipelineError> for FailedOperation {
    fn from(err: &PipelineError) -> Self {
        match err {
            PipelineError::Input(_)
            | PipelineError::Params(_)
            | PipelineError::DiskSpace(_)
            | PipelineError::DiskSpaceQuery { .. } => FailedOperation::Setup,
            PipelineError::Align(_) => FailedOperation::Alignment,
            _ => FailedOperation::Fusion,
        }
    }
}

/// The shell's own view of a fuse run -- the surface's six reachable
/// states.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RunState {
    #[default]
    Idle,
    Running,
    Paused,
    Cancelling,
    Failed(String),
    Fused {
        at: String,
        /// Frames the run's alignment could not register and fused as read.
        unaligned: usize,
    },
    /// Waiting for the live run to settle -- `position` counts the live run
    /// as 1, so the first waiting tab is `2`.
    Queued {
        position: usize,
    },
}

/// Owned data for one fuse run, assembled under the controller lock and
/// moved onto the worker thread -- algorithm ids rather than resolved
/// trait objects, since a `ProjectTab` stores only ids and explicit values.
#[derive(Clone)]
pub struct JobRequest {
    pub frames: Vec<PathBuf>,
    /// Where the finished composite and Z-Map are kept; the run writes no
    /// project.
    pub hold_dir: PathBuf,
    pub scratch_root: PathBuf,
    pub staging_key: String,
    pub fuse_id: String,
    pub fuse_values: ParamValues,
    pub align_id: Option<String>,
    pub align_values: ParamValues,
    pub align_lax: bool,
    pub crop: bool,
    /// What brightness equalization runs with, `None` when off.
    pub equalize: Option<EqualizeSettings>,
    /// What defect repair runs with, `None` when off. The window has no mask
    /// file, so only hot-pixel detection feeds it.
    pub defects: Option<DefectSettings>,
    /// Whether this run may use the headless GPU backend at all -- resolved
    /// against the real device only inside [`spawn`], on the worker thread,
    /// never here.
    pub gpu: bool,
    /// A ceiling on the host-memory budget the run derives; it only lowers
    /// it. `None` leaves the derived budget.
    pub max_host_memory: Option<u64>,
    /// The RAW develop precision the run uses: the tab's project's own.
    pub raw_precision: RawPrecision,
    /// A ceiling on the device budget the first GPU use probes; it only
    /// lowers it, and only the first use in a process takes effect.
    pub max_vram: Option<u64>,
    /// Answers the free-space query before a run; `None` asks the operating
    /// system.
    pub free_space: Option<FreeSpaceProbe>,
}

/// How often the pipeline's poll thread ticks progress -- the window's
/// own frame clock.
pub const POLL: Duration = Duration::from_millis(100);

/// How long the canvas must see no action before a run's interactive
/// admission cap may lift.
pub const INTERACTION_QUIET: Duration = Duration::from_millis(250);

/// The most tiles or registrations a run may hold in flight while the
/// canvas is being used: a quarter of the host's threads, at least one.
pub fn interactive_cap() -> usize {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    (threads / 4).max(1)
}

/// The host budget the frame pane and the edit session each open their
/// readers against.
pub fn host_budget() -> HostBudget {
    HostBudget::host_derived(&focusforge_core::host::snapshot())
}

/// Bytes the developed-frame store of `reader` still has to write: the frames
/// it does not hold yet. `0` for a reader that develops nothing.
pub fn developed_fill_bytes(reader: &dyn FrameReader) -> u64 {
    let frames = reader.len() as u64;
    let total = reader.develop_scratch_bytes().unwrap_or(0);
    let stored = reader.developed_store().map_or(0, |store| store.stored()) as u64;
    (total / frames.max(1)) * frames.saturating_sub(stored)
}

/// Stores `reader`'s frames in `order` under `root` on a thread of its own.
/// The thread holds the reader only while it develops one frame, so dropping
/// the reader ends the pass after the frame in hand; a frame that fails is
/// skipped.
pub fn spawn_developed_fill(reader: &Arc<dyn FrameReader>, root: PathBuf, order: Vec<usize>) {
    let reader = Arc::downgrade(reader);
    std::thread::Builder::new()
        .name("developed-fill".into())
        .spawn(move || {
            for index in order {
                let Some(reader) = reader.upgrade() else {
                    return;
                };
                if let Err(error) = reader.store_developed_frame(&root, index) {
                    tracing::warn!(%error, index, "a frame could not be stored developed");
                }
            }
        })
        .expect("the OS starts the developed-frame fill thread");
}

/// Removes the store directories under `base` of processes that have ended;
/// whether anything is left, which a running process holds.
pub fn holds_live_stores(base: &Path) -> bool {
    remove_orphaned_developed_dirs(base);
    std::fs::read_dir(base).is_ok_and(|mut entries| entries.next().is_some())
}

/// Removes the developed-frame store directories under `base` that belong to
/// a process that has ended; returns how many went.
pub fn remove_orphaned_developed_dirs(base: &Path) -> usize {
    focusforge_core::tile::scratch::remove_orphaned_dirs(base, focusforge_core::host::process_alive)
}

/// Removes the developed-frame store directories under `base` that process
/// `pid` wrote; returns how many went.
pub fn remove_developed_dirs_of(base: &Path, pid: u32) -> usize {
    focusforge_core::tile::scratch::remove_orphaned_dirs(base, |owner| owner != pid)
}

/// The registered algorithms a [`JobRequest`]'s ids name, resolved before
/// any thread starts.
pub struct Algorithms {
    fuse: &'static dyn StackAlgorithm,
    align: Option<&'static dyn AlignAlgorithm>,
}

/// Resolves `request`'s algorithm ids, or the message a refused run shows.
/// An empty id reports why the registry named no default, when it refused.
pub fn resolve_request(request: &JobRequest) -> Result<Algorithms, String> {
    fn lookup<T>(
        id: &str,
        find: fn(&str) -> Result<T, LookupError>,
        default: fn() -> Result<T, LookupError>,
    ) -> Result<T, String> {
        find(id).map_err(|err| match default() {
            Err(refusal) if id.is_empty() => refusal.to_string(),
            _ => err.to_string(),
        })
    }
    Ok(Algorithms {
        fuse: lookup(
            &request.fuse_id,
            registry::find_stack,
            registry::default_stack,
        )?,
        align: match &request.align_id {
            Some(id) => Some(lookup(id, registry::find_align, registry::default_align)?),
            None => None,
        },
    })
}

/// Resolves whether a run of `fuse_id` may use the headless GPU backend, and
/// a one-line account of the choice either way. `gpu = false` reports the
/// policy without probing an adapter; a device already lost earlier this
/// session falls back to the host rather than reusing it. `max_vram` caps the
/// device budget when this call is the first to probe it.
pub fn resolve_backend(
    fuse_id: &str,
    gpu: bool,
    max_vram: Option<u64>,
) -> (Option<&'static dyn TileBackend>, String) {
    if !gpu {
        return (
            None,
            "fusion backend: cpu — GPU processing is off".to_string(),
        );
    }
    let data_dir = focusforge_diagnostics::data_dir_from_env();
    let (backend, message) = match focusforge_gpu::harness::backend_for(
        fuse_id,
        focusforge_gpu::DeviceRequest::Measured,
        max_vram,
        data_dir.as_deref(),
    ) {
        Ok(chosen) => chosen,
        Err(message) => (None, message),
    };
    match backend {
        Some(backend) if backend.device_lost() => (
            None,
            "fusion backend: cpu — the GPU device was lost earlier in this session".to_string(),
        ),
        Some(backend) => (
            Some(backend as &'static dyn TileBackend),
            format!("fusion backend: gpu — {message}"),
        ),
        None if message.is_empty() => (
            None,
            format!("fusion backend: cpu — {fuse_id} has no GPU implementation"),
        ),
        None => (None, format!("fusion backend: cpu — {message}")),
    }
}

/// Moves `request` onto a worker thread and runs it to completion through
/// `focusforge_core::pipeline::run` with `algorithms` (from
/// [`resolve_request`]), reporting through `observer`. Resolves the
/// processing backend first thing on this thread ([`resolve_backend`]), so
/// the first adapter probe never runs on the UI thread, and opens the stage
/// cache under the run's scratch root so an unchanged alignment is reused
/// (a cache that cannot open is logged and the run goes uncached). Returns the join
/// handle; the caller is expected to read progress through `observer` rather
/// than by joining eagerly.
pub fn spawn(
    request: JobRequest,
    algorithms: Algorithms,
    control: Arc<JobControl>,
    observer: Arc<GuiObserver>,
) -> std::thread::JoinHandle<Result<FuseOutcome, PipelineError>> {
    spawn_after(request, algorithms, control, observer, || {})
}

/// [`spawn`] after a caller-owned background barrier. The barrier runs on
/// this worker before backend probing and never blocks the UI thread.
pub fn spawn_after(
    request: JobRequest,
    algorithms: Algorithms,
    control: Arc<JobControl>,
    observer: Arc<GuiObserver>,
    before: impl FnOnce() + Send + 'static,
) -> std::thread::JoinHandle<Result<FuseOutcome, PipelineError>> {
    std::thread::spawn(move || {
        before();
        let (backend, backend_line) =
            resolve_backend(&request.fuse_id, request.gpu, request.max_vram);
        tracing::info!("{backend_line}");
        observer.set_backend_line(backend_line);
        let align_backend = resolve_align_backend(&request, &algorithms, &observer);
        let stage_cache = match StageCache::open(&request.scratch_root) {
            Ok(cache) => Some(cache),
            Err(err) => {
                tracing::warn!("alignment cache unavailable, running uncached: {err}");
                None
            }
        };
        let fuse_request = fuse_request(request, &algorithms, backend, align_backend);
        pipeline::run(
            &fuse_request,
            observer.as_ref(),
            control,
            stage_cache.as_ref(),
        )
    })
}

#[cfg(test)]
mod stage_tests {
    use super::*;

    const EXTENT: Rect = Rect::new(0, 0, 100, 60);

    fn progress(units_done: usize) -> JobProgress {
        JobProgress {
            stage: JobStage::Fuse,
            units_done,
            unit_total: 8,
            align_done: 0,
            align_total: 0,
            prepare_done: 0,
            prepare_total: 0,
            develop_done: 0,
            develop_total: 0,
        }
    }

    /// Eight tiles over [`EXTENT`], row-major: four columns of 32 px with a
    /// 4 px last one, two rows of 32 and 28 px.
    fn tiles() -> Arc<[Rect]> {
        let columns = [(0, 32), (32, 32), (64, 32), (96, 4)];
        let rows = [(0, 32), (32, 28)];
        rows.iter()
            .flat_map(|&(y, height)| {
                columns
                    .iter()
                    .map(move |&(x, width)| Rect::new(x, y, width, height))
            })
            .collect()
    }

    /// A 10 x 6 preview of [`EXTENT`] whose `fused` tiles are opaque, each
    /// pixel `value` grey.
    fn preview(kind: PreviewKind, fused: &[usize], value: u8) -> StagePreview {
        let tiles = tiles();
        let mut rgba = vec![0u8; 10 * 6 * 4];
        for &i in fused {
            let t = tiles[i];
            for y in t.y / 10..(t.y + t.height) / 10 {
                for x in t.x / 10..(t.x + t.width) / 10 {
                    let at = (y * 10 + x) as usize * 4;
                    rgba[at..at + 4].copy_from_slice(&[value, value, value, 255]);
                }
            }
        }
        StagePreview {
            kind,
            width: 10,
            height: 6,
            rgba,
            extent: EXTENT,
            tiles,
        }
    }

    fn image(view: Option<StageView>) -> StageImage {
        match view {
            Some(StageView::Picture(image)) => image,
            other => panic!("expected an image, got {other:?}"),
        }
    }

    fn front(image: &StageImage) -> Vec<Rect> {
        image
            .tiles
            .iter()
            .filter(|mark| mark.front)
            .map(|mark| mark.rect)
            .collect()
    }

    #[test]
    fn stage_front_is_the_tiles_fused_since_the_previous_preview() {
        let observer = GuiObserver::with_previews(
            PreviewKinds {
                aligned_frame: false,
                composite: true,
                heat: true,
            },
            HeatRamp::default(),
        );
        let tiles = tiles();
        let view = || image(observer.stage_view(Some(&progress(2)), false));

        // Two tiles fuse in one preview, one of them in the ragged last column.
        observer.preview(&preview(PreviewKind::Composite, &[0, 3], 90));
        observer.preview(&preview(PreviewKind::Heat, &[0, 3], 255));
        observer.previews_delivered();
        let first = view();
        assert_eq!(front(&first), vec![tiles[0], tiles[3]]);
        let unfused = first.tiles.iter().filter(|mark| !mark.front).count();
        assert_eq!(unfused, 6, "every tile not fused yet keeps its grid mark");
        let ramp = HeatRamp::default().colour(255);
        assert_eq!(
            first.pixels.rgba[..4],
            [ramp[0], ramp[1], ramp[2], 255],
            "a front tile shows its heat"
        );

        // The next preview fused nothing new: the front is empty.
        observer.preview(&preview(PreviewKind::Composite, &[0, 3], 90));
        observer.previews_delivered();
        let second = view();
        assert!(front(&second).is_empty());
        assert_eq!(second.tiles.len(), 6);
        assert_eq!(second.pixels.rgba[..4], [90, 90, 90, 255]);

        // A later preview marks only what it added.
        observer.preview(&preview(PreviewKind::Composite, &[0, 3, 7], 90));
        observer.previews_delivered();
        assert_eq!(front(&view()), vec![tiles[7]]);
    }

    #[test]
    fn fuse_stage_replaces_the_aligned_frame_with_the_fusing_phase_at_once() {
        let observer = GuiObserver::with_previews(PreviewKinds::default(), HeatRamp::default());
        observer.stage(RunStage::Prepare {
            frames: 2,
            units: 2,
            source: focusforge_core::pipeline::PrepareSource::Computed,
        });
        observer.stage(RunStage::Fuse);
        assert_eq!(
            progress_phase(observer.last_progress().as_ref()),
            Phase::Fusing,
            "no Preparing snapshot is left between alignment and the first fuse tick"
        );
    }

    #[test]
    fn developing_raw_frames_shows_the_preparing_card() {
        let observer = GuiObserver::with_previews(PreviewKinds::default(), HeatRamp::default());
        observer.stage(RunStage::Develop { frames: 3 });
        let developing = observer.last_progress();
        assert_eq!(progress_phase(developing.as_ref()), Phase::Developing);
        assert!(matches!(
            observer.stage_view(developing.as_ref(), false),
            Some(StageView::Placeholder { title, .. }) if title == PREPARING.0
        ));
    }

    /// Sharpness stops shaped like the theme's: near black through warm
    /// colours to near white.
    const THEME_STOPS: [[u8; 3]; 5] = [
        [0x08, 0x08, 0x08],
        [0x2A, 0x18, 0x10],
        [0xC8, 0x5F, 0x28],
        [0xE8, 0x76, 0x3A],
        [0xF2, 0xF2, 0xF2],
    ];

    #[test]
    fn heat_table_is_the_ramp_colour_of_every_value() {
        for ramp in [HeatRamp::default(), HeatRamp::new(THEME_STOPS)] {
            let table = ramp.table();
            for value in 0..=255u8 {
                assert_eq!(
                    table[usize::from(value)],
                    ramp.colour(value),
                    "value {value} of {ramp:?}"
                );
            }
        }
    }

    /// A heat preview whose `fused` tiles are opaque, every pixel a
    /// different value offset by `seed`.
    fn varying_heat(fused: &[usize], seed: u8) -> StagePreview {
        let mut heat = preview(PreviewKind::Heat, fused, 0);
        for (i, pixel) in heat.rgba.chunks_exact_mut(4).enumerate() {
            if pixel[3] == 255 {
                let value = (i as u8).wrapping_mul(37).wrapping_add(seed);
                pixel[..3].fill(value);
            }
        }
        heat
    }

    /// The stage image for `composite` with its `front` tiles
    /// showing `heat`, coloured by `ramp` pixel by pixel: opaque where the
    /// heat is, transparent where it is not.
    fn composed(
        ramp: &HeatRamp,
        composite: &StagePreview,
        front: &[usize],
        heat: Option<&StagePreview>,
    ) -> Vec<u8> {
        let heated = |i: usize| match heat {
            Some(h) if h.rgba[i * 4 + 3] == 255 => {
                let [r, g, b] = ramp.colour(h.rgba[i * 4]);
                [r, g, b, 255]
            }
            _ => [0; 4],
        };
        let tiles = tiles();
        let mut image = composite.rgba.clone();
        for &t in front {
            let t = tiles[t];
            for y in t.y / 10..(t.y + t.height) / 10 {
                for x in t.x / 10..(t.x + t.width) / 10 {
                    let i = (y * 10 + x) as usize;
                    image[i * 4..i * 4 + 4].copy_from_slice(&heated(i));
                }
            }
        }
        image
    }

    #[test]
    fn stage_composed_once_per_delivery_matches_the_ramp_reference() {
        let ramp = HeatRamp::new(THEME_STOPS);
        let kinds = PreviewKinds {
            aligned_frame: false,
            composite: true,
            heat: true,
        };
        let observer = GuiObserver::with_previews(kinds, ramp);
        let tiles = tiles();
        let view = || observer.stage_view(Some(&progress(2)), false);
        let check = |label: &str,
                     composite: &StagePreview,
                     fused: &[usize],
                     front: &[usize],
                     heat: Option<&StagePreview>| {
            let shown = image(view());
            let pixels = composed(&ramp, composite, front, heat);
            assert!(shown.pixels.rgba == pixels, "{label}: stage image");
            let marks: Vec<StageTileMark> = (0..8)
                .filter(|i| front.contains(i) || !fused.contains(i))
                .map(|i| StageTileMark {
                    rect: tiles[i],
                    front: front.contains(&i),
                })
                .collect();
            assert_eq!(shown.tiles, marks, "{label}: tile marks");
        };
        let card = || matches!(view(), Some(StageView::Placeholder { .. }));

        // Heat before the first composite is dropped.
        observer.preview(&varying_heat(&[0], 1));
        observer.previews_delivered();
        assert!(card(), "heat alone composes nothing without a composite");

        // A composite alone: front tiles stay transparent without heat.
        let first = preview(PreviewKind::Composite, &[0, 3], 90);
        observer.preview(&first);
        assert!(card(), "nothing shows before the delivery ends");
        observer.previews_delivered();
        check("composite alone", &first, &[0, 3], &[0, 3], None);

        // A composite then heat in one delivery.
        let second = preview(PreviewKind::Composite, &[0, 3, 5], 120);
        let heat = varying_heat(&[0, 3, 5], 7);
        observer.preview(&second);
        check("after the composite", &first, &[0, 3], &[0, 3], None);
        observer.preview(&heat);
        check("after the heat", &first, &[0, 3], &[0, 3], None);
        observer.previews_delivered();
        check("composite and heat", &second, &[0, 3, 5], &[5], Some(&heat));

        // Heat alone recolours the same front.
        let later_heat = varying_heat(&[0, 3, 5, 6], 50);
        observer.preview(&later_heat);
        check(
            "before heat alone ends",
            &second,
            &[0, 3, 5],
            &[5],
            Some(&heat),
        );
        observer.previews_delivered();
        check("heat alone", &second, &[0, 3, 5], &[5], Some(&later_heat));

        // A composite alone keeps the latest heat; tile 7 has none.
        let third = preview(PreviewKind::Composite, &[0, 3, 5, 7], 60);
        observer.preview(&third);
        observer.previews_delivered();
        check(
            "composite after heat",
            &third,
            &[0, 3, 5, 7],
            &[7],
            Some(&later_heat),
        );
    }

    #[test]
    fn heat_ramp_hits_its_stops() {
        let stops = [
            [0x08, 0x08, 0x08],
            [0x2A, 0x18, 0x10],
            [0xC8, 0x5F, 0x28],
            [0xE8, 0x76, 0x3A],
            [0xF2, 0xF2, 0xF2],
        ];
        let ramp = HeatRamp::new(stops);
        assert_eq!(ramp.colour(0), stops[0]);
        assert_eq!(ramp.colour(255), stops[4]);
        for (value, stop) in [(77u8, 1), (158, 2), (209, 3)] {
            let got = ramp.colour(value);
            for c in 0..3 {
                let off = got[c].abs_diff(stops[stop][c]);
                assert!(
                    off <= 2,
                    "value {value} channel {c}: {got:?} vs {:?}",
                    stops[stop]
                );
            }
        }
        let halfway = ramp.colour(38);
        for c in 0..3 {
            let (a, b) = (i16::from(stops[0][c]), i16::from(stops[1][c]));
            assert!(
                (i16::from(halfway[c]) - (a + b) / 2).abs() <= 2,
                "linear between the first two stops: {halfway:?}"
            );
        }
    }

    #[test]
    fn landing_fade_matches_the_stage_primitives_motion() {
        let theme = include_str!("../../ui/ui/theme.slint");
        assert!(theme.contains("motion-slow: reduce-motion ? 0ms : 400ms;"));
        assert_eq!(LANDING_FADE, Duration::from_millis(400));
        let primitive = include_str!("../../ui/ui/components/ff_stage_view.slint");
        assert!(primitive.contains("duration: Theme.motion-slow;"));
    }

    #[test]
    fn out_of_memory_notice_reaches_the_notice_list() {
        let observer = GuiObserver::new();
        let line = "GPU ran out of device memory in fuse; tiles in flight 4 → 2; every tile fused on the device";
        StageObserver::notice(&observer, line);
        assert_eq!(observer.notices(), [(None, line.to_string())]);
        assert_eq!(observer.rerun_reason(), None);
    }
}

#[cfg(test)]
mod spawn_tests {
    use std::sync::{Arc, mpsc};

    use super::{FailedOperation, Phase, failure_copy, unaligned_notice};
    use super::{GuiObserver, JobControl, JobRequest, PipelineError, resolve_request, spawn_after};
    use crate::texts::{Text, TextKey, english};

    #[test]
    fn failure_copy_keys_title_and_lead_for_every_operation_and_phase() {
        use TextKey::*;
        let phases = [
            Phase::Developing,
            Phase::Preparing,
            Phase::Aligning,
            Phase::Fusing,
            Phase::Writing,
        ];
        for operation in [
            FailedOperation::Setup,
            FailedOperation::Alignment,
            FailedOperation::Fusion,
            FailedOperation::Save,
        ] {
            for phase in phases {
                let (title, stopped, stage) = match (operation, phase) {
                    (FailedOperation::Setup, _) => {
                        (SetupFailed, RunNotStarted, CardFailedSettingUp)
                    }
                    (FailedOperation::Alignment, _) => {
                        (AlignmentFailed, StoppedWhileAlignment, CardFailedAligning)
                    }
                    (_, Phase::Developing) => (
                        DevelopingFailed,
                        StoppedWhileDeveloping,
                        CardFailedDeveloping,
                    ),
                    (_, Phase::Preparing) => {
                        (PreparingFailed, StoppedWhilePreparing, CardFailedPreparing)
                    }
                    (_, Phase::Writing) => (WritingFailed, StoppedWhileWriting, CardFailedWriting),
                    (_, Phase::Aligning | Phase::Fusing) => {
                        (FusingFailed, StoppedWhileFusing, CardFailedFusing)
                    }
                };
                let copy = failure_copy(operation, phase, None, false);
                assert_eq!(copy.title, Text::new(title), "{operation:?} in {phase:?}");
                assert_eq!(copy.lead, Text::new(stopped), "{operation:?} in {phase:?}");
                assert_eq!(copy.stage, Text::new(stage), "{operation:?} in {phase:?}");
                let named = failure_copy(operation, phase, Some("{0}.tif"), false);
                assert_eq!(named.title, Text::new(title));
                assert_eq!(named.lead, Text::new(FrameUnreadable).value("{0}.tif"));
            }
        }
    }

    #[test]
    fn the_unaligned_notice_names_the_count() {
        assert_eq!(unaligned_notice(0), None);
        for (count, words) in [(1, "1 frame not aligned"), (4, "4 frames not aligned")] {
            let notice = unaligned_notice(count).expect("unaligned frames raise a notice");
            assert_eq!(notice, Text::new(TextKey::FramesNotAligned).count(count));
            assert_eq!(english(&notice), words);
        }
    }

    #[test]
    fn spawn_after_keeps_backend_and_cache_work_behind_the_background_barrier() {
        let directory = tempfile::tempdir().unwrap();
        let scratch_root = directory.path().join("cache");
        let request = JobRequest {
            frames: Vec::new(),
            hold_dir: directory.path().join("held"),
            scratch_root: scratch_root.clone(),
            staging_key: "source-previews".into(),
            fuse_id: focusforge_core::registry::default_stack()
                .unwrap()
                .id()
                .to_string(),
            fuse_values: Default::default(),
            align_id: None,
            align_values: Default::default(),
            align_lax: false,
            crop: false,
            equalize: None,
            defects: None,
            gpu: false,
            max_host_memory: Some(1024 * 1024),
            raw_precision: Default::default(),
            max_vram: None,
            free_space: None,
        };
        let algorithms = resolve_request(&request).unwrap();
        let observer = Arc::new(GuiObserver::new());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let caller = std::thread::current().id();
        let worker = spawn_after(
            request,
            algorithms,
            JobControl::new(),
            Arc::clone(&observer),
            move || {
                entered_tx.send(std::thread::current().id()).unwrap();
                release_rx.recv().unwrap();
            },
        );
        let barrier_thread = entered_rx.recv().unwrap();
        let backend_before_release = observer.backend_line();
        let cache_before_release = scratch_root.exists();
        release_tx.send(()).unwrap();
        let result = worker.join().unwrap();

        assert_ne!(barrier_thread, caller);
        assert_eq!(backend_before_release, None);
        assert!(!cache_before_release);
        assert!(observer.backend_line().is_some());
        assert!(scratch_root.exists());
        assert!(matches!(result, Err(PipelineError::Input(_))));
    }
}

/// Empties the stage cache under `scratch_root` and returns how many entries
/// it held. Nothing else under the scratch root is touched.
pub fn clear_stage_cache(scratch_root: &Path) -> Result<usize, StageCacheError> {
    StageCache::open(scratch_root)?.clear()
}

/// The pipeline request a window run makes of `request`, with the backends
/// [`resolve_backend`] and [`resolve_align_backend`] chose.
pub fn fuse_request(
    request: JobRequest,
    algorithms: &Algorithms,
    backend: Option<&'static dyn TileBackend>,
    align_backend: Option<&'static dyn AlignBackend>,
) -> FuseRequest {
    let align = algorithms.align.map(|algorithm| AlignRequest {
        algorithm,
        explicit: request.align_values,
        lax: request.align_lax,
    });
    FuseRequest {
        frames: request.frames,
        output: FuseOutput::Hold(request.hold_dir),
        scratch_root: request.scratch_root,
        staging_key: request.staging_key,
        algorithm: algorithms.fuse,
        explicit: request.fuse_values,
        align,
        crop: request.crop,
        equalize: request.equalize,
        defects: request.defects,
        tile_size: None,
        max_host_memory: request.max_host_memory,
        backend,
        align_backend,
        resume: false,
        cache: true,
        poll: POLL,
        free_space: request.free_space,
        raw_precision: request.raw_precision,
    }
}

/// The accelerator an align stage may use: the lazy GPU backend when GPU
/// processing is on and the aligner has a GPU path, unless its device was
/// lost earlier this session. The adapter comes up only when a level is
/// large enough to offload.
pub(crate) fn align_accelerator(
    algorithm_id: &str,
    gpu: bool,
    max_vram: Option<u64>,
) -> Option<&'static LazyAlignBackend> {
    if !gpu {
        return None;
    }
    let (lazy, _) =
        focusforge_gpu::harness::align_backend_for(algorithm_id, false, max_vram, |line| {
            tracing::info!("{line}")
        });
    let lazy = lazy?;
    if lazy.lost() {
        tracing::info!("alignment backend: cpu — the GPU device was lost earlier in this session");
        return None;
    }
    Some(lazy)
}

/// The accelerator a run's align stage may use; the observer reads the
/// adapter's name back for the run's alignment summary.
pub fn resolve_align_backend(
    request: &JobRequest,
    algorithms: &Algorithms,
    observer: &GuiObserver,
) -> Option<&'static dyn AlignBackend> {
    let algorithm = algorithms.align?;
    let lazy = align_accelerator(algorithm.id(), request.gpu, request.max_vram)?;
    observer.set_align_adapter(lazy.adapter());
    Some(lazy)
}

/// Where the heat ramp's five colour stops sit, as fractions of the 8-bit
/// heat value.
const HEAT_STOP_POSITIONS: [f32; 5] = [0.0, 0.30, 0.62, 0.82, 1.0];

/// The sharpness ramp: five colours at fixed positions, linear in between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeatRamp([[u8; 3]; 5]);

impl HeatRamp {
    pub fn new(stops: [[u8; 3]; 5]) -> Self {
        HeatRamp(stops)
    }

    /// The ramp colour of an 8-bit heat value.
    pub fn colour(&self, value: u8) -> [u8; 3] {
        let at = f32::from(value) / 255.0;
        let upper = HEAT_STOP_POSITIONS
            .iter()
            .position(|&stop| at <= stop)
            .unwrap_or(4)
            .max(1);
        let (lo, hi) = (HEAT_STOP_POSITIONS[upper - 1], HEAT_STOP_POSITIONS[upper]);
        let t = ((at - lo) / (hi - lo)).clamp(0.0, 1.0);
        std::array::from_fn(|c| {
            let (a, b) = (f32::from(self.0[upper - 1][c]), f32::from(self.0[upper][c]));
            (a + (b - a) * t).round() as u8
        })
    }

    /// [`Self::colour`] of every 8-bit heat value, indexed by the value.
    fn table(&self) -> [[u8; 3]; 256] {
        std::array::from_fn(|value| self.colour(value as u8))
    }
}

/// A heat ramp that runs from black to white until the theme's stops arrive.
impl Default for HeatRamp {
    fn default() -> Self {
        HeatRamp([[0; 3], [77; 3], [158; 3], [209; 3], [255; 3]])
    }
}

/// What the Composite pane shows for a live run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageView {
    Picture(StageImage),
    /// No image yet: a card with a title and one line.
    Placeholder {
        title: TextKey,
        body: &'static str,
    },
}

/// One stage image with its overlays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageImage {
    /// The pane label; `AppController::stage_view` names the aligned frame.
    pub label: Text,
    /// The index of the aligned frame the image shows, `None` for the composite.
    pub frame: Option<usize>,
    pub pixels: Arc<PreviewPixels>,
    /// Where the image sits, in the displayed image's pixels.
    pub extent: Rect,
    /// Every tile that is not fused yet or is on the front, in output
    /// coordinates; empty while aligning and writing.
    pub tiles: Vec<StageTileMark>,
    /// The image is fading out over the composite it stood in for.
    pub fading: bool,
}

/// A tile the stage view marks: not fused yet, or fused since the previous
/// composite preview (`front`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageTileMark {
    pub rect: Rect,
    pub front: bool,
}

const PREPARING: (TextKey, &str) = (TextKey::StageCardPreparing, "");
const ALIGNMENT_REUSED: (TextKey, &str) = (TextKey::StageCardAligned, "");
const FUSING: (TextKey, &str) = (TextKey::PhaseFusing, "");

/// How long the landing fade takes; the stage view's `animate` uses
/// `Theme.motion-slow`, the same 400 ms.
pub const LANDING_FADE: Duration = Duration::from_millis(400);

/// The composite and heat previews of one run, composed for display.
struct CompositeStage {
    complete: Arc<PreviewPixels>,
    extent: Rect,
    tiles: Arc<[Rect]>,
    fused: Vec<bool>,
    front: Vec<bool>,
    heat: Option<Vec<u8>>,
    image: Arc<PreviewPixels>,
}

/// The preview pixels a run holds, latest of each kind.
#[derive(Default)]
struct StageImages {
    aligned: Option<(usize, Arc<PreviewPixels>, Rect)>,
    /// The composed stage the pane shows.
    composite: Option<CompositeStage>,
    /// The composite and heat of the delivery in progress, composed into
    /// `composite` when it ends.
    pending: Option<CompositeStage>,
    pending_heat: Option<Vec<u8>>,
}

/// `rect` (output coordinates over `extent`) in the pixels of a `width` x
/// `height` preview, as `(x0, y0, x1, y1)`.
fn preview_rect(rect: Rect, extent: Rect, width: u32, height: u32) -> (usize, usize, usize, usize) {
    let scale = |v: u32, size: u32, over: u32| {
        (u64::from(v) * u64::from(size) / u64::from(over.max(1))) as usize
    };
    (
        scale(rect.x, width, extent.width),
        scale(rect.y, height, extent.height),
        scale(rect.x + rect.width, width, extent.width).min(width as usize),
        scale(rect.y + rect.height, height, extent.height).min(height as usize),
    )
}

impl CompositeStage {
    /// The stage of `preview`, without heat; its front is what fused since
    /// `previous`.
    fn new(preview: &StagePreview, previous: Option<&CompositeStage>) -> Self {
        let (width, height) = (preview.width, preview.height);
        let fused: Vec<bool> = preview
            .tiles
            .iter()
            .map(|tile| {
                let centre = Rect::new(tile.x + tile.width / 2, tile.y + tile.height / 2, 1, 1);
                let (x, y, _, _) = preview_rect(centre, preview.extent, width, height);
                let (x, y) = (x.min(width as usize - 1), y.min(height as usize - 1));
                preview.rgba[(y * width as usize + x) * 4 + 3] == 255
            })
            .collect();
        let was_fused =
            |i: usize| previous.is_some_and(|p| p.fused.get(i).copied().unwrap_or(false));
        let front = fused
            .iter()
            .enumerate()
            .map(|(i, &now)| now && !was_fused(i))
            .collect();
        CompositeStage {
            complete: Arc::new(PreviewPixels {
                width,
                height,
                rgba: preview.rgba.clone(),
            }),
            extent: preview.extent,
            tiles: Arc::clone(&preview.tiles),
            fused,
            front,
            heat: None,
            image: Arc::new(PreviewPixels {
                width: 1,
                height: 1,
                rgba: vec![0; 4],
            }),
        }
    }

    /// Rebuilds the composed image from the composite and the latest
    /// heat: front tiles show their heat, or nothing without it.
    /// `colours` is the heat ramp's [`HeatRamp::table`].
    fn compose(&mut self, colours: &[[u8; 3]; 256]) {
        let (width, height) = (self.complete.width, self.complete.height);
        let heat_at = |heat: &[u8], i: usize| {
            (heat.len() == self.complete.rgba.len() && heat[i * 4 + 3] == 255)
                .then(|| colours[usize::from(heat[i * 4])])
        };
        let mut rgba = self.complete.rgba.clone();
        for (tile, _) in self
            .tiles
            .iter()
            .zip(&self.front)
            .filter(|(_, front)| **front)
        {
            let (x0, y0, x1, y1) = preview_rect(*tile, self.extent, width, height);
            for y in y0..y1 {
                for x in x0..x1 {
                    let i = y * width as usize + x;
                    let heated = self.heat.as_deref().and_then(|h| heat_at(h, i));
                    let [r, g, b] = heated.unwrap_or([0; 3]);
                    let a = if heated.is_some() { 255 } else { 0 };
                    rgba[i * 4..i * 4 + 4].copy_from_slice(&[r, g, b, a]);
                }
            }
        }
        self.image = Arc::new(PreviewPixels {
            width,
            height,
            rgba,
        });
    }
}

/// Test-only: holds a run before it aligns and then at each aligned frame it
/// shows, until a pass is granted for that point, so the stage view can be
/// read there.
#[derive(Debug, Default)]
pub struct AlignHold {
    passes: AtomicUsize,
    reached: AtomicUsize,
}

impl AlignHold {
    /// Lets the run past one hold point.
    pub fn pass(&self) {
        self.passes.fetch_add(1, Ordering::SeqCst);
    }

    /// Lets the run past every hold point from here on.
    pub fn open(&self) {
        self.passes.store(usize::MAX, Ordering::SeqCst);
    }

    fn wait(&self) {
        let point = self.reached.fetch_add(1, Ordering::SeqCst);
        while self.passes.load(Ordering::SeqCst) <= point {
            std::thread::sleep(POLL);
        }
    }
}

/// The GUI's [`StageObserver`]: no terminal, no signal -- `paused` parks on
/// a condvar until [`GuiObserver::resume`] or the control itself is
/// cancelled, and every tick is stashed for `AppController::job_view` to
/// read on the window's own poll timer rather than pushed anywhere.
pub struct GuiObserver {
    last_progress: Mutex<Option<JobProgress>>,
    pause_gate: Mutex<bool>,
    condvar: Condvar,
    /// [`resolve_backend`]'s own account of this run's processing backend,
    /// set once from the worker thread before the pipeline starts.
    backend_line: Mutex<Option<String>>,
    /// Every [`StageObserver::notice`] and [`StageObserver::frame_notice`]
    /// the run raised, in order, with the frame index a frame notice names.
    notices: Mutex<Vec<(Option<usize>, String)>>,
    /// Where the align backend names the adapter once a level opens it; unset
    /// for a run with no accelerator on offer.
    align_adapter: OnceLock<&'static OnceLock<String>>,
    /// Test-only hold on the align stage.
    align_hold: OnceLock<Arc<AlignHold>>,
    /// Why the align stage reran on the CPU, when it did.
    rerun_reason: Mutex<Option<String>>,
    kinds: PreviewKinds,
    /// The heat ramp's colour of every 8-bit heat value.
    heat_colours: [[u8; 3]; 256],
    images: Mutex<StageImages>,
}

impl GuiObserver {
    pub fn new() -> Self {
        Self::with_previews(PreviewKinds::default(), HeatRamp::default())
    }

    /// An observer that asks the run for the `kinds` of preview and holds
    /// them for [`Self::stage_view`], heat coloured by `ramp`.
    pub fn with_previews(kinds: PreviewKinds, ramp: HeatRamp) -> Self {
        GuiObserver {
            kinds,
            heat_colours: ramp.table(),
            images: Mutex::new(StageImages::default()),
            last_progress: Mutex::new(None),
            pause_gate: Mutex::new(false),
            condvar: Condvar::new(),
            backend_line: Mutex::new(None),
            notices: Mutex::new(Vec::new()),
            align_adapter: OnceLock::new(),
            align_hold: OnceLock::new(),
            rerun_reason: Mutex::new(None),
        }
    }

    fn record_notice(&self, frame: Option<usize>, message: &str) {
        tracing::warn!("{message}");
        // The CPU rerun reaches the user through the alignment toast, so it
        // stays out of the run's own notice list.
        if let Some(reason) = message.strip_suffix(pipeline::ALIGN_RERUN_NOTICE) {
            *self
                .rerun_reason
                .lock()
                .expect("no thread panicked while holding the rerun lock") =
                Some(reason.to_string());
            return;
        }
        self.notices
            .lock()
            .expect("no thread panicked while holding the notices lock")
            .push((frame, message.to_string()));
    }

    /// The notices the pipeline raised so far, in order.
    pub fn notices(&self) -> Vec<(Option<usize>, String)> {
        self.notices
            .lock()
            .expect("no thread panicked while holding the notices lock")
            .clone()
    }

    /// Why the align stage reran on the CPU after its accelerator failed;
    /// `None` when it did not.
    pub fn rerun_reason(&self) -> Option<String> {
        self.rerun_reason
            .lock()
            .expect("no thread panicked while holding the rerun lock")
            .clone()
    }

    pub(crate) fn set_align_hold(&self, hold: Arc<AlignHold>) {
        let _ = self.align_hold.set(hold);
    }

    fn wait_at_align_hold(&self) {
        if let Some(hold) = self.align_hold.get() {
            hold.wait();
        }
    }

    fn set_align_adapter(&self, adapter: &'static OnceLock<String>) {
        let _ = self.align_adapter.set(adapter);
    }

    fn stage_images(&self) -> std::sync::MutexGuard<'_, StageImages> {
        self.images
            .lock()
            .expect("no thread panicked while holding the stage image lock")
    }

    /// What the Composite pane shows for the run at `progress`: the image of
    /// its stage, a card when the stage has none and the tab has no composite
    /// (`has_composite` false), `None` when the old composite stays.
    pub fn stage_view(
        &self,
        progress: Option<&JobProgress>,
        has_composite: bool,
    ) -> Option<StageView> {
        let card =
            |(title, body)| (!has_composite).then_some(StageView::Placeholder { title, body });
        let Some(progress) = progress else {
            return card(PREPARING);
        };
        let images = self.stage_images();
        let image = |frame, pixels: &Arc<PreviewPixels>, extent, tiles| {
            Some(StageView::Picture(StageImage {
                label: Text::new(TextKey::PaneComposite),
                frame,
                pixels: Arc::clone(pixels),
                extent,
                tiles,
                fading: false,
            }))
        };
        match progress_phase(Some(progress)) {
            Phase::Developing | Phase::Preparing => card(PREPARING),
            Phase::Aligning => match &images.aligned {
                Some((frame, pixels, extent)) => image(Some(*frame), pixels, *extent, Vec::new()),
                None if progress.align_total == 0 => card(ALIGNMENT_REUSED),
                None => card(PREPARING),
            },
            Phase::Writing => match &images.composite {
                Some(c) => image(None, &c.complete, c.extent, Vec::new()),
                None => card(FUSING),
            },
            Phase::Fusing => match &images.composite {
                Some(c) => {
                    let tiles = (0..c.tiles.len())
                        .filter(|&i| c.front[i] || !c.fused[i])
                        .map(|i| StageTileMark {
                            rect: c.tiles[i],
                            front: c.front[i],
                        })
                        .collect();
                    image(None, &c.image, c.extent, tiles)
                }
                None => card(FUSING),
            },
        }
    }

    /// The complete mosaic the run ended with; `None` when no composite
    /// preview arrived.
    pub fn final_stage(&self) -> Option<StageImage> {
        let images = self.stage_images();
        let c = images.composite.as_ref()?;
        Some(StageImage {
            label: Text::new(TextKey::PaneComposite),
            frame: None,
            pixels: Arc::clone(&c.complete),
            extent: Rect {
                x: 0,
                y: 0,
                ..c.extent
            },
            tiles: Vec::new(),
            fading: false,
        })
    }

    /// The most recent [`JobProgress`] snapshot `tick` recorded, or `None`
    /// before the first one.
    pub fn last_progress(&self) -> Option<JobProgress> {
        *self
            .last_progress
            .lock()
            .expect("no thread panicked while holding the progress lock")
    }

    /// [`resolve_backend`]'s line for this run, once [`spawn`] has resolved
    /// it -- `None` before that point.
    pub fn backend_line(&self) -> Option<String> {
        self.backend_line
            .lock()
            .expect("no thread panicked while holding the backend-line lock")
            .clone()
    }

    pub(crate) fn set_backend_line(&self, line: String) {
        *self
            .backend_line
            .lock()
            .expect("no thread panicked while holding the backend-line lock") = Some(line);
    }

    /// Wakes a parked [`StageObserver::paused`] call -- what the toolbar's
    /// resume button calls after clearing the control.
    pub fn resume(&self) {
        let mut gate = self
            .pause_gate
            .lock()
            .expect("no thread panicked while holding the pause gate");
        *gate = true;
        self.condvar.notify_all();
    }
}

impl Default for GuiObserver {
    fn default() -> Self {
        Self::new()
    }
}

impl StageObserver for GuiObserver {
    fn device_choice(&self, device: bool, line: &str) {
        let path = if device { "gpu" } else { "cpu" };
        // A device verdict keeps the adapter clause of the line the run resolved.
        let adapter = self
            .backend_line()
            .filter(|_| device)
            .and_then(|resolved| {
                let (_, clause) = resolved.split_once("adapter selected: ")?;
                Some(format!(
                    "adapter selected: {}; ",
                    clause.rsplit_once("; ")?.0
                ))
            })
            .unwrap_or_default();
        let account = format!("fusion backend: {path} — {adapter}{line}");
        self.set_backend_line(account);
    }

    fn stage(&self, stage: RunStage) {
        if matches!(
            stage,
            RunStage::Fuse
                | RunStage::Align {
                    source: AlignSource::Cached | AlignSource::Resumed,
                    ..
                }
        ) {
            self.stage_images().aligned = None;
        }
        // The first Develop and Prepare snapshots are recorded here, so the
        // bar shows the frame total before the engine's first tick. A cached
        // alignment never ticks, so its stage is recorded here too; a computed
        // one ticks on its own, with a real total. Fuse is recorded at once,
        // so the cleared aligned frame is followed by the Fusing card, never
        // by a stale Preparing one before the first fuse tick.
        let snapshot = |stage, prepare_total, develop_total| JobProgress {
            stage,
            units_done: 0,
            unit_total: 0,
            align_done: 0,
            align_total: 0,
            prepare_done: 0,
            prepare_total,
            develop_done: 0,
            develop_total,
        };
        if matches!(
            stage,
            RunStage::Align {
                source: AlignSource::Computed,
                ..
            }
        ) {
            self.wait_at_align_hold();
        }
        match stage {
            RunStage::Develop { frames } => self.tick(&snapshot(JobStage::Develop, 0, frames)),
            RunStage::Prepare { units, .. } => self.tick(&snapshot(JobStage::Prepare, units, 0)),
            RunStage::Align {
                source: AlignSource::Cached,
                ..
            } => self.tick(&snapshot(JobStage::Align, 0, 0)),
            RunStage::Fuse => self.tick(&snapshot(JobStage::Fuse, 0, 0)),
            _ => {}
        }
    }

    fn notice(&self, message: &str) {
        self.record_notice(None, message);
    }

    fn preview_kinds(&self) -> PreviewKinds {
        self.kinds
    }

    fn preview(&self, preview: &StagePreview) {
        let mut images = self.stage_images();
        match preview.kind {
            PreviewKind::AlignedFrame { frame } => {
                let pixels = PreviewPixels {
                    width: preview.width,
                    height: preview.height,
                    rgba: preview.rgba.clone(),
                };
                images.aligned = Some((frame, Arc::new(pixels), preview.extent));
                drop(images);
                self.wait_at_align_hold();
            }
            PreviewKind::Composite => {
                images.pending = Some(CompositeStage::new(preview, images.composite.as_ref()));
            }
            PreviewKind::Heat => images.pending_heat = Some(preview.rgba.clone()),
        }
    }

    /// Composes the delivery's composite and heat once and shows the result.
    /// A new composite keeps the latest heat; heat with no composite yet is
    /// dropped.
    fn previews_delivered(&self) {
        let mut images = self.stage_images();
        let heat = images.pending_heat.take();
        let shown = images.composite.take();
        let mut stage = match (images.pending.take(), shown) {
            (Some(mut stage), shown) => {
                stage.heat = heat.or_else(|| shown.and_then(|s| s.heat));
                stage
            }
            (None, Some(mut shown)) if heat.is_some() => {
                shown.heat = heat;
                shown
            }
            (None, shown) => {
                images.composite = shown;
                return;
            }
        };
        stage.compose(&self.heat_colours);
        images.composite = Some(stage);
    }

    fn frame_notice(&self, frame: usize, message: &str) {
        self.record_notice(Some(frame), message);
    }

    fn tick(&self, progress: &JobProgress) {
        *self
            .last_progress
            .lock()
            .expect("no thread panicked while holding the progress lock") = Some(*progress);
    }

    fn paused(&self, control: &JobControl) {
        let mut gate = self
            .pause_gate
            .lock()
            .expect("no thread panicked while holding the pause gate");
        *gate = false;
        while !*gate {
            let (guard, timeout) = self
                .condvar
                .wait_timeout(gate, POLL)
                .expect("no thread panicked while holding the pause gate");
            gate = guard;
            if timeout.timed_out() && control.state() != ControlState::PauseRequested {
                // A resume can clear the control and set the gate between
                // the driver's state read and this call's own gate reset
                // above -- a lost wake-up, caught within one more `POLL`
                // rather than parking on a gate nothing will ever set.
                return;
            }
        }
    }
}

/// The run's own phases, in order. A phase declares its words and whether it
/// counts frames ([`Phase::frames`]) -- the one place either is decided, so a
/// phase added later needs only an arm here. The fuse phase counts tiles,
/// which [`progress_text`] renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Developing,
    Preparing,
    Aligning,
    Fusing,
    Writing,
}

impl Phase {
    /// The phase as the bottom bar heads it.
    pub fn heading(self) -> Text {
        Text::new(match self {
            Phase::Developing => TextKey::PhaseDeveloping,
            Phase::Preparing => TextKey::PhasePreparing,
            Phase::Aligning => TextKey::PhaseAligning,
            Phase::Fusing => TextKey::PhaseFusing,
            Phase::Writing => TextKey::PhaseFinishing,
        })
    }

    /// `Some((done, total))` while `self` counts work and `progress`
    /// carries a non-zero total for it, `None` otherwise -- a cached or
    /// resumed alignment included, since its total is `0`. `Developing`,
    /// `Preparing` and `Aligning` are the phases with a frame total; the
    /// Preparing count is in strips read (frames for a RAW source), the
    /// others in frames. `Fusing` counts tiles, not frames, so it is `None`
    /// here.
    pub fn frames(self, progress: &JobProgress) -> Option<(usize, usize)> {
        match self {
            Phase::Developing if progress.develop_total > 0 => {
                Some((progress.develop_done, progress.develop_total))
            }
            Phase::Preparing if progress.prepare_total > 0 => {
                Some((progress.prepare_done, progress.prepare_total))
            }
            Phase::Aligning if progress.align_total > 0 => {
                Some((progress.align_done, progress.align_total))
            }
            _ => None,
        }
    }
}

/// Which [`Phase`] `progress` is on: `Developing` while the engine reports
/// the up-front RAW develop pass, `Preparing` while it reports the
/// brightness preparation, `Aligning` while it reports the align stage,
/// `Writing` once every unit of the fuse stage is done (the seal, which the
/// engine reports as no stage of its own -- `JobStage` has no seal stage),
/// `Fusing` otherwise -- including no progress at all yet.
pub fn progress_phase(progress: Option<&JobProgress>) -> Phase {
    match progress {
        Some(p) if p.stage == JobStage::Develop => Phase::Developing,
        Some(p) if p.stage == JobStage::Prepare => Phase::Preparing,
        Some(p) if p.stage == JobStage::Align => Phase::Aligning,
        Some(p) if p.unit_total > 0 && p.units_done >= p.unit_total => Phase::Writing,
        _ => Phase::Fusing,
    }
}

/// The stage word the bar shows for `state`/`progress`: the running phase's
/// heading (`progress` picks it, via `progress_phase`), the held, failed or
/// queued state, or a completed run's time.
pub fn stage_word(state: &RunState, progress: Option<&JobProgress>) -> Text {
    match state {
        RunState::Paused => Text::new(TextKey::RunPaused),
        RunState::Cancelling => Text::new(TextKey::RunCancelling),
        RunState::Failed(_) => Text::new(TextKey::RunFailed),
        RunState::Idle => Text::plain(""),
        RunState::Fused { at, .. } => Text::new(TextKey::RunFusedAt).value(at.as_str()),
        RunState::Queued { position } => Text::new(TextKey::RunQueued).value(position.to_string()),
        RunState::Running => progress_phase(progress).heading(),
    }
}

/// The notice a kept run with unregistered frames raises, `None` for none.
pub fn unaligned_notice(unaligned: usize) -> Option<Text> {
    (unaligned > 0).then(|| Text::new(TextKey::FramesNotAligned).count(unaligned))
}

/// The toolbar's own run-state vocabulary for `state`: a completed run reads
/// as idle again, since its own transport is a fresh `Fuse stack`.
pub fn toolbar_run_state(state: &RunState) -> &'static str {
    match state {
        RunState::Idle | RunState::Fused { .. } => "idle",
        RunState::Running => "running",
        RunState::Paused => "paused",
        RunState::Cancelling => "cancelling",
        RunState::Failed(_) => "failed",
        RunState::Queued { .. } => "queued",
    }
}

/// `FFProgressBar`'s own tone vocabulary (`"running" | "held" | "failed"`)
/// for `state`.
pub fn bar_tone(state: &RunState) -> &'static str {
    match state {
        RunState::Running => "running",
        RunState::Failed(_) => "failed",
        _ => "held",
    }
}

/// Whether a worker thread is still doing something for `state` -- what
/// gates the settings panel's whole-panel disable and the bridge's own poll
/// timer.
pub fn is_live(state: &RunState) -> bool {
    matches!(
        state,
        RunState::Running | RunState::Paused | RunState::Cancelling
    )
}

/// The phase this run is on, derived through the same `progress_phase`
/// classification [`stage_word`] uses -- never fabricated from a state the
/// engine did not report.
pub fn current_phase(state: &RunState, progress: Option<&JobProgress>) -> Option<Phase> {
    match state {
        RunState::Idle => None,
        RunState::Paused
        | RunState::Cancelling
        | RunState::Failed(_)
        | RunState::Fused { .. }
        | RunState::Queued { .. } => None,
        RunState::Running => Some(progress_phase(progress)),
    }
}

/// How far the current phase of a running job is.
enum Step {
    Count(usize, usize),
    Reused,
    Percent(usize),
    None,
}

/// `Count` while the current phase counts frames and `progress` carries a
/// total for it ([`Phase::frames`]), `Percent` of the tiles fused while the
/// fuse stage reports a tile total, `Reused` while the align stage has no
/// total (the alignment is served from the stage cache), `None` for any other
/// name-only phase (`Writing`, a fuse stage with no total yet), outside a
/// running state, or with no progress to derive a phase from.
fn step(state: &RunState, progress: Option<&JobProgress>) -> Step {
    let (Some(phase), Some(p)) = (current_phase(state, progress), progress) else {
        return Step::None;
    };
    match (phase, phase.frames(p)) {
        (_, Some((done, total))) => Step::Count(done, total),
        (Phase::Aligning, None) => Step::Reused,
        (Phase::Fusing, None) if p.unit_total > 0 => {
            Step::Percent(p.units_done * 100 / p.unit_total)
        }
        _ => Step::None,
    }
}

/// The bottom bar's step-text slot: the frame count, the percent of tiles
/// fused or the reuse word of a running job, empty when there is none.
pub fn progress_text(state: &RunState, progress: Option<&JobProgress>) -> Text {
    match step(state, progress) {
        Step::Count(done, total) => Text::new(TextKey::StepOf)
            .value(done.to_string())
            .value(total.to_string()),
        Step::Reused => Text::new(TextKey::StepReused),
        Step::Percent(percent) => Text::new(TextKey::StepPercent).value(percent.to_string()),
        Step::None => Text::plain(""),
    }
}

/// The run's phase line for a card or overlay meta text: the phase, with its
/// frame count, percent of tiles fused or reuse word when it has a step to
/// show. `None` outside `Running` -- a name-only phase still returns `Some`, so
/// it never falls back to some other line.
pub fn phase_line(state: &RunState, progress: Option<&JobProgress>) -> Option<Text> {
    use TextKey::*;
    if !matches!(state, RunState::Running) {
        return None;
    }
    let counted = |key, done: usize, total: usize| {
        Text::new(key)
            .value(done.to_string())
            .value(total.to_string())
    };
    Some(match (progress_phase(progress), step(state, progress)) {
        (Phase::Developing, Step::Count(done, total)) => counted(LineDevelopingStep, done, total),
        (Phase::Developing, _) => Text::new(LineDeveloping),
        (Phase::Preparing, Step::Count(done, total)) => counted(LinePreparingStep, done, total),
        (Phase::Preparing, _) => Text::new(LinePreparing),
        (Phase::Aligning, Step::Count(done, total)) => counted(LineAligningStep, done, total),
        (Phase::Aligning, _) => Text::new(LineAligningReused),
        (Phase::Fusing, Step::Percent(percent)) => {
            Text::new(LineFusingPercent).value(percent.to_string())
        }
        (Phase::Fusing, _) => Text::new(LineFusing),
        (Phase::Writing, _) => Text::new(LineFinishing),
    })
}

/// The bar's fill fraction: during the develop pass,
/// `develop_done / develop_total`; during the prepare stage,
/// `prepare_done / prepare_total`; during a computed align stage,
/// `align_done / align_total`, restarting from zero once the fuse stage
/// begins; otherwise `units_done / unit_total` of the fuse job. `0.0` before
/// the first unit, during a cached align stage, or with no run at all.
pub fn bar_fraction(progress: Option<&JobProgress>) -> f32 {
    match progress {
        Some(p) if p.stage == JobStage::Develop && p.develop_total > 0 => {
            p.develop_done as f32 / p.develop_total as f32
        }
        Some(p) if p.stage == JobStage::Prepare && p.prepare_total > 0 => {
            p.prepare_done as f32 / p.prepare_total as f32
        }
        Some(p) if p.stage == JobStage::Align && p.align_total > 0 => {
            p.align_done as f32 / p.align_total as f32
        }
        Some(p) if p.unit_total > 0 => p.units_done as f32 / p.unit_total as f32,
        _ => 0.0,
    }
}

/// A failure preparing a tab's plane cache directory, or one of the two
/// planes `focusforge_core` materializes into it.
#[derive(Debug, thiserror::Error)]
pub enum PlaneCacheError {
    #[error("failed to prepare the plane cache: {0}")]
    Cache(#[from] std::io::Error),
    #[error(transparent)]
    Project(#[from] ProjectError),
}

/// Where a project's materialized composite/Z-Map TIFFs live for the
/// canvas, under `scratch_root`: keyed by a short hash of its own `.ffp`
/// path, since two tabs can share a project name.
pub fn plane_cache_dir(scratch_root: &Path, project_path: &Path) -> PathBuf {
    scratch_root.join("planes").join(format!(
        "{:016x}",
        crate::controller::path_digest(project_path)
    ))
}

/// The file a checkpoint's plane directory holds once its planes are
/// complete; it is written last.
const PLANES_MARKER_FILENAME: &str = "planes.complete";

/// The marker naming `checkpoint`, its Z-Map blob and the byte lengths of
/// its composite and of its Z-Map, or `none` when it has none.
fn planes_marker(
    checkpoint: &project::Checkpoint,
    composite: &Path,
    zmap: &Path,
) -> std::io::Result<String> {
    let composite = std::fs::metadata(composite)?.len();
    let zmap = std::fs::metadata(zmap).map_or_else(|_| "none".to_string(), |m| m.len().to_string());
    Ok(format!(
        "{}\n{}\n{composite}\n{zmap}\n",
        checkpoint.id, checkpoint.zmap_blob
    ))
}

/// The directory holding checkpoint `id`'s planes in the project's plane cache.
pub fn checkpoint_plane_dir(scratch_root: &Path, project_path: &Path, id: &str) -> PathBuf {
    plane_cache_dir(scratch_root, project_path).join(id)
}

/// Checkpoint `id`'s own composite and Z-Map paths in the project's plane
/// cache: one directory per checkpoint, so showing another row never
/// overwrites the planes already on screen.
fn checkpoint_plane_paths(
    scratch_root: &Path,
    project_path: &Path,
    id: &str,
) -> (PathBuf, PathBuf) {
    let dir = checkpoint_plane_dir(scratch_root, project_path, id);
    (dir.join(COMPOSITE_FILENAME), dir.join(ZMAP_FILENAME))
}

/// What a saved checkpoint needs before the canvas can show it.
pub enum CheckpointPlanes {
    /// Its composite, on disk, and its Z-Map when one is cached.
    Ready(PathBuf, Option<PathBuf>),
    /// Not cached yet: [`render_checkpoint_planes`] must run first, off the
    /// event-loop thread, since it decompresses planes and an op-bearing
    /// checkpoint re-hashes every source.
    NeedsRender,
}

/// Checkpoint `id`'s cached planes while its marker names this checkpoint and
/// Z-Map blob and the files' byte lengths, the Z-Map carried when recorded;
/// any other entry answers [`CheckpointPlanes::NeedsRender`], or is refused
/// when the project file it would render from is gone. A checkpoint with ops
/// is refused, as its render is, on a missing or changed source frame. Reads
/// metadata and the marker only, never a plane.
pub fn cached_checkpoint_planes(
    project: &Project,
    scratch_root: &Path,
    id: &str,
) -> Result<CheckpointPlanes, PlaneCacheError> {
    let checkpoint = project.history().get(id)?;
    let (composite, zmap) = checkpoint_plane_paths(scratch_root, project.path(), id);
    let found = std::fs::read_to_string(composite.with_file_name(PLANES_MARKER_FILENAME));
    let expected = planes_marker(checkpoint, &composite, &zmap);
    if !matches!((found, expected), (Ok(found), Ok(expected)) if found == expected) {
        std::fs::metadata(project.path())?;
        return Ok(CheckpointPlanes::NeedsRender);
    }
    project::check_checkpoint_sources(project, id)?;
    let zmap = zmap.exists().then_some(zmap);
    Ok(CheckpointPlanes::Ready(composite, zmap))
}

/// Renders checkpoint `id` of `project` into its plane cache, over the
/// project reopened on the calling thread. An op-bearing
/// checkpoint re-hashes its sources on every call and refuses on any
/// missing or changed frame, and its source frames open under `memory_cap`.
/// A Z-Map that fails to materialize is logged and answered as `None`: the
/// composite is the image, the map only analysis. The marker
/// [`cached_checkpoint_planes`] trusts is removed first and written last.
pub fn render_checkpoint_planes(
    project: &ProjectSnapshot,
    scratch_root: &Path,
    id: &str,
    memory_cap: Option<u64>,
) -> Result<(PathBuf, Option<PathBuf>), PlaneCacheError> {
    let mut project = project.open()?;
    let (composite, zmap) = checkpoint_plane_paths(scratch_root, project.path(), id);
    let develop_root = scratch_root.join("developed");
    let zmap = write_checkpoint_planes(
        &mut project,
        id,
        &composite,
        zmap,
        memory_cap,
        &develop_root,
    )?;
    Ok((composite, zmap))
}

#[cfg(feature = "test-hooks")]
/// Renders entry `index` of the unsaved list `held` to `path`, over
/// `project` when the tab has one, developing its stroke frames under
/// `develop_root`. Composite only: the Z-Map is `None`.
pub fn render_held_checkpoint_planes(
    project: Option<&ProjectSnapshot>,
    held: &[InMemoryCheckpoint],
    index: usize,
    path: &Path,
    memory_cap: Option<u64>,
    develop_root: &Path,
) -> Result<(PathBuf, Option<PathBuf>), PlaneCacheError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut project = project.map(ProjectSnapshot::open).transpose()?;
    project::render_unsaved_checkpoint(
        held,
        index,
        project.as_mut(),
        path,
        memory_cap,
        Some(develop_root),
    )?;
    Ok((path.to_path_buf(), None))
}

fn write_checkpoint_planes(
    project: &mut Project,
    id: &str,
    composite: &Path,
    zmap: PathBuf,
    memory_cap: Option<u64>,
    develop_root: &Path,
) -> Result<Option<PathBuf>, PlaneCacheError> {
    if let Some(dir) = composite.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let marker = composite.with_file_name(PLANES_MARKER_FILENAME);
    match std::fs::remove_file(&marker) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
        _ => {}
    }
    project::render_checkpoint(project, id, composite, memory_cap, Some(develop_root))?;
    let checkpoint = project.history().get(id)?.clone();
    let materialized = match project::materialize_zmap(project, &checkpoint, &zmap) {
        Ok(()) => Some(zmap.clone()),
        Err(err) => {
            tracing::warn!(
                project = %project.path().display(),
                checkpoint = id,
                error = %err,
                "the Z-Map could not be read; the overlay is unavailable for this checkpoint"
            );
            let _ = std::fs::remove_file(&zmap);
            None
        }
    };
    let partial = marker.with_extension("partial");
    std::fs::write(&partial, planes_marker(&checkpoint, composite, &zmap)?)?;
    std::fs::rename(&partial, &marker)?;
    Ok(materialized)
}

/// One `"missing: <path>"` / `"changed: <path> (found at <path>)"` detail
/// line cut down to its state and the frame's file name, which a pane-wide
/// line would otherwise elide.
fn frame_line(line: &str) -> Text {
    let Some((state, rest)) = line.split_once(": ") else {
        return Text::plain(line);
    };
    let path = rest.split(" (found at ").next().unwrap_or(rest);
    let name = crate::images::file_name(Path::new(path));
    Text::plain(format!("{state}: {name}"))
}

/// The right pane's text for a checkpoint it cannot show, one entry per
/// line: a heading, then each missing or changed frame. Never names the
/// checkpoint.
pub fn render_refusal_lines(err: &PlaneCacheError) -> Vec<Text> {
    match err {
        PlaneCacheError::Project(ProjectError::RenderSourcesUnavailable { detail, .. }) => {
            std::iter::once(Text::new(TextKey::PaneCheckpointSourcesUnavailable))
                .chain(detail.lines().map(frame_line))
                .collect()
        }
        _ => {
            eprintln!("failed to render a checkpoint: {err}");
            vec![Text::new(TextKey::PaneCheckpointUnavailable)]
        }
    }
}

/// A checkpoint render worker's result as the controller keeps it: the
/// planes, or the right pane's refusal lines. A panicked worker refuses with
/// the generic line rather than leaving its row pending.
pub fn render_outcome(
    result: std::thread::Result<Result<(PathBuf, Option<PathBuf>), PlaneCacheError>>,
) -> Result<(PathBuf, Option<PathBuf>), Vec<Text>> {
    match result {
        Ok(rendered) => rendered.map_err(|err| render_refusal_lines(&err)),
        Err(_) => {
            eprintln!("a checkpoint render panicked");
            Err(vec![Text::new(TextKey::PaneCheckpointUnavailable)])
        }
    }
}

/// What the export modal writes: the tab's current position, resolved on
/// the calling thread so the worker needs nothing but this and a
/// destination.
pub enum ExportSource {
    /// A saved checkpoint: reopens `project` and calls
    /// [`project::export_checkpoint`].
    Saved {
        project: ProjectSnapshot,
        id: String,
    },
    /// A held row's own state -- not yet in any `.ffp`: exports its
    /// composite through [`project::export_held`], with no project; the
    /// reference frame is read only for its metadata.
    Held(HeldCheckpoint),
    /// The active tab's strokes not yet saved, over its current row's
    /// composite: exported through [`project::export_pending`]. A stroke
    /// painted from a checkpoint reads it from `project`; `None` opens none.
    Pending {
        state: project::PendingState,
        project: Option<ProjectSnapshot>,
    },
}

/// [`export_position`]'s own error: a project or render failure.
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error(transparent)]
    Project(#[from] ProjectError),
}

/// Writes `source`'s image to `path` as the default TIFF (16-bit
/// uncompressed, EXIF and ICC on) -- the export modal's own worker body,
/// run off the UI thread. A held row's or a pending state's export changes
/// nothing about the project: no checkpoint is written and no `.ffp`
/// touched. Frames that strokes paint from are developed under
/// `develop_root`.
pub fn export_position(
    source: ExportSource,
    path: &Path,
    options: &project::export::ExportOptions,
    metadata: &project::export::MetadataOptions,
    develop_root: &Path,
) -> Result<(), ExportError> {
    match source {
        ExportSource::Saved { project, id } => {
            let mut project = project.open()?;
            project::export_checkpoint(
                &mut project,
                &id,
                path,
                options,
                metadata,
                Some(develop_root),
            )?;
        }
        ExportSource::Held(held) => {
            project::export_held(&held, path, options, metadata)?;
        }
        ExportSource::Pending { state, project } => {
            let mut project = project.as_ref().map(ProjectSnapshot::open).transpose()?;
            project::export_pending(
                &state,
                project.as_mut(),
                path,
                options,
                metadata,
                Some(develop_root),
            )?;
        }
    }
    Ok(())
}

/// An export worker's result as the controller keeps it: `Ok` once written,
/// or the modal's own refusal lines -- [`render_outcome`]'s counterpart. A
/// panicked worker refuses with the generic line rather than leaving the
/// modal writing forever.
pub fn export_outcome(
    result: std::thread::Result<Result<(), ExportError>>,
) -> Result<(), ExportRefusal> {
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(ExportRefusal {
            lines: export_refusal_lines(&err),
            locate: matches!(
                err,
                ExportError::Project(
                    ProjectError::RenderSourcesUnavailable { .. }
                        | ProjectError::ExportSourcesUnavailable { .. }
                )
            ),
        }),
        Err(_) => {
            eprintln!("an export panicked");
            Err(ExportRefusal {
                lines: vec![Text::new(TextKey::ExportFailed)],
                locate: false,
            })
        }
    }
}

/// A refused export as the modal shows it: its lines, and whether
/// `Find frames…` can help (only a missing or changed source).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportRefusal {
    pub lines: Vec<Text>,
    pub locate: bool,
}

/// `n` with a comma between every group of three digits.
fn thousands(n: u32) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// One `"<name> — missing"` / `"<name> — changed"` line -- [`frame_line`]'s
/// counterpart for the export modal, which shows no `state: ` prefix.
fn export_frame_line(line: &str) -> Text {
    let Some((state, rest)) = line.split_once(": ") else {
        return Text::plain(line);
    };
    let path = rest.split(" (found at ").next().unwrap_or(rest);
    let name = crate::images::file_name(Path::new(path));
    Text::plain(format!("{name} — {state}"))
}

/// The export modal's own refusal lines: one per source for a missing or
/// changed frame (a saved checkpoint's own recorded sources, or a live
/// export's plain paths, which can only ever be `missing`), naming the
/// underlying cause for anything else -- an unwritable destination above
/// all.
pub fn export_refusal_lines(err: &ExportError) -> Vec<Text> {
    match err {
        ExportError::Project(ProjectError::RenderSourcesUnavailable { detail, .. })
        | ExportError::Project(ProjectError::ExportSourcesUnavailable { detail, .. }) => {
            detail.lines().map(export_frame_line).collect()
        }
        ExportError::Project(ProjectError::ExportWriteFailed { path, source }) => {
            vec![
                Text::new(TextKey::ExportNotSaved)
                    .value(crate::images::file_name(path))
                    .value(source.to_string()),
            ]
        }
        ExportError::Project(ProjectError::ExportTooLarge {
            format,
            width,
            height,
            limit,
            ..
        }) => vec![
            Text::new(TextKey::ExportTooLarge)
                .value(format.to_uppercase())
                .value(thousands(*limit))
                .value(thousands(*width))
                .value(thousands(*height)),
        ],
        ExportError::Project(ProjectError::ExportUnsupportedSamples { .. }) => {
            vec![Text::new(TextKey::ExportExtraChannels)]
        }
        ExportError::Project(ProjectError::ExportDngNeedsRaw { .. }) => {
            vec![Text::new(TextKey::ExportDngNeedsRaw)]
        }
        ExportError::Project(ProjectError::ExportDngColour { source, .. }) => {
            eprintln!("failed to export a checkpoint: {source}");
            vec![Text::new(TextKey::ExportDngColour)]
        }
        ExportError::Project(ProjectError::ExportOptions { source }) => {
            vec![Text::new(TextKey::ExportSettingsInvalid).value(source.to_string())]
        }
        _ => {
            eprintln!("failed to export a checkpoint: {err}");
            vec![Text::new(TextKey::ExportFailed)]
        }
    }
}

/// The left pane's text for a frame it cannot open, in
/// [`render_refusal_lines`]' form: a heading, then `missing: <file name>`
/// when no file is at `path`, `changed: <file name>` when the file there no
/// longer reads as a frame.
pub fn frame_refusal_lines(path: &Path) -> Vec<Text> {
    let state = if path.is_file() { "changed" } else { "missing" };
    vec![
        Text::new(TextKey::PaneFrameUnavailable),
        frame_line(&format!("{state}: {}", path.display())),
    ]
}

/// The left pane's text for a checkpoint it cannot show, in
/// [`frame_refusal_lines`]' form: a heading, then the checkpoint's `label`.
pub fn checkpoint_refusal_lines(label: &str) -> Vec<Text> {
    vec![Text::new(TextKey::PaneCheckpointNamed), Text::plain(label)]
}

/// What can go wrong opening a tab's editor state: its Z-Map, the composite
/// it edits over or the source frames a stroke blends from.
#[derive(Debug, thiserror::Error)]
pub enum EditSessionError {
    #[error(transparent)]
    ZMap(#[from] ZMapError),
    #[error(transparent)]
    Composite(#[from] focusforge_core::TiffError),
    #[error(transparent)]
    Frames(#[from] FrameError),
    #[error(
        "{}: the composite holds {} samples, but its source frames are read as {}",
        .path.display(), sample_label(*.composite), sample_label(*.sources)
    )]
    SampleFormatMismatch {
        path: PathBuf,
        composite: SampleFormat,
        sources: SampleFormat,
    },
}

fn sample_label(format: SampleFormat) -> &'static str {
    match format {
        SampleFormat::U16 => "16-bit",
        SampleFormat::F32 => "32-bit float",
    }
}

/// A checkpoint rendered into a scratch TIFF holding the edited image's own
/// samples, which region renders read their strokes' source pixels from. A
/// rendered one removes its file when the last holder drops it; one opened
/// over an existing file leaves the file alone.
pub struct CheckpointSource {
    stack: Arc<TiffStack>,
    path: PathBuf,
    /// Whether this source created the file and removes it on drop.
    owned: bool,
    /// The size of the owned file in bytes; 0 for a borrowed one.
    bytes: u64,
    /// How many times a region render has read the render.
    reads: AtomicU64,
}

impl CheckpointSource {
    /// The scratch file the render lives in.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The disk space this source holds: its file's size when it owns the
    /// file, else 0.
    pub fn owned_bytes(&self) -> u64 {
        self.bytes
    }

    /// Whether the file is borrowed and gone.
    pub fn borrowed_file_gone(&self) -> bool {
        !self.owned && !self.path.is_file()
    }

    /// Describes the picture's size, samples per pixel and sample type.
    fn describe(stack: &TiffStack) -> String {
        let (width, height) = stack.dimensions();
        format!(
            "{width}x{height} px, {} samples a pixel, {}",
            stack.header(0).samples_per_pixel,
            sample_label(stack.sample_format())
        )
    }

    /// Whether the picture matches `base` in sample type, size and samples
    /// per pixel, as a brush source over it must.
    pub fn fits(&self, base: &TiffStack) -> bool {
        Self::describe(&self.stack) == Self::describe(base)
    }
}

impl Drop for CheckpointSource {
    fn drop(&mut self) {
        if self.owned {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Why a checkpoint could not become a [`CheckpointSource`].
#[derive(Debug, thiserror::Error)]
pub enum CheckpointSourceError {
    #[error(transparent)]
    Render(#[from] ProjectError),
    #[error(transparent)]
    Open(#[from] focusforge_core::TiffError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("checkpoint {0} is saved, and no project is open")]
    NoProject(String),
    #[error("checkpoint {key} renders as {found}, the edited image is {expected}")]
    Mismatch {
        key: String,
        found: String,
        expected: String,
    },
}

/// Opens the composite at `composite` as the base [`render_checkpoint_source`]
/// compares a render against, for a row with no edit session or origin
/// readers.
pub fn open_checkpoint_base(composite: &Path) -> Result<Arc<TiffStack>, CheckpointSourceError> {
    Ok(Arc::new(TiffStack::open_staged(composite)?))
}

/// Opens the composite of a finished in-memory fuse as a [`CheckpointSource`]
/// without copying it; dropping the source leaves the file.
pub fn open_held_composite(composite: &Path) -> Result<CheckpointSource, CheckpointSourceError> {
    Ok(CheckpointSource {
        stack: Arc::new(TiffStack::open_staged(composite)?),
        path: composite.to_path_buf(),
        owned: false,
        bytes: 0,
        reads: AtomicU64::new(0),
    })
}

/// Renders checkpoint `key` -- a saved id of `project`, or `held:<n>` of the
/// unsaved list `held` -- to `path`, and opens it. The render must match
/// `base` in sample type, size and samples per pixel; a failed or
/// mismatching render leaves no file behind. Stroke frames are developed
/// under `develop_root`.
pub fn render_checkpoint_source(
    project: Option<&ProjectSnapshot>,
    held: &[InMemoryCheckpoint],
    key: &str,
    path: &Path,
    memory_cap: Option<u64>,
    develop_root: &Path,
    base: &TiffStack,
) -> Result<CheckpointSource, CheckpointSourceError> {
    let mut project = project.map(ProjectSnapshot::open).transpose()?;
    render_checkpoint_source_over(
        project.as_mut(),
        held,
        key,
        path,
        memory_cap,
        develop_root,
        base,
    )
}

fn render_checkpoint_source_over(
    project: Option<&mut Project>,
    held: &[InMemoryCheckpoint],
    key: &str,
    path: &Path,
    memory_cap: Option<u64>,
    develop_root: &Path,
    base: &TiffStack,
) -> Result<CheckpointSource, CheckpointSourceError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    match project::held_index(key) {
        Some(index) => project::render_unsaved_checkpoint(
            held,
            index,
            project,
            path,
            memory_cap,
            Some(develop_root),
        )?,
        None => {
            let project =
                project.ok_or_else(|| CheckpointSourceError::NoProject(key.to_string()))?;
            project::render_checkpoint(project, key, path, memory_cap, Some(develop_root))?;
        }
    }
    let source = CheckpointSource {
        stack: Arc::new(TiffStack::open_staged(path)?),
        path: path.to_path_buf(),
        owned: true,
        bytes: std::fs::metadata(path)?.len(),
        reads: AtomicU64::new(0),
    };
    if !source.fits(base) {
        return Err(CheckpointSourceError::Mismatch {
            key: key.to_string(),
            found: CheckpointSource::describe(&source.stack),
            expected: CheckpointSource::describe(base),
        });
    }
    Ok(source)
}

/// Renders each `(key, path)` of `wanted` with [`render_checkpoint_source`]
/// against the composite at `composite`, over one reopen of `project`. A
/// checkpoint that cannot be rendered is logged and left out of the result.
pub fn render_checkpoint_sources(
    composite: &Path,
    project: Option<&ProjectSnapshot>,
    held: &[InMemoryCheckpoint],
    wanted: Vec<(String, PathBuf)>,
    memory_cap: Option<u64>,
    develop_root: &Path,
) -> HashMap<String, CheckpointSource> {
    if wanted.is_empty() {
        return HashMap::new();
    }
    let Ok(base) = TiffStack::open_staged(composite) else {
        return HashMap::new();
    };
    let mut project = match project.map(ProjectSnapshot::open).transpose() {
        Ok(project) => project,
        Err(error) => {
            tracing::error!(%error, "the project could not be reopened for its brush sources");
            return HashMap::new();
        }
    };
    wanted
        .into_iter()
        .filter_map(|(key, path)| {
            match render_checkpoint_source_over(
                project.as_mut(),
                held,
                &key,
                &path,
                memory_cap,
                develop_root,
                &base,
            ) {
                Ok(rendered) => Some((key, rendered)),
                Err(error) => {
                    tracing::error!(%error, checkpoint = %key, "the checkpoint could not be rendered as a brush source");
                    None
                }
            }
        })
        .collect()
}

/// What a region render starts from before its ops are blended over it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreImage {
    /// The base composite alone.
    Base,
    /// The base composite under the resident samples as they were before the
    /// drag in progress began.
    Snapshot,
    /// The base composite under the resident samples as they are.
    Current,
}

/// One region of the edited image to render: where, what it starts from, the
/// ops blended over that in order, and whether it is the last job of a drag,
/// after which the pre-drag samples are dropped.
#[derive(Debug, Clone)]
pub struct RegionRender {
    pub region: Rect,
    pub pre: PreImage,
    pub ops: Vec<Op>,
    pub ends_drag: bool,
}

/// The live stroke a tick belongs to: its id and its whole path as the tick
/// was queued, which every cover rect of one queueing shares.
#[derive(Debug, Clone)]
struct LiveTick {
    id: u64,
    whole: Arc<Op>,
}

/// The resident tiles an undo or redo puts back: before the undo, the tiles
/// as they were before the op's drag; after it, the tiles the undo replaced.
/// Empty when the op's settle failed, its drag kept nothing, or the image was
/// dropped under the budget.
type RetainedImage = Arc<Mutex<Option<crate::canvas::ResidentTiles>>>;

/// Why locking a retained image cannot fail.
const IMAGE_LOCK: &str = "no thread panicked while holding a retained image";

/// A region render waiting for the worker: the job, the fields its spans
/// carry, what it reads apart from the resident samples, and the live stroke
/// whose tick it renders, if it is one. A job that ends a drag may carry the
/// slot its pre-drag tiles go to; an undo or redo carries the image it puts
/// back, and renders `job` only while that image is empty.
struct Pending {
    job: RegionRender,
    edit: EditSpanFields,
    input: Arc<RenderInput>,
    live: Option<LiveTick>,
    retain: Option<RetainedImage>,
    restore: Option<RetainedImage>,
}

impl Pending {
    /// `job` with spans that carry `edit`, the area of its region and the
    /// path segments its ops hand the blend.
    fn new(
        job: RegionRender,
        mut edit: EditSpanFields,
        input: &Arc<RenderInput>,
        live: Option<LiveTick>,
    ) -> Self {
        edit.area = u64::from(job.region.width) * u64::from(job.region.height);
        edit.blended = blended_segments(&job.ops);
        Self {
            job,
            edit,
            input: Arc::clone(input),
            live,
            retain: None,
            restore: None,
        }
    }
}

/// The path segments `ops` hand the blend: a stroke's points less one, and one
/// for a single-point stroke.
fn blended_segments(ops: &[Op]) -> u64 {
    ops.iter()
        .map(|Op::BrushStroke { path, .. }| path.len().saturating_sub(1).max(1) as u64)
        .sum()
}

/// What a worker renders for one job: its region, the fields its spans carry,
/// the live stroke whose tick it was, and its samples or the reason it failed;
/// or, for an undo or redo, the retained tiles it put back.
struct Rendered {
    region: Rect,
    edit: EditSpanFields,
    live: Option<u64>,
    samples: Result<Vec<f32>, String>,
    restored: Option<crate::canvas::ResidentTiles>,
}

/// What a worker parks per batch: its jobs' results in queue order and the
/// pre-drag tiles it holds once the batch is done.
struct Parked {
    rendered: Vec<Rendered>,
    snapshot: crate::canvas::ResidentTiles,
}

/// Wakes the UI thread once a region-render worker has parked its result.
pub type RegionRenderWake = Arc<dyn Fn() + Send + Sync>;

/// The thread that renders a session's regions, and the way to ring it.
struct RegionWorker {
    /// Carries the wake the worker runs once it has parked what it took.
    doorbell: mpsc::Sender<RegionRenderWake>,
    /// Dangles once the worker thread has exited.
    #[cfg(feature = "test-hooks")]
    alive: Weak<()>,
}

/// One session's region-render queue: the jobs the worker has not taken, the
/// batches it has parked, how many jobs are not yet installed, and the worker
/// itself, started with the first job.
#[derive(Default)]
struct RegionRenders {
    pending: Arc<Mutex<Vec<Pending>>>,
    parked: Arc<Mutex<Vec<Parked>>>,
    /// Notified, with `parked` locked, each time the worker parks a batch.
    parked_ready: Arc<Condvar>,
    outstanding: usize,
    worker: Option<RegionWorker>,
}

impl RegionRenders {
    /// Appends `jobs` to what the worker has not taken.
    fn push(&mut self, jobs: impl IntoIterator<Item = Pending>) {
        let mut pending = self.pending.lock().expect(QUEUE_LOCK);
        let before = pending.len();
        pending.extend(jobs);
        self.outstanding += pending.len() - before;
    }
}

/// Why locking a region-render queue cannot fail.
const QUEUE_LOCK: &str = "no thread panicked while holding a region-render queue";

/// One tab's live editor state: the strokes not yet saved with their undo
/// and redo stacks, the composite and the frame set the edited image is
/// blended from and the registration warping each frame read, the resident
/// display cache the renderer overlays, the in-progress stroke, if any, and
/// the regions still being rendered. The queue and its worker live here, so
/// a state that is dropped takes its queued results with it.
pub struct EditState {
    /// The ops over `chain` not yet saved, oldest first.
    pending: Vec<Op>,
    /// The ops undone from `pending`, the most recent last.
    undone: Vec<Op>,
    /// The image an undo of each `pending` op puts back, in step with it.
    pending_images: Vec<RetainedImage>,
    /// The image a redo of each `undone` op puts back, in step with it.
    undone_images: Vec<RetainedImage>,
    /// The most bytes the retained images hold, each tile counted at full
    /// size; the oldest are dropped past it.
    retained_budget: u64,
    /// Whether undo and redo may keep retained images: cleared for good by
    /// the first render of the session that fails or panics, since the tiles
    /// it left can be stale and an image taken over them would put them back.
    retaining: Arc<AtomicBool>,
    /// The stored Z-Map of the row being edited, read-only; `None` when it
    /// could not be read.
    zmap: Option<ZMapReader>,
    /// The map's shape: the composite's extent over the frame set.
    info: ZMapInfo,
    pub sources: Arc<dyn FrameReader>,
    pub registration: Registration,
    /// The composite the edits are blended over.
    pub base: Arc<TiffStack>,
    /// The file `base` reads.
    pub(crate) composite: PathBuf,
    /// The ops already blended into `base`, oldest first.
    base_ops: Vec<Op>,
    /// The ops the row stacks over `base` before the pending ones, oldest
    /// first.
    chain: Vec<Op>,
    /// The checkpoints the strokes may paint from, each rendered into a
    /// scratch file that goes with the entry.
    checkpoints: HashMap<String, Arc<CheckpointSource>>,
    pub tiles: crate::canvas::ResidentTiles,
    /// The blend kernel on the display device, while one is attached; a
    /// region renders on the CPU without it.
    blender: Option<Blender>,
    /// The resident samples as they were when the drag in progress began, a
    /// tile at a time; empty between drags.
    snapshot: crate::canvas::ResidentTiles,
    pub stroke: Option<crate::brush::LiveStroke>,
    region_renders: RegionRenders,
    /// Bumped whenever the ops [`Self::drawn_ops`] lists change.
    op_revision: u64,
    /// The dragged stroke that landed as the last op: its id, its path
    /// length and the op revision it landed at.
    landed: Option<(u64, usize, u64)>,
}

/// A resident tile's default edge -- edits are small, so a fixed 256 px grid
/// keeps memory proportional to the edited area.
pub const RESIDENT_TILE_SIZE: u32 = 256;

/// The fewest samples a stroke's own read region holds for the device blend
/// of that stroke to be tried; the CPU finishes smaller ones before the
/// device's round trip would, however large the job's region. Release-build
/// crossovers of a one-segment stroke: a Linux workstation 55 413 (Normal)
/// and 57 057 (Detail); an integrated-GPU Windows laptop 205 857 (Detail),
/// where Normal was never faster.
pub const DEVICE_BLEND_MIN_SAMPLES: usize = 205_857;

/// Runs `f` over `reader`'s frames each read through its recorded transform,
/// with the registration's own crop origin -- the same view the left pane
/// draws, so a stroke transfers exactly what it showed.
fn with_registered_sources<R>(
    reader: &dyn FrameReader,
    registration: &Registration,
    f: impl FnOnce(&dyn TileReader, (u32, u32)) -> R,
) -> R {
    let frame = reader.dimensions();
    let samples_per_pixel = reader.frame(0).samples_per_pixel;
    let transforms = registration.transforms(reader.len());
    let gained = GainReader::new(reader, registration.gains());
    let warped = WarpingReader::new(&gained, frame, samples_per_pixel, transforms);
    f(&warped, registration.origin())
}

/// What rendering a region reads, apart from the resident samples.
struct RenderInput {
    base: Arc<TiffStack>,
    checkpoints: HashMap<String, Arc<CheckpointSource>>,
    sources: Arc<dyn FrameReader>,
    registration: Registration,
    info: ZMapInfo,
    samples_per_pixel: usize,
    blender: Option<Blender>,
}

/// Renders `job`: the pre-image's samples over its region with its ops
/// blended in order from their frames, the same step a saved checkpoint's
/// render takes. The result is installed in `local`; a job that ends the
/// drag then empties `snapshot`, whether it rendered or not, and returns what
/// it held as the second value; an empty region renders nothing and reads
/// nothing. The samples are the base's own type: a 16-bit base blends each
/// stroke on the device while one is attached and the stroke's own read
/// region holds [`DEVICE_BLEND_MIN_SAMPLES`] or more samples, anything else
/// on the CPU. They come back as `f32`.
///
/// A live tick blends on the CPU from `distances`, which it first brings up to
/// the stroke's path as it stands, leaving the samples the whole path's render
/// does; the device blends the tick's own stroke and reads no distances, so a
/// job whose covers all go to it folds nothing and the next CPU blend folds
/// every segment since. A job that ends the drag empties `distances` with
/// `snapshot`.
fn render_region(
    input: &RenderInput,
    job: &RegionRender,
    live: Option<&LiveTick>,
    local: &mut crate::canvas::ResidentTiles,
    snapshot: &mut crate::canvas::ResidentTiles,
    distances: &mut RunningDistance,
) -> (
    Result<Vec<f32>, String>,
    Option<crate::canvas::ResidentTiles>,
) {
    let rendered = if is_empty(job.region) {
        Ok(Vec::new())
    } else {
        let from = live.map(|tick| (tick, &mut *distances));
        render_samples(input, job, local, snapshot, from)
    };
    let drained = job.ends_drag.then(|| {
        distances.clear();
        let held = snapshot.clone();
        snapshot.clear();
        held
    });
    (rendered, drained)
}

/// Puts back the image `slot` holds into `tiles` over `region`, leaving the
/// tiles it replaced in the slot, and returns the image; `None`, touching
/// nothing, when the slot is empty.
fn restore_retained(
    slot: &RetainedImage,
    tiles: &mut crate::canvas::ResidentTiles,
    region: Rect,
) -> Option<crate::canvas::ResidentTiles> {
    let mut held = slot.lock().expect(IMAGE_LOCK);
    let image = held.take()?;
    *held = Some(tiles.restore(&image, region));
    Some(image)
}

/// The ops among `ops` a render of `region` from the base blends: those whose
/// footprint meets the region's read extent. A stroke that misses the final
/// extent missed every step of its backward walk, so the extent and the
/// samples equal those of all of `ops`.
fn ops_meeting<'a>(info: ZMapInfo, ops: impl Iterator<Item = &'a Op>, region: Rect) -> Vec<Op> {
    let placed: Vec<blend::PlacedStroke> = ops
        .filter_map(|op| {
            let footprint = footprint(op, info).ok().flatten()?;
            Some(blend::PlacedStroke {
                op,
                source: blend::PlacedSource::Frame(0),
                footprint,
            })
        })
        .collect();
    let extent = blend::read_extent(info, &placed, region);
    placed
        .iter()
        .filter(|stroke| stroke.footprint.intersect(extent).is_some())
        .map(|stroke| stroke.op.clone())
        .collect()
}

/// Whether `region` holds no pixel.
fn is_empty(region: Rect) -> bool {
    region.width == 0 || region.height == 0
}

/// A live tick with the distances its CPU blend reads.
type LiveDistances<'a> = Option<(&'a LiveTick, &'a mut RunningDistance)>;

/// [`render_region`]'s blend over a region that holds pixels, from the
/// distances of `live` where the CPU blends a tick.
fn render_samples(
    input: &RenderInput,
    job: &RegionRender,
    local: &mut crate::canvas::ResidentTiles,
    snapshot: &mut crate::canvas::ResidentTiles,
    mut live: LiveDistances,
) -> Result<Vec<f32>, String> {
    match input.base.sample_format() {
        SampleFormat::U16 => {
            // A stroke the device cannot blend, or any device failure, goes
            // through the CPU blend, which leaves the same samples.
            let mut device_failed = false;
            let blend_stroke = |op: &Op,
                                info: ZMapInfo,
                                out_rect: Rect,
                                out: &mut [u16],
                                region: Rect,
                                src: &[u16],
                                spp: usize| {
                let _blend = measurement_scope("gui_region_blend");
                let on_device = input
                    .blender
                    .as_ref()
                    .filter(|_| src.len() >= DEVICE_BLEND_MIN_SAMPLES);
                if let Some(blender) = on_device {
                    match blender.apply(op, info, out_rect, out, region, src, spp) {
                        Ok(()) => return Ok(()),
                        Err(error) => {
                            if !std::mem::replace(&mut device_failed, true) {
                                tracing::warn!(
                                    %error, ?region, "device blend failed; blending on the CPU"
                                );
                            }
                        }
                    }
                }
                apply_on_cpu(op, info, out_rect, out, region, src, spp, &mut live)
            };
            blend_region(input, job, local, snapshot, blend_stroke)
                .map(|samples| samples.into_iter().map(f32::from).collect())
        }
        SampleFormat::F32 => blend_region(
            input,
            job,
            local,
            snapshot,
            |op, info, out_rect, out: &mut [f32], region, src: &[f32], spp| {
                let _blend = measurement_scope("gui_region_blend");
                apply_on_cpu(op, info, out_rect, out, region, src, spp, &mut live)
            },
        ),
    }
}

/// [`blend::apply`], or for a live tick [`blend::apply_with_distance`] reading
/// the tick's distances once they hold the path so far: the two leave the same
/// samples.
#[allow(clippy::too_many_arguments)]
fn apply_on_cpu<S: Blend>(
    op: &Op,
    info: ZMapInfo,
    out_rect: Rect,
    out: &mut [S],
    region: Rect,
    src: &[S],
    spp: usize,
    live: &mut LiveDistances,
) -> Result<(), RetouchError> {
    match live {
        Some((tick, distances)) => {
            distances.fold(tick.id, &tick.whole, info)?;
            blend::apply_with_distance(op, info, out_rect, out, region, src, spp, |x, y| {
                distances.d16(x, y)
            })
        }
        None => blend::apply(op, info, out_rect, out, region, src, spp),
    }
}

/// A job's strokes placed on their sources.
struct Placed<'a> {
    /// The strokes with their footprints, those that miss the map left out.
    strokes: Vec<blend::PlacedStroke<'a>>,
    /// The checkpoint behind each [`blend::PlacedSource::Rendered`] slot, one
    /// per distinct id in order of first use.
    slots: Vec<&'a str>,
}

/// `job`'s strokes placed on frames and on checkpoint slots. A checkpoint id
/// for which `rendered` answers `false` is an error naming it.
fn placed_strokes<'a>(
    info: ZMapInfo,
    job: &'a RegionRender,
    rendered: &dyn Fn(&str) -> bool,
) -> Result<Placed<'a>, String> {
    let mut placed = Placed {
        strokes: Vec::new(),
        slots: Vec::new(),
    };
    for op in &job.ops {
        let Op::BrushStroke { source, .. } = op;
        let source = match source {
            StrokeSource::Frame(frame) => blend::PlacedSource::Frame(usize::from(*frame)),
            StrokeSource::Checkpoint(id) => {
                if !rendered(id) {
                    return Err(format!("checkpoint {id} has no rendered source"));
                }
                let slot = placed
                    .slots
                    .iter()
                    .position(|slot| slot == id)
                    .unwrap_or_else(|| {
                        placed.slots.push(id);
                        placed.slots.len() - 1
                    });
                blend::PlacedSource::Rendered(slot)
            }
        };
        if let Some(footprint) = blend::footprint(op, info).map_err(|error| error.to_string())? {
            placed.strokes.push(blend::PlacedStroke {
                op,
                source,
                footprint,
            });
        }
    }
    Ok(placed)
}

/// [`render_region`] in sample type `S`, each stroke blended by `blend_stroke`.
fn blend_region<S: Blend>(
    input: &RenderInput,
    job: &RegionRender,
    local: &mut crate::canvas::ResidentTiles,
    snapshot: &mut crate::canvas::ResidentTiles,
    mut blend_stroke: impl FnMut(
        &Op,
        ZMapInfo,
        Rect,
        &mut [S],
        Rect,
        &[S],
        usize,
    ) -> Result<(), RetouchError>,
) -> Result<Vec<S>, String> {
    let region = job.region;
    let spp = input.samples_per_pixel;
    let Placed {
        strokes: placed,
        slots,
    } = placed_strokes(input.info, job, &|id| input.checkpoints.contains_key(id))?;
    // A Detail stroke blurs samples past the region, so the ops run over the
    // extent that covers them and only `region` is kept.
    let extent = blend::read_extent(input.info, &placed, region);
    let mut out = vec![S::default(); extent.width as usize * extent.height as usize * spp];
    input
        .base
        .read(ReadReq::plain(0, extent), S::buf(&mut out))
        .map_err(|error| error.to_string())?;
    match job.pre {
        PreImage::Base => {}
        PreImage::Current => local.overlay_into(extent, &mut out),
        PreImage::Snapshot => {
            snapshot.capture(local, extent);
            snapshot.overlay_into(extent, &mut out);
        }
    }
    // Each checkpoint source is read once over the extent, which holds every
    // stroke's footprint grown by its read margin.
    let rendered = slots
        .iter()
        .map(|id| {
            let mut samples =
                vec![S::default(); extent.width as usize * extent.height as usize * spp];
            let source = &input.checkpoints[*id];
            source.reads.fetch_add(1, Ordering::Relaxed);
            source
                .stack
                .read(ReadReq::plain(0, extent), S::buf(&mut samples))
                .map_err(|error| format!("checkpoint {id}: {error}"))?;
            Ok((extent, samples))
        })
        .collect::<Result<Vec<_>, String>>()?;
    with_registered_sources(&*input.sources, &input.registration, |reader, origin| {
        blend::apply_strokes(
            input.info,
            extent,
            &mut out,
            &placed,
            reader,
            origin,
            spp,
            &rendered,
            &mut blend_stroke,
        )
    })
    .map_err(|error| error.to_string())?;
    let row = region.width as usize * spp;
    let mut kept = Vec::with_capacity(row * region.height as usize);
    for y in region.y..region.y + region.height {
        let start = ((y - extent.y) as usize * extent.width as usize
            + (region.x - extent.x) as usize)
            * spp;
        kept.extend_from_slice(&out[start..start + row]);
    }
    local.install(region, &kept);
    Ok(kept)
}

/// The region worker's loop. Each ring takes everything pending as one batch
/// and renders its jobs in queue order into `tiles`, the worker's own copy of
/// the resident tiles, and into `snapshot`; so a job reads what every earlier
/// job rendered, installed or not. The batch is parked and the wake that rang
/// runs. A job that panics fails alone and leaves both as they were. Ends once
/// the session's queues are gone or the doorbell's sender is.
fn run_region_worker(
    doorbell: mpsc::Receiver<RegionRenderWake>,
    pending: Weak<Mutex<Vec<Pending>>>,
    parked: Weak<Mutex<Vec<Parked>>>,
    parked_ready: Arc<Condvar>,
    (mut tiles, mut snapshot): (crate::canvas::ResidentTiles, crate::canvas::ResidentTiles),
    retaining: Arc<AtomicBool>,
    alive: Arc<()>,
) {
    let _alive = alive;
    let mut distances = RunningDistance::default();
    while let Ok(wake) = doorbell.recv() {
        let (Some(pending), Some(parked)) = (pending.upgrade(), parked.upgrade()) else {
            break;
        };
        let batch = std::mem::take(&mut *pending.lock().expect(QUEUE_LOCK));
        if batch.is_empty() {
            continue;
        }
        let rendered = batch
            .into_iter()
            .map(
                |Pending {
                     job,
                     edit,
                     input,
                     live,
                     retain,
                     restore,
                 }| {
                    let _job = measurement_scope_with_edit("gui_region_job", edit);
                    if let Some(image) = restore
                        .as_ref()
                        .filter(|_| retaining.load(Ordering::Relaxed))
                        .and_then(|slot| restore_retained(slot, &mut tiles, job.region))
                    {
                        tiles.take_rendered_regions();
                        return Rendered {
                            region: job.region,
                            edit,
                            live: None,
                            samples: Ok(Vec::new()),
                            restored: Some(image),
                        };
                    }
                    let before = snapshot.clone();
                    let (samples, drained) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            render_region(
                                &input,
                                &job,
                                live.as_ref(),
                                &mut tiles,
                                &mut snapshot,
                                &mut distances,
                            )
                        }))
                        .unwrap_or_else(|_| {
                            snapshot = before;
                            if job.ends_drag {
                                snapshot.clear();
                                distances.clear();
                            }
                            (Err("the region render worker panicked".into()), None)
                        });
                    if samples.is_err() {
                        retaining.store(false, Ordering::Relaxed);
                    }
                    if let (Some(slot), Some(image)) = (retain, drained)
                        && retaining.load(Ordering::Relaxed)
                    {
                        *slot.lock().expect(IMAGE_LOCK) = Some(image);
                    }
                    tiles.take_rendered_regions();
                    Rendered {
                        region: job.region,
                        edit,
                        live: live.map(|tick| tick.id),
                        samples,
                        restored: None,
                    }
                },
            )
            .collect();
        let _park = measurement_scope("gui_region_park");
        parked.lock().expect(QUEUE_LOCK).push(Parked {
            rendered,
            snapshot: snapshot.clone(),
        });
        parked_ready.notify_all();
        wake();
    }
}

impl EditState {
    /// The stored Z-Map's shape.
    pub fn info(&self) -> ZMapInfo {
        self.info
    }

    /// The stored Z-Map's index at pixel (`x`, `y`); `None` outside the map,
    /// without a readable map or when the read fails.
    pub fn stored_source(&self, x: u32, y: u32) -> Option<u16> {
        let zmap = self.zmap.as_ref()?;
        let info = self.info;
        if x >= info.width() || y >= info.height() {
            return None;
        }
        let mut index = [0u16; 1];
        let pixel = Rect::new(x, y, 1, 1);
        match zmap.read_tile_into(pixel, &mut index) {
            Ok(()) => Some(index[0]),
            Err(error) => {
                tracing::warn!(%error, x, y, "stored Z-Map read failed");
                None
            }
        }
    }

    /// The pending ops over the row's chain, oldest first; undone ops are not
    /// included.
    pub fn ops(&self) -> impl Iterator<Item = &Op> {
        self.pending.iter()
    }

    /// How many ops are pending.
    pub fn op_count(&self) -> usize {
        self.pending.len()
    }

    /// Whether a pending op can be undone.
    pub fn can_undo(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Whether an undone op can be redone.
    pub fn can_redo(&self) -> bool {
        !self.undone.is_empty()
    }

    /// Validates `op` against the stored map, then pends it and discards the
    /// redo stack. Returns the region it changes and renders nothing; on
    /// `Err` nothing changed.
    pub fn append(&mut self, op: Op) -> Result<Option<Rect>, RetouchError> {
        let region = footprint(&op, self.info())?;
        self.pending.push(op);
        self.pending_images.push(RetainedImage::default());
        self.undone.clear();
        self.undone_images.clear();
        self.op_revision += 1;
        Ok(region)
    }

    /// Steps back one pending op, returning its region; `None` with nothing
    /// to undo.
    pub fn undo(&mut self) -> Option<Option<Rect>> {
        let op = self.pending.pop()?;
        let region =
            footprint(&op, self.info()).expect("a pending op passed footprint when appended");
        self.undone.push(op);
        self.undone_images
            .push(self.pending_images.pop().expect("an image per pending op"));
        self.op_revision += 1;
        Some(region)
    }

    /// Pends the most recently undone op again, returning its region; `None`
    /// with nothing to redo.
    pub fn redo(&mut self) -> Option<Option<Rect>> {
        let op = self.undone.pop()?;
        let region =
            footprint(&op, self.info()).expect("an undone op passed footprint when appended");
        self.pending.push(op);
        self.pending_images
            .push(self.undone_images.pop().expect("an image per undone op"));
        self.op_revision += 1;
        Some(region)
    }

    fn render_input(&self) -> RenderInput {
        RenderInput {
            base: Arc::clone(&self.base),
            checkpoints: self.checkpoints.clone(),
            sources: Arc::clone(&self.sources),
            registration: self.registration.clone(),
            info: self.info(),
            samples_per_pixel: self.sources.frame(0).samples_per_pixel as usize,
            blender: self.blender.clone(),
        }
    }

    /// Blends later regions on `blender`'s device, or on the CPU for `None`.
    /// A job already queued keeps the blender it was queued with.
    pub fn set_blender(&mut self, blender: Option<Blender>) {
        self.blender = blender;
    }

    /// Every op the edited image shows over `base`: the row's chain, then the
    /// pending ops, oldest first.
    pub fn stack_ops(&self) -> Vec<Op> {
        self.chain.iter().chain(&self.pending).cloned().collect()
    }

    /// Every op the edited image shows, including those already in `base`:
    /// the base ops, then [`Self::stack_ops`].
    pub fn drawn_ops(&self) -> Vec<Op> {
        self.base_ops
            .iter()
            .cloned()
            .chain(self.stack_ops())
            .collect()
    }

    /// The count of changes to [`Self::drawn_ops`] so far: an op landing, an
    /// undo, a redo or a checkpoint rename each add one.
    pub fn op_revision(&self) -> u64 {
        self.op_revision
    }

    /// Notes that the dragged stroke `id` just landed through [`Self::append`]
    /// with `len` path points.
    pub fn note_landed(&mut self, id: u64, len: usize) {
        self.landed = Some((id, len, self.op_revision));
    }

    /// The stroke that landed as the last op, while no op has changed since:
    /// its id, its path length and the op revision before it landed.
    pub fn landed_stroke(&self) -> Option<(u64, usize, u64)> {
        let (id, len, at) = self.landed?;
        (at == self.op_revision).then(|| (id, len, at - 1))
    }

    /// Makes the pending ops part of the chain and forgets the redo stack, so
    /// nothing is left to undo or redo.
    pub fn rebase(&mut self) {
        self.chain.append(&mut self.pending);
        self.undone.clear();
        self.pending_images.clear();
        self.undone_images.clear();
    }

    /// Caps the bytes the retained undo and redo images hold, each tile
    /// counted at full size; the oldest are dropped past it at the next
    /// install.
    pub fn set_retained_budget(&mut self, bytes: u64) {
        self.retained_budget = bytes;
    }

    /// Queues the render of an undo or, with `redo`, a redo that just
    /// stepped over `region`. The worker puts back the op's retained image;
    /// without one an undo renders `region` from the base with the ops that
    /// meet it, and a redo blends the redone op over the resident samples.
    pub fn queue_undo_or_redo(&mut self, region: Rect, redo: bool, wake: &RegionRenderWake) {
        let (pre, ops, image) = if redo {
            (
                PreImage::Current,
                self.pending.last().cloned().into_iter().collect(),
                self.pending_images.last().cloned(),
            )
        } else {
            (
                PreImage::Base,
                ops_meeting(self.info, self.chain.iter().chain(&self.pending), region),
                self.undone_images.last().cloned(),
            )
        };
        let job = RegionRender {
            region,
            pre,
            ops,
            ends_drag: false,
        };
        let input = Arc::new(self.render_input());
        let mut pending = Pending::new(job, EditSpanFields::default(), &input, None);
        pending.restore = image;
        self.region_renders.push([pending]);
        self.ring_region_worker(wake);
    }

    /// The bytes the retained undo and redo images hold, each tile counted at
    /// full size.
    pub fn retained_bytes(&self) -> u64 {
        self.pending_images
            .iter()
            .chain(&self.undone_images)
            .map(|slot| {
                slot.lock()
                    .expect(IMAGE_LOCK)
                    .as_ref()
                    .map_or(0, crate::canvas::ResidentTiles::retained_bytes)
            })
            .sum()
    }

    #[cfg(feature = "test-hooks")]
    /// The slots of the retained undo and redo images, which dangle once
    /// nothing holds them.
    pub fn retained_images_for_test(
        &self,
    ) -> Vec<Weak<Mutex<Option<crate::canvas::ResidentTiles>>>> {
        self.pending_images
            .iter()
            .chain(&self.undone_images)
            .map(Arc::downgrade)
            .collect()
    }

    #[cfg(feature = "test-hooks")]
    /// How many times a region render has read one of the checkpoint
    /// renders the session holds.
    pub fn checkpoint_reads_for_test(&self) -> u64 {
        self.checkpoints
            .values()
            .map(|source| source.reads.load(Ordering::Relaxed))
            .sum()
    }

    /// Empties retained images, the oldest pending first and then the deepest
    /// undone, until what is held fits the budget; every one once a render
    /// has failed.
    fn enforce_retained_budget(&mut self) {
        let budget = if self.retaining.load(Ordering::Relaxed) {
            self.retained_budget
        } else {
            0
        };
        let mut total = self.retained_bytes();
        for slot in self.pending_images.iter().chain(&self.undone_images) {
            if total <= budget {
                break;
            }
            if let Some(image) = slot.lock().expect(IMAGE_LOCK).take() {
                total -= image.retained_bytes();
            }
        }
    }

    /// Renames the checkpoint every stroke of `chain`, `pending` and `undone`
    /// paints from: `to` maps a source id to its new id, `None` leaves it.
    pub fn rewrite_checkpoint_sources(&mut self, to: impl Fn(&str) -> Option<String>) {
        self.op_revision += 1;
        let ops = self
            .chain
            .iter_mut()
            .chain(&mut self.pending)
            .chain(&mut self.undone);
        for op in ops {
            if let Op::BrushStroke {
                source: StrokeSource::Checkpoint(id),
                ..
            } = op
                && let Some(renamed) = to(id)
            {
                *id = renamed;
            }
        }
        let renames: Vec<(String, Option<String>)> = self
            .checkpoints
            .keys()
            .map(|id| (id.clone(), to(id)))
            .collect();
        for (id, renamed) in renames {
            let Some(renamed) = renamed else {
                continue;
            };
            if let Some(source) = self.checkpoints.remove(&id)
                && renamed != GONE_KEY
            {
                self.checkpoints.insert(renamed, source);
            }
        }
    }

    /// The checkpoints a stroke of the base ops, the chain, the pending ops or
    /// the undone ones paints from.
    pub fn stroke_checkpoints(&self) -> BTreeSet<String> {
        self.base_ops
            .iter()
            .chain(&self.chain)
            .chain(&self.pending)
            .chain(&self.undone)
            .filter_map(|op| match op {
                Op::BrushStroke {
                    source: StrokeSource::Checkpoint(id),
                    ..
                } => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    /// The checkpoints rendered so far, by id.
    pub(crate) fn checkpoint_sources(&self) -> &HashMap<String, Arc<CheckpointSource>> {
        &self.checkpoints
    }

    /// Takes over renders made before the session opened, keeping the
    /// session's own where both hold one.
    pub(crate) fn adopt_checkpoint_sources(
        &mut self,
        sources: HashMap<String, Arc<CheckpointSource>>,
    ) {
        for (id, source) in sources {
            self.checkpoints.entry(id).or_insert(source);
        }
    }

    /// Whether checkpoint `id` is rendered and ready to paint from.
    pub fn has_checkpoint_source(&self, id: &str) -> bool {
        self.checkpoints.contains_key(id)
    }

    #[cfg(feature = "test-hooks")]
    /// The scratch file checkpoint `id`'s render lives in, once it is ready.
    pub fn checkpoint_source_path(&self, id: &str) -> Option<&Path> {
        self.checkpoints.get(id).map(|source| source.path())
    }

    #[cfg(feature = "test-hooks")]
    /// Takes `source` as checkpoint `id`'s render, replacing an earlier one.
    pub fn set_checkpoint_source(&mut self, id: String, source: CheckpointSource) {
        self.share_checkpoint_source(id, Arc::new(source));
    }

    /// Takes the render another holder keeps as checkpoint `id`'s render.
    pub(crate) fn share_checkpoint_source(&mut self, id: String, source: Arc<CheckpointSource>) {
        self.checkpoints.insert(id, source);
    }

    /// Drops the render of every checkpoint `wanted` does not name.
    pub fn retain_checkpoint_sources(&mut self, wanted: &BTreeSet<String>) {
        self.checkpoints.retain(|id, _| wanted.contains(id));
    }

    /// Renders `job` on the calling thread straight into the resident tiles.
    /// The open-time replay uses it; a live edit queues its
    /// region for the session's region worker instead. That worker, which holds
    /// its own copy of the tiles, is dropped, and the next queued job starts
    /// one from the tiles as this leaves them.
    pub fn render_region_now(&mut self, job: &RegionRender) -> Result<(), String> {
        self.region_renders.worker = None;
        let input = self.render_input();
        let mut distances = RunningDistance::default();
        render_region(
            &input,
            job,
            None,
            &mut self.tiles,
            &mut self.snapshot,
            &mut distances,
        )
        .0
        .map(|_| ())
        .inspect_err(|_| self.retaining.store(false, Ordering::Relaxed))
    }

    #[cfg(feature = "test-hooks")]
    /// The resident samples of every tile the drag in progress has reached, as
    /// they were before it first reached each; empty between drags.
    pub fn drag_snapshot(&self) -> &crate::canvas::ResidentTiles {
        &self.snapshot
    }

    #[cfg(feature = "test-hooks")]
    /// Queues `job` for the region worker, which renders jobs in queue order;
    /// the tiles' generation moves when its result is installed. `wake` runs
    /// on the worker once it has parked the batch that holds the job. `edit`
    /// names the stroke and segment the job's trace spans carry.
    pub fn queue_region_render(
        &mut self,
        job: RegionRender,
        edit: EditSpanFields,
        wake: &RegionRenderWake,
    ) {
        let input = Arc::new(self.render_input());
        self.region_renders
            .push([Pending::new(job, edit, &input, None)]);
        self.ring_region_worker(wake);
    }

    /// Queues the tick of the live stroke over `region`, rendered from the
    /// stroke's path as it stands. Ticks of the stroke no worker has taken yet
    /// fold into it: each keeps only the part of its region outside `region`,
    /// so one pass renders every pixel of their union once. `edit` names the
    /// stroke and segment the tick's trace spans carry.
    pub fn queue_live_tick(&mut self, region: Rect, edit: EditSpanFields, wake: &RegionRenderWake) {
        let stroke = self.stroke.as_ref().expect("a live tick has a live stroke");
        let id = stroke.id();
        let whole = Arc::new(stroke.whole_op());
        let input = Arc::new(self.render_input());
        {
            let mut pending = self.region_renders.pending.lock().expect(QUEUE_LOCK);
            let tail = pending
                .iter()
                .rposition(|queued| queued.live.as_ref().map(|tick| tick.id) != Some(id))
                .map_or(0, |at| at + 1);
            let folded = pending.len() - tail;
            // Each fold splits a rect in up to four, so a long queue fragments
            // the cover.
            let mut cover: Vec<Rect> = pending
                .drain(tail..)
                .flat_map(|queued| rect_difference(queued.job.region, region))
                .collect();
            cover.push(region);
            pending.extend(cover.iter().map(|&rect| {
                let job = RegionRender {
                    region: rect,
                    pre: PreImage::Snapshot,
                    ops: vec![stroke.op_over(rect)],
                    ends_drag: false,
                };
                let live = LiveTick {
                    id,
                    whole: Arc::clone(&whole),
                };
                Pending::new(job, edit, &input, Some(live))
            }));
            self.region_renders.outstanding =
                self.region_renders.outstanding - folded + cover.len();
        }
        self.ring_region_worker(wake);
    }

    /// Ends a drag: queues one job per rect of `touched`, each re-rendered
    /// from its pre-drag samples with `ops` blended over them; the last job
    /// drops the pre-drag samples. With no rect the one job renders nothing
    /// and only drops them, after every job queued before it. `stroke` is the
    /// id the jobs' trace spans carry, `0` for none. With `landed`, the drag
    /// landed as the last pending op, and its pre-drag samples become that
    /// op's undo image once every job of the drag rendered.
    pub fn end_drag(
        &mut self,
        touched: &[Rect],
        ops: Vec<Op>,
        stroke: u64,
        landed: bool,
        wake: &RegionRenderWake,
    ) {
        let edit = EditSpanFields {
            stroke,
            ..EditSpanFields::default()
        };
        let regions = if touched.is_empty() {
            vec![Rect::new(0, 0, 0, 0)]
        } else {
            touched.to_vec()
        };
        let last = regions.len() - 1;
        let input = Arc::new(self.render_input());
        let image = landed
            .then(|| self.pending_images.last().cloned())
            .flatten();
        self.region_renders
            .push(regions.into_iter().enumerate().map(|(at, region)| {
                let job = RegionRender {
                    region,
                    pre: PreImage::Snapshot,
                    ops: ops.clone(),
                    ends_drag: at == last,
                };
                let mut pending = Pending::new(job, edit, &input, None);
                if at == last {
                    pending.retain = image.clone();
                }
                pending
            }));
        self.ring_region_worker(wake);
    }

    /// Rings the region worker, starting it first if none runs. A new worker
    /// copies the resident tiles and the drag's snapshot as they are: from
    /// then on every change to either is its own render's.
    fn ring_region_worker(&mut self, wake: &RegionRenderWake) {
        let worker = self.region_renders.worker.get_or_insert_with(|| {
            let (doorbell, rung) = mpsc::channel();
            let alive = Arc::new(());
            let worker = RegionWorker {
                doorbell,
                #[cfg(feature = "test-hooks")]
                alive: Arc::downgrade(&alive),
            };
            let pending = Arc::downgrade(&self.region_renders.pending);
            let parked = Arc::downgrade(&self.region_renders.parked);
            let parked_ready = Arc::clone(&self.region_renders.parked_ready);
            let (tiles, snapshot) = (self.tiles.clone(), self.snapshot.clone());
            let retaining = Arc::clone(&self.retaining);
            std::thread::spawn(move || {
                run_region_worker(
                    rung,
                    pending,
                    parked,
                    parked_ready,
                    (tiles, snapshot),
                    retaining,
                    alive,
                );
            });
            worker
        });
        worker
            .doorbell
            .send(Arc::clone(wake))
            .expect("the region worker runs until its session drops");
    }

    #[cfg(feature = "test-hooks")]
    /// A handle on the thread rendering this session's regions, which dangles
    /// once that thread has exited; `None` until the first job is queued.
    pub fn region_worker(&self) -> Option<Weak<()>> {
        self.region_renders
            .worker
            .as_ref()
            .map(|worker| worker.alive.clone())
    }

    /// Whether no stroke is live and every queued region render is installed,
    /// so the resident tiles hold every edit.
    pub fn is_settled(&self) -> bool {
        self.stroke.is_none() && self.region_renders.outstanding == 0
    }

    /// Installs every batch the worker has parked, in the order its jobs were
    /// queued. A region whose render failed is logged and leaves its tiles as
    /// they were. Returns `true` once every queued job is installed.
    pub fn settle_region_renders(&mut self, _wake: &RegionRenderWake) -> bool {
        self.install_parked();
        self.region_renders.outstanding == 0
    }

    /// Waits up to `bound` for the worker to park every job queued so far.
    /// A worker that has not parked by then leaves its batch to the wake it
    /// runs.
    pub fn wait_for_parks(&self, bound: Duration) {
        let queued = self.region_renders.outstanding;
        let parked_jobs = |parked: &Vec<Parked>| {
            parked
                .iter()
                .map(|batch| batch.rendered.len())
                .sum::<usize>()
        };
        drop(
            self.region_renders
                .parked_ready
                .wait_timeout_while(
                    self.region_renders.parked.lock().expect(QUEUE_LOCK),
                    bound,
                    |parked| parked_jobs(parked) < queued,
                )
                .expect(QUEUE_LOCK),
        );
    }

    /// Installs every parked batch; `true` if there was one.
    pub(crate) fn install_parked(&mut self) -> bool {
        let batches = std::mem::take(&mut *self.region_renders.parked.lock().expect(QUEUE_LOCK));
        let found = !batches.is_empty();
        for Parked { rendered, snapshot } in batches {
            self.snapshot = snapshot;
            for Rendered {
                region,
                edit,
                live,
                samples,
                restored,
            } in rendered
            {
                self.region_renders.outstanding -= 1;
                if let Some(image) = restored {
                    let _install = measurement_scope_with_edit(
                        "gui_region_install",
                        EditSpanFields {
                            generation: self.tiles.generation() + 1,
                            ..edit
                        },
                    );
                    self.tiles.restore(&image, region);
                    continue;
                }
                match samples {
                    Ok(_) if is_empty(region) => {}
                    Ok(samples) => {
                        {
                            // The install bumps the generation by one.
                            let _install = measurement_scope_with_edit(
                                "gui_region_install",
                                EditSpanFields {
                                    generation: self.tiles.generation() + 1,
                                    ..edit
                                },
                            );
                            self.tiles.install(region, &samples);
                        }
                        if let Some(stroke) = self.stroke.as_mut()
                            && live == Some(stroke.id())
                        {
                            stroke.painted(self.tiles.generation());
                        }
                    }
                    Err(error) => {
                        tracing::error!(%error, ?region, "background region render failed");
                    }
                }
            }
        }
        if found {
            self.enforce_retained_budget();
        }
        found
    }
}

/// The part of `a` outside `b`, as at most four disjoint rects.
fn rect_difference(a: Rect, b: Rect) -> Vec<Rect> {
    let Some(overlap) = a.intersect(b) else {
        return vec![a];
    };
    let (a_end_x, a_end_y) = (a.x + a.width, a.y + a.height);
    let (overlap_end_x, overlap_end_y) = (overlap.x + overlap.width, overlap.y + overlap.height);
    let bands = [
        // Above and below the overlap, across the whole of `a`.
        (a.x, a.y, a.width, overlap.y - a.y),
        (a.x, overlap_end_y, a.width, a_end_y - overlap_end_y),
        // Left and right of it, between those two.
        (a.x, overlap.y, overlap.x - a.x, overlap.height),
        (
            overlap_end_x,
            overlap.y,
            a_end_x - overlap_end_x,
            overlap.height,
        ),
    ];
    bands
        .into_iter()
        .filter(|&(_, _, width, height)| width > 0 && height > 0)
        .map(|(x, y, width, height)| Rect::new(x, y, width, height))
        .collect()
}

/// A frame set opened once and shared by the readers of a tab.
pub type SharedFrames = Arc<dyn FrameReader>;

/// Where an edit session or the origin readers get the stroke source frames.
pub enum FrameSource {
    /// A frame set that is already open and read once for the whole tab.
    Reader(Arc<dyn FrameReader>),
    /// `frames`, opened with `budget`, a RAW frame developed at `precision`.
    Open {
        frames: Vec<PathBuf>,
        budget: HostBudget,
        precision: RawPrecision,
    },
}

impl FrameSource {
    /// The frame set this source names, opened if it is not yet.
    pub fn into_reader(self) -> Result<Arc<dyn FrameReader>, EditSessionError> {
        match self {
            FrameSource::Reader(reader) => Ok(reader),
            FrameSource::Open {
                frames,
                budget,
                precision,
            } => {
                let _open = measurement_scope("gui_frame_set_open");
                Ok(Arc::from(
                    open_frame_set_with(&frames, budget, Some(precision))?.reader,
                ))
            }
        }
    }
}

/// Opens `composite` and the frame set it is edited from, which must hold
/// the same sample type.
fn open_base_and_sources(
    composite: &Path,
    source: FrameSource,
) -> Result<(Arc<TiffStack>, Arc<dyn FrameReader>), EditSessionError> {
    let base = Arc::new(TiffStack::open_staged(composite)?);
    let sources = source.into_reader()?;
    if base.sample_format() != sources.sample_format() {
        return Err(EditSessionError::SampleFormatMismatch {
            path: composite.to_path_buf(),
            composite: base.sample_format(),
            sources: sources.sample_format(),
        });
    }
    Ok((base, sources))
}

/// What deciding whether a Lighten or Darken stroke acts reads: the composite
/// the strokes were drawn over, the stroke source frames and their
/// registration.
pub struct OriginReaders {
    ancestor: Arc<TiffStack>,
    sources: Arc<dyn FrameReader>,
    registration: Registration,
}

impl OriginReaders {
    /// Opens `ancestor_composite` (the fused composite, before any stroke)
    /// over `source`; the composite and the frames must hold one sample type.
    pub fn open(
        ancestor_composite: &Path,
        source: FrameSource,
        registration: Registration,
    ) -> Result<Self, EditSessionError> {
        let (ancestor, sources) = open_base_and_sources(ancestor_composite, source)?;
        Ok(Self {
            ancestor,
            sources,
            registration,
        })
    }

    /// The stroke source frames the readers sample.
    pub fn sources(&self) -> &Arc<dyn FrameReader> {
        &self.sources
    }

    /// The composite the strokes were drawn over, the base a checkpoint
    /// render is checked against.
    pub fn ancestor(&self) -> &Arc<TiffStack> {
        &self.ancestor
    }

    /// These readers over `sources`, a re-opened set of the same frame files.
    pub fn with_sources(&self, sources: Arc<dyn FrameReader>) -> Self {
        Self {
            ancestor: Arc::clone(&self.ancestor),
            sources,
            registration: self.registration.clone(),
        }
    }

    /// Replays `ops` over the ancestor composite and returns where each
    /// Lighten or Darken stroke acts on the `step` lattice of `rect`. A stroke
    /// painted from a checkpoint compares against that checkpoint's entry in
    /// `checkpoints`; one without an entry acts nowhere.
    pub fn conditions(
        &self,
        ops: &[Op],
        info: ZMapInfo,
        rect: Rect,
        step: NonZeroU32,
        checkpoints: &HashMap<String, Arc<CheckpointSource>>,
    ) -> Result<ModeConditions, RetouchError> {
        let spp = self.sources.frame(0).samples_per_pixel as usize;
        let render = |id: &str| {
            checkpoints
                .get(id)
                .map(|source| &*source.stack as &dyn TileReader)
        };
        with_registered_sources(&*self.sources, &self.registration, |frames, origin| {
            let base = &*self.ancestor;
            match self.ancestor.sample_format() {
                SampleFormat::U16 => replay_mode_conditions::<u16>(
                    ops, info, rect, step, base, frames, origin, spp, &render,
                ),
                SampleFormat::F32 => replay_mode_conditions::<f32>(
                    ops, info, rect, step, base, frames, origin, spp, &render,
                ),
            }
        })
    }
}

/// Builds an [`EditState`] over the whole map: `composite` is the image edits
/// blend over, the resident cache is gridded at `tile_size` px, `base_ops`
/// are the ops `composite` already shows (oldest first), and `chain` (a row's
/// ops, oldest first) is replayed over it and kept as the state's chain. An
/// op that cannot be applied ends the replay; a region that cannot be
/// rendered is skipped. While every render succeeds, each op is blended once
/// over the resident samples, so the replay costs one blend per stroke. From
/// the first failed render on, each op renders from `composite` under the
/// chain so far, so the failed op is carried into every later render.
#[allow(clippy::too_many_arguments)]
pub fn open_edit_session(
    zmap: Option<&Path>,
    composite: &Path,
    source: FrameSource,
    registration: Registration,
    tile_size: u32,
    base_ops: Vec<Op>,
    chain: Vec<Op>,
    checkpoints: HashMap<String, CheckpointSource>,
) -> Result<EditState, EditSessionError> {
    let pixel = Rect::new(0, 0, 1, 1);
    let (base, sources) = open_base_and_sources(composite, source)?;
    let header = base.header(0);
    let mut first = vec![0u16; header.samples_per_pixel as usize];
    base.read_tile_into(0, pixel, &mut first)?;
    let info = ZMapInfo::new(
        header.width,
        header.height,
        u32::try_from(sources.len()).unwrap_or(u32::MAX),
    )?;
    // Each plane is mapped on its first read; the mapping outlives the file,
    // which a save removes together with the row's other held files. A map
    // that fails to open or read costs the pipette its stored reading only.
    let reader = zmap.and_then(|path| {
        ZMapReader::open(path)
            .and_then(|reader| {
                reader
                    .read_tile_into(pixel, &mut [0u16; 1])
                    .map(|()| reader)
            })
            .map_err(|error| {
                tracing::warn!(%error, path = %path.display(), "the Z-Map could not be opened");
            })
            .ok()
    });
    let samples_per_pixel = sources.frame(0).samples_per_pixel;
    let tiles = crate::canvas::ResidentTiles::new(
        tile_size,
        info.width(),
        info.height(),
        samples_per_pixel,
    );
    let mut edit = EditState {
        pending: Vec::new(),
        undone: Vec::new(),
        pending_images: Vec::new(),
        undone_images: Vec::new(),
        retained_budget: 0,
        retaining: Arc::new(AtomicBool::new(true)),
        zmap: reader,
        info,
        sources,
        registration,
        base,
        composite: composite.to_path_buf(),
        base_ops,
        chain: Vec::new(),
        checkpoints: checkpoints
            .into_iter()
            .map(|(id, source)| (id, Arc::new(source)))
            .collect(),
        snapshot: tiles.subset(&[]),
        tiles,
        blender: None,
        stroke: None,
        region_renders: RegionRenders::default(),
        op_revision: 0,
        landed: None,
    };
    let mut failed = false;
    for op in chain {
        match footprint(&op, info) {
            Ok(region) => {
                edit.chain.push(op);
                if let Some(region) = region {
                    let (pre, ops) = if failed {
                        (PreImage::Base, edit.chain.clone())
                    } else {
                        let last = edit.chain.len() - 1;
                        (PreImage::Current, edit.chain[last..].to_vec())
                    };
                    let job = RegionRender {
                        region,
                        pre,
                        ops,
                        ends_drag: false,
                    };
                    if let Err(error) = edit.render_region_now(&job) {
                        tracing::error!(%error, "restored stroke render failed");
                        failed = true;
                    }
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "restored stroke could not be applied");
                break;
            }
        }
    }
    Ok(edit)
}

/// A written project, opened, with the id written per kept entry.
pub type SavedProject = (Project, Vec<String>);

/// Writes `entries`, each under its own parent, and applies `deletes` at
/// `target` -- onto the project already there when `onto_existing` -- and
/// returns the project written, opened once, with the id written per entry
/// [`kept_entries`] keeps. `keep` stays stored even when deleted. On failure
/// `target` is left exactly as it was.
pub fn save_in_memory(
    target: &Path,
    entries: &[InMemoryCheckpoint],
    deletes: &[ParentRef],
    keep: Option<&ParentRef>,
    onto_existing: bool,
) -> Result<SavedProject, ProjectError> {
    project::seal_in_memory_opened(target, entries, deletes, keep, onto_existing)
}

/// One completed worker thread's result, boiled down to the shell's next
/// [`RunState`] and, on a genuine completion, the checkpoint the run holds
/// and the names of the frames its alignment could not register.
/// `operation` is `Some` exactly when `state` is [`RunState::Failed`].
pub struct Settled {
    pub state: RunState,
    pub held: Option<HeldCheckpoint>,
    pub diverged: Vec<String>,
    /// What this run's alignment did, `Some` for a completed run.
    pub alignment: Option<AlignSummary>,
    pub operation: Option<FailedOperation>,
    /// The run's frame whose path the failure's error text names.
    pub failed_file: Option<String>,
    /// The run was refused because the volume holding the working folder
    /// lacks the space it needs.
    pub working_folder_short: bool,
    /// An `io::ErrorKind::StorageFull` error sits in the failure's source
    /// chain.
    pub disk_full: bool,
}

impl Settled {
    /// Whether the failure is about the working folder's disk, so its record
    /// offers to change the folder.
    pub fn disk_trouble(&self) -> bool {
        self.working_folder_short || self.disk_full
    }
}

/// Whether `error` or anything it wraps is an `io::Error` of kind
/// `StorageFull`.
fn storage_full_in(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(error);
    while let Some(error) = next {
        if error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::StorageFull)
        {
            return true;
        }
        next = error.source();
    }
    false
}

/// What one completed run's alignment did: where its transforms came from,
/// which backend solved them, how each frame ended up, and why a whole-stage
/// rerun happened, if one did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlignSummary {
    /// `computed`, `cached`, `resumed` or `skipped`.
    pub source: String,
    /// `cpu`, or the adapter's display when a level of the solve ran on it.
    pub backend: String,
    pub converged: usize,
    pub hit_cap: usize,
    pub stalled: usize,
    /// Frames fused as read because registration failed.
    pub unaligned: usize,
    pub rerun: Option<String>,
}

impl AlignSummary {
    fn of(report: &FuseReport, observer: &GuiObserver) -> Self {
        let adapter = observer.align_adapter.get().and_then(|cell| cell.get());
        let mut summary = AlignSummary {
            source: report.align_source.clone(),
            backend: match adapter {
                Some(adapter) if report.align_backend_used => adapter.clone(),
                _ => "cpu".to_string(),
            },
            converged: 0,
            hit_cap: 0,
            stalled: 0,
            unaligned: 0,
            rerun: observer.rerun_reason(),
        };
        for frame in report.align.iter().flat_map(|a| &a.alignment.frames) {
            match frame.status {
                AlignStatus::Converged => summary.converged += 1,
                AlignStatus::HitCap => summary.hit_cap += 1,
                AlignStatus::Stalled => summary.stalled += 1,
                AlignStatus::Diverged(_) => summary.unaligned += 1,
            }
        }
        summary
    }

    /// The one line a run logs.
    pub fn line(&self) -> String {
        let rerun = self
            .rerun
            .as_ref()
            .map(|reason| format!(", reran on the cpu: {reason}"))
            .unwrap_or_default();
        format!(
            "alignment {} on {}: {} converged, {} hit cap, {} stalled, {} unaligned{rerun}",
            self.source, self.backend, self.converged, self.hit_cap, self.stalled, self.unaligned
        )
    }
}

/// The divergence dialog's body, naming the frames alignment could not
/// register inline; past five names the rest are counted, not named.
pub(crate) fn divergence_body(names: &[String]) -> Text {
    const NAMED: usize = 5;
    match names {
        [] => Text::plain(" could not be aligned and were fused as they are."),
        [one] => Text::new(TextKey::DivergenceOne).value(one),
        _ if names.len() > NAMED => Text::new(TextKey::DivergenceMany)
            .value(names[..NAMED].join(", "))
            .count(names.len() - NAMED),
        [head @ .., last] => Text::new(TextKey::DivergenceSeveral)
            .value(head.join(", "))
            .value(last),
    }
}

/// Interprets a joined worker thread's result -- a panic and a pipeline
/// error both become [`RunState::Failed`], a clean cancel returns to
/// [`RunState::Idle`] (the engine already preserved its own resumable state
/// on disk, per its own "reported, never controlled" contract), and a
/// completion hands back the held checkpoint. A pipeline error that names one
/// of the run's `frames` (the longest matching path) carries that file's name.
/// `scratch_root` is the run's working folder, which a refusal names in its
/// shortfall's `dirs` when its volume is the short one.
pub fn settle(
    result: std::thread::Result<Result<FuseOutcome, PipelineError>>,
    frames: &[PathBuf],
    observer: &GuiObserver,
    scratch_root: &Path,
) -> Settled {
    match result {
        Ok(Ok(FuseOutcome::Completed(report))) => {
            let alignment = AlignSummary::of(&report, observer);
            tracing::info!("{}", alignment.line());
            let diverged = report
                .align
                .iter()
                .flat_map(|align| align.alignment.failed())
                .map(|frame| report.frames[frame.frame].clone())
                .collect();
            let FuseProduct::Held(held) = report.product else {
                unreachable!("the window's runs always hold their result");
            };
            Settled {
                state: RunState::Fused {
                    at: crate::checkpoints::local_hhmm(held.created_at),
                    unaligned: alignment.unaligned,
                },
                held: Some(held),
                diverged,
                alignment: Some(alignment),
                operation: None,
                failed_file: None,
                working_folder_short: false,
                disk_full: false,
            }
        }
        Ok(Ok(FuseOutcome::Cancelled { .. })) => Settled {
            state: RunState::Idle,
            held: None,
            diverged: Vec::new(),
            alignment: None,
            operation: None,
            failed_file: None,
            working_folder_short: false,
            disk_full: false,
        },
        Ok(Err(err)) => {
            let operation = FailedOperation::from(&err);
            let text = err.to_string();
            let failed_file = frames
                .iter()
                .filter(|frame| text.contains(&frame.display().to_string()))
                .max_by_key(|frame| frame.as_os_str().len())
                .map(|frame| crate::images::file_name(frame));
            let working_folder_short = match (&err, std::path::absolute(scratch_root)) {
                (PipelineError::DiskSpace(short), Ok(root)) => {
                    short.iter().any(|volume| volume.dirs.contains(&root))
                }
                _ => false,
            };
            Settled {
                state: RunState::Failed(text),
                held: None,
                diverged: Vec::new(),
                alignment: None,
                operation: Some(operation),
                failed_file,
                working_folder_short,
                disk_full: storage_full_in(&err),
            }
        }
        Err(_) => Settled {
            state: RunState::Failed("the fuse worker stopped unexpectedly".to_string()),
            held: None,
            diverged: Vec::new(),
            alignment: None,
            operation: Some(FailedOperation::Fusion),
            failed_file: None,
            working_folder_short: false,
            disk_full: false,
        },
    }
}

/// Compacts the project at `path` when most of it is dead data; a failure
/// leaves the project as it was and is only logged.
pub fn compact_quietly(path: &Path) {
    if let Err(err) = project::container::compact_if_mostly_dead(path) {
        tracing::warn!(error = %err, path = %path.display(), "the project could not be compacted");
    }
}

/// A thread compressing one held composite into a blob beside it.
pub type Compression = std::thread::JoinHandle<Result<project::blob::StagedBlob, ProjectError>>;

pub fn spawn_compression(composite: PathBuf) -> Compression {
    std::thread::spawn(move || {
        let dir = composite
            .parent()
            .expect("a held composite sits in its own directory");
        project::blob::stage_plane(
            &composite,
            project::Plane::Composite,
            project::blob::ZSTD_LEVEL,
            dir,
        )
    })
}

/// Joins `handles` and gives each finished blob to the fused entry whose
/// composite it was made from. A failed compression, or a blob whose file is
/// gone, leaves its entry for the save to compress itself.
pub fn attach_compressed(entries: &mut [InMemoryCheckpoint], handles: Vec<(PathBuf, Compression)>) {
    for (composite, handle) in handles {
        let blob = match handle.join() {
            Ok(Ok(blob)) if blob.path.is_file() => blob,
            Ok(Ok(_)) => continue,
            Ok(Err(err)) => {
                tracing::warn!(error = %err, composite = %composite.display(), "the composite could not be compressed in the background");
                continue;
            }
            Err(_) => {
                tracing::warn!(composite = %composite.display(), "the composite compression panicked");
                continue;
            }
        };
        for entry in entries.iter_mut() {
            if let InMemoryKind::Fused(held) = &mut entry.kind
                && held.composite == composite
            {
                held.compressed_composite = Some(Box::new(blob.clone()));
            }
        }
    }
}

#[cfg(test)]
mod export_refusal_tests {
    use super::*;
    use crate::texts::english;
    use focusforge_core::io::RawError;
    use focusforge_core::params::ParamValue;
    use focusforge_core::project::export::{ExportFormat, ExportOptions};

    fn too_large(width: u32, height: u32) -> ExportError {
        ExportError::Project(ProjectError::ExportTooLarge {
            path: PathBuf::from("out.jpg"),
            format: "jpeg".to_string(),
            width,
            height,
            limit: 65_535,
        })
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn too_large_names_the_limit_and_the_size() {
        for (width, height, shown_width, shown_height) in [
            (70_000, 40_000, "70,000", "40,000"),
            (65_536, 12, "65,536", "12"),
            (100_000, 9_999, "100,000", "9,999"),
        ] {
            let lines = export_refusal_lines(&too_large(width, height));
            assert_eq!(
                lines,
                vec![
                    Text::new(TextKey::ExportTooLarge)
                        .value("JPEG")
                        .value("65,535")
                        .value(shown_width)
                        .value(shown_height)
                ]
            );
            assert_eq!(
                english(&lines[0]),
                format!(
                    "JPEG can't be bigger than 65,535 pixels on a side. This image is \
                     {shown_width} \u{d7} {shown_height}."
                )
            );
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn unsupported_samples_name_the_cause() {
        let err = ExportError::Project(ProjectError::ExportUnsupportedSamples {
            path: PathBuf::from("out.png"),
            format: "png".to_string(),
            samples_per_pixel: 4,
        });
        let lines = export_refusal_lines(&err);
        assert_eq!(lines, vec![Text::new(TextKey::ExportExtraChannels)]);
        assert_eq!(
            english(&lines[0]),
            "PNG and JPEG can't save this image's extra channels. Use TIFF."
        );
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn dng_refusals_name_the_cause() {
        let needs_raw = ExportError::Project(ProjectError::ExportDngNeedsRaw {
            path: PathBuf::from("/tmp/out.dng"),
        });
        let lines = export_refusal_lines(&needs_raw);
        assert_eq!(lines, vec![Text::new(TextKey::ExportDngNeedsRaw)]);
        assert_eq!(
            english(&lines[0]),
            "DNG needs a project stacked from camera RAW files; this one was stacked from TIFF \
             or JPEG images."
        );
        let colour = ExportError::Project(ProjectError::ExportDngColour {
            path: PathBuf::from("/tmp/out.dng"),
            source: Box::new(RawError::Unsupported {
                path: PathBuf::from("a.dng"),
                make: "Acme".to_string(),
                model: "M1".to_string(),
                detail: "monochrome sensor".to_string(),
            }),
        });
        let lines = export_refusal_lines(&colour);
        assert_eq!(lines, vec![Text::new(TextKey::ExportDngColour)]);
        assert_eq!(english(&lines[0]), "DNG can't hold this image's colour.");
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn invalid_options_name_the_setting() {
        let mut values = ParamValues::new();
        values.insert("jpeg-quality".to_string(), ParamValue::Int(0));
        let err = ExportOptions::from_values(ExportFormat::Jpeg, &values).unwrap_err();
        let lines = export_refusal_lines(&ExportError::Project(err));
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].key, TextKey::ExportSettingsInvalid);
        let cause = &lines[0].values[0];
        assert!(cause.contains("jpeg-quality"), "{lines:?}");
        assert_eq!(
            english(&lines[0]),
            format!("Some export settings aren't valid: {cause}.")
        );
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn a_write_failure_names_the_file_and_the_cause() {
        let source = ProjectError::Io {
            path: PathBuf::from("/nowhere/out.tif.partial"),
            source: std::io::Error::other("disk full"),
        };
        let cause = source.to_string();
        let lines = export_refusal_lines(&ExportError::Project(ProjectError::ExportWriteFailed {
            path: PathBuf::from("/nowhere/out.tif"),
            source: Box::new(source),
        }));
        assert_eq!(
            lines,
            vec![
                Text::new(TextKey::ExportNotSaved)
                    .value("out.tif")
                    .value(&cause)
            ]
        );
        assert_eq!(english(&lines[0]), format!("Can't save out.tif: {cause}"));
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn a_missing_or_changed_source_is_one_plain_line_each() {
        let detail =
            "missing: /a/a.tif\nchanged: /a/b.tif (found at /c/b.tif)\nunreadable".to_string();
        let export = [
            Text::plain("a.tif \u{2014} missing"),
            Text::plain("b.tif \u{2014} changed"),
            Text::plain("unreadable"),
        ];
        for err in [
            ProjectError::RenderSourcesUnavailable {
                path: PathBuf::from("p.ffp"),
                checkpoint: "c1".to_string(),
                detail: detail.clone(),
            },
            ProjectError::ExportSourcesUnavailable {
                path: PathBuf::from("out.tif"),
                detail: detail.clone(),
            },
        ] {
            let refusal = export_outcome(Ok(Err(ExportError::Project(err)))).unwrap_err();
            assert_eq!(refusal.lines, export);
            assert!(refusal.locate);
        }

        let lines = render_refusal_lines(&PlaneCacheError::Project(
            ProjectError::RenderSourcesUnavailable {
                path: PathBuf::from("p.ffp"),
                checkpoint: "c1".to_string(),
                detail,
            },
        ));
        assert_eq!(
            lines,
            [
                Text::new(TextKey::PaneCheckpointSourcesUnavailable),
                Text::plain("missing: a.tif"),
                Text::plain("changed: b.tif"),
                Text::plain("unreadable"),
            ]
        );
        assert_eq!(
            english(&lines[0]),
            "Cannot show this checkpoint \u{2014} these frames are missing or changed:"
        );
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn a_pane_refusal_is_a_heading_over_the_name() {
        let generic = [Text::new(TextKey::PaneCheckpointUnavailable)];
        let err = PlaneCacheError::Cache(std::io::Error::other("disk full"));
        assert_eq!(render_refusal_lines(&err), generic);
        assert_eq!(render_outcome(Err(Box::new("boom"))), Err(generic.to_vec()));
        assert_eq!(english(&generic[0]), "Cannot show this checkpoint.");

        let missing = frame_refusal_lines(Path::new("/nowhere/x.tif"));
        assert_eq!(
            missing,
            [
                Text::new(TextKey::PaneFrameUnavailable),
                Text::plain("missing: x.tif"),
            ]
        );
        assert_eq!(english(&missing[0]), "Cannot show this frame:");
        let present = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert_eq!(
            frame_refusal_lines(&present)[1],
            Text::plain("changed: Cargo.toml")
        );

        let named = checkpoint_refusal_lines("Retouch 2");
        assert_eq!(
            named,
            [
                Text::new(TextKey::PaneCheckpointNamed),
                Text::plain("Retouch 2"),
            ]
        );
        assert_eq!(english(&named[0]), "Cannot show this checkpoint:");
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn only_a_missing_source_offers_locate() {
        let refusal = export_outcome(Ok(Err(too_large(70_000, 1)))).unwrap_err();
        assert!(!refusal.locate);
        let panicked = export_outcome(Err(Box::new("boom"))).unwrap_err();
        assert!(!panicked.locate);
        assert_eq!(panicked.lines, [Text::new(TextKey::ExportFailed)]);
        assert_eq!(english(&panicked.lines[0]), "Can't export this image.");
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn the_divergence_body_names_up_to_five_frames_and_counts_the_rest() {
        let names: Vec<String> = (1..=7).map(|n| format!("0{n}.tif")).collect();
        let five = "01.tif, 02.tif, 03.tif, 04.tif, 05.tif";
        let many = |further| {
            Text::new(TextKey::DivergenceMany)
                .value(five)
                .count(further)
        };
        for (count, text, shown) in [
            (
                0,
                Text::plain(" could not be aligned and were fused as they are."),
                " could not be aligned and were fused as they are.".to_string(),
            ),
            (
                1,
                Text::new(TextKey::DivergenceOne).value("01.tif"),
                "01.tif could not be aligned and was fused as it is.".to_string(),
            ),
            (
                2,
                Text::new(TextKey::DivergenceSeveral)
                    .value("01.tif")
                    .value("02.tif"),
                "01.tif and 02.tif could not be aligned and were fused as they are.".to_string(),
            ),
            (
                5,
                Text::new(TextKey::DivergenceSeveral)
                    .value("01.tif, 02.tif, 03.tif, 04.tif")
                    .value("05.tif"),
                "01.tif, 02.tif, 03.tif, 04.tif and 05.tif could not be aligned and were fused \
                 as they are."
                    .to_string(),
            ),
            (
                6,
                many(1),
                format!("{five} and 1 more could not be aligned and were fused as they are."),
            ),
            (
                7,
                many(2),
                format!("{five} and 2 more could not be aligned and were fused as they are."),
            ),
        ] {
            let body = divergence_body(&names[..count]);
            assert_eq!(body, text, "{count} names");
            assert_eq!(english(&body), shown, "{count} names");
        }
    }
}

#[cfg(test)]
mod rect_difference_tests {
    use super::*;

    fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
        Rect::new(x, y, width, height)
    }

    fn area(r: Rect) -> u64 {
        u64::from(r.width) * u64::from(r.height)
    }

    /// The pieces cover `a` minus `b` exactly: disjoint, inside `a`, outside
    /// `b`, and as many pixels as `a` has outside `b`.
    fn assert_exact(a: Rect, b: Rect) {
        let pieces = rect_difference(a, b);
        let lost = a.intersect(b).map_or(0, area);
        assert_eq!(
            pieces.iter().copied().map(area).sum::<u64>(),
            area(a) - lost,
            "{a:?} minus {b:?}: {pieces:?}"
        );
        for (i, piece) in pieces.iter().enumerate() {
            assert_eq!(piece.intersect(a), Some(*piece), "{piece:?} leaves {a:?}");
            assert!(piece.intersect(b).is_none(), "{piece:?} meets {b:?}");
            for other in &pieces[i + 1..] {
                assert!(
                    piece.intersect(*other).is_none(),
                    "{piece:?} meets {other:?}"
                );
            }
        }
        assert!(pieces.len() <= 4);
    }

    #[test]
    fn rect_difference_covers_a_minus_b_exactly() {
        let a = rect(10, 10, 8, 6);
        for b in [
            rect(12, 11, 3, 2),
            rect(18, 10, 4, 6),
            rect(6, 6, 6, 6),
            rect(30, 30, 2, 2),
            rect(9, 9, 12, 10),
            a,
            rect(10, 10, 8, 3),
        ] {
            assert_exact(a, b);
        }
        assert_eq!(rect_difference(a, rect(30, 30, 2, 2)), vec![a]);
        assert!(rect_difference(a, rect(9, 9, 12, 10)).is_empty());

        for x in 0..6 {
            for y in 0..6 {
                for width in 1..6 {
                    for height in 1..6 {
                        assert_exact(rect(2, 2, 3, 3), rect(x, y, width, height));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod placed_stroke_tests {
    use super::*;
    use crate::canvas::OverlayDraw;
    use focusforge_core::project::Point;
    use std::num::NonZeroU32;

    const CHECKPOINT: &str = "feedfacecafebeef0123456789abcdef";

    fn dab(x: i32) -> Vec<Point> {
        vec![Point { x, y: 10 }]
    }

    fn frame_stroke(frame: u16, x: i32) -> Op {
        Op::frame_stroke(frame, dab(x), 3.0, 0.5)
    }

    fn checkpoint_stroke(x: i32) -> Op {
        stroke_from(CHECKPOINT, x)
    }

    fn stroke_from(id: &str, x: i32) -> Op {
        Op::BrushStroke {
            source: StrokeSource::Checkpoint(id.to_string()),
            path: dab(x),
            radius: 3.0,
            softness: 0.5,
            mode: BrushMode::Normal,
            opacity: 1.0,
        }
    }

    fn job_of(ops: Vec<Op>) -> RegionRender {
        RegionRender {
            region: Rect::new(0, 0, 48, 32),
            pre: PreImage::Base,
            ops,
            ends_drag: false,
        }
    }

    fn info() -> ZMapInfo {
        ZMapInfo::new(48, 32, 6).unwrap()
    }

    #[test]
    fn fallback_undo_blends_only_the_ops_meeting_its_region() {
        let info = ZMapInfo::new(160, 32, 6).unwrap();
        let at = |x: i32, mode: BrushMode| Op::BrushStroke {
            source: StrokeSource::Frame(1),
            path: dab(x),
            radius: 3.0,
            softness: 0.5,
            mode,
            opacity: 1.0,
        };
        let footprint_of = |op: &Op| blend::footprint(op, info).unwrap().unwrap();
        let region = footprint_of(&at(80, BrushMode::Normal));
        let meets = |op: &Op| footprint_of(op).intersect(region).is_some();

        let near = at(84, BrushMode::Normal);
        let mut ops: Vec<Op> = [10, 30, 130, 150].map(|x| at(x, BrushMode::Normal)).into();
        ops.push(near.clone());
        assert_eq!(
            ops_meeting(info, ops.iter(), region),
            vec![near],
            "of five strokes only the one meeting the region"
        );

        // The closest stroke left of the region that misses it: a Detail
        // stroke over the region reads past it and reaches that neighbour.
        let neighbour = (0..region.x as i32)
            .rev()
            .map(|x| at(x, BrushMode::Normal))
            .find(|op| !meets(op))
            .unwrap();
        let detail = at(80, BrushMode::Detail);
        assert!(blend::read_margin(&detail, info).unwrap() > 0);
        let far = at(10, BrushMode::Normal);
        let ops = [far.clone(), neighbour.clone(), detail.clone()];
        assert_eq!(
            ops_meeting(info, ops.iter(), region),
            vec![neighbour.clone(), detail],
            "the Detail stroke's read margin keeps its neighbour"
        );
        assert!(
            ops_meeting(info, [far, neighbour].iter(), region).is_empty(),
            "without the Detail stroke nothing meets the region"
        );
    }

    #[test]
    fn a_frame_only_job_places_its_strokes_with_their_frames() {
        let job = job_of(vec![frame_stroke(5, 8), frame_stroke(2, 30)]);
        let placed = placed_strokes(info(), &job, &|_| false).unwrap().strokes;
        let sources: Vec<blend::PlacedSource> = placed.iter().map(|p| p.source).collect();
        assert_eq!(
            sources,
            [blend::PlacedSource::Frame(5), blend::PlacedSource::Frame(2)]
        );
    }

    /// A 48 x 32 three-sample 16-bit base of zeros, written under `dir`, as
    /// the input a job renders from.
    fn blank_input(dir: &tempfile::TempDir) -> Arc<RenderInput> {
        blank_input_sized(dir, 48, 32, None)
    }

    /// [`blank_input`] of `width` x `height`, blending on `blender`.
    fn blank_input_sized(
        dir: &tempfile::TempDir,
        width: u32,
        height: u32,
        blender: Option<Blender>,
    ) -> Arc<RenderInput> {
        use focusforge_core::io::{TiffSpec, TiffWriter};

        let frame = dir.path().join("frame.tif");
        let mut writer = TiffWriter::create(
            &frame,
            TiffSpec {
                width,
                height,
                samples_per_pixel: 3,
                description: None,
            },
        )
        .expect("the frame file is created");
        let whole = Rect::new(0, 0, width, height);
        writer
            .write_tile(whole, &vec![0u16; (width * height * 3) as usize])
            .expect("the frame is written");
        writer.finish().expect("the frame is finished");
        let readers = OriginReaders::open(
            &frame,
            FrameSource::Open {
                frames: vec![frame.clone()],
                budget: host_budget(),
                precision: Default::default(),
            },
            Registration::default(),
        )
        .expect("the readers open");
        Arc::new(RenderInput {
            base: Arc::clone(readers.ancestor()),
            checkpoints: HashMap::new(),
            sources: Arc::clone(readers.sources()),
            registration: Registration::default(),
            info: ZMapInfo::new(width, height, 6).unwrap(),
            samples_per_pixel: 3,
            blender,
        })
    }

    #[test]
    fn region_job_span_counts_blended_segments() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let input = blank_input(&dir);
        let queued = |ops: Vec<Op>| {
            Pending::new(job_of(ops), EditSpanFields::default(), &input, None)
                .edit
                .blended
        };

        let line = |points: i32| -> Vec<Point> {
            (0..points).map(|i| Point { x: 4 * i, y: 10 }).collect()
        };
        assert_eq!(
            queued(vec![
                Op::frame_stroke(1, line(5), 3.0, 0.5),
                frame_stroke(2, 8)
            ]),
            4 + 1,
            "a polyline's segments and the one segment of a dab"
        );
        assert_eq!(
            queued(vec![frame_stroke(2, 8)]),
            1,
            "a one-point stroke hands the blend one segment"
        );
    }

    #[test]
    fn the_last_job_of_a_drag_drops_the_running_distances() {
        use crate::brush::{LiveStroke, RunningDistance};

        let dir = tempfile::tempdir().expect("a scratch directory");
        let input = blank_input(&dir);
        let mut stroke = LiveStroke::new(
            StrokeSource::Frame(0),
            3.0,
            0.5,
            BrushMode::Normal,
            1.0,
            10.0,
            10.0,
        );
        stroke.push(8.0, 0.0);
        stroke.take_segment().expect("motion arrived");
        let tick = LiveTick {
            id: stroke.id(),
            whole: Arc::new(stroke.whole_op()),
        };
        let job = job_of(vec![stroke.op_over(job_of(Vec::new()).region)]);
        let job = RegionRender {
            pre: PreImage::Snapshot,
            ..job
        };
        let mut tiles = crate::canvas::ResidentTiles::new(RESIDENT_TILE_SIZE, 48, 32, 3);
        let mut snapshot = tiles.clone();
        let mut distances = RunningDistance::default();
        render_region(
            &input,
            &job,
            Some(&tick),
            &mut tiles,
            &mut snapshot,
            &mut distances,
        )
        .0
        .expect("the tick renders");
        assert!(!distances.is_empty(), "a tick folds its reach");
        let release = RegionRender {
            ends_drag: true,
            ..job_of(Vec::new())
        };
        render_region(
            &input,
            &release,
            None,
            &mut tiles,
            &mut snapshot,
            &mut distances,
        )
        .0
        .expect("the release renders");
        assert!(distances.is_empty(), "the drag's last job drops them");
    }

    /// A live tick whose stroke region holds [`DEVICE_BLEND_MIN_SAMPLES`] goes
    /// to the device, which does not read the running distances; the next tick
    /// over a smaller region blends on the CPU and folds the whole path then.
    #[test]
    fn a_device_tick_leaves_the_running_distances_unfolded() {
        use crate::brush::LiveStroke;

        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let (width, height) = (256, 270);
        assert!(width as usize * height as usize * 3 >= DEVICE_BLEND_MIN_SAMPLES);
        let dir = tempfile::tempdir().expect("a scratch directory");
        let input = blank_input_sized(
            &dir,
            width,
            height,
            Some(Blender::new(shared.device(), shared.queue())),
        );
        let mut stroke = LiveStroke::new(
            StrokeSource::Frame(0),
            140.0,
            0.5,
            BrushMode::Normal,
            1.0,
            128.0,
            135.0,
        );
        let mut tiles = crate::canvas::ResidentTiles::new(RESIDENT_TILE_SIZE, width, height, 3);
        let mut snapshot = tiles.clone();
        let mut distances = RunningDistance::default();
        let mut tick = |region: Rect, dx: f32, distances: &mut RunningDistance| {
            stroke.push(dx, 0.0);
            stroke.take_segment().expect("motion arrived");
            let tick = LiveTick {
                id: stroke.id(),
                whole: Arc::new(stroke.whole_op()),
            };
            let job = RegionRender {
                region,
                pre: PreImage::Snapshot,
                ops: vec![stroke.op_over(region)],
                ends_drag: false,
            };
            render_region(
                &input,
                &job,
                Some(&tick),
                &mut tiles,
                &mut snapshot,
                distances,
            )
            .0
            .expect("the tick renders");
        };
        let whole = Rect::new(0, 0, width, height);
        tick(whole, 8.0, &mut distances);
        tick(whole, 8.0, &mut distances);
        assert!(distances.is_empty(), "device ticks leave the buffer alone");
        let small = Rect::new(0, 0, 48, 32);
        tick(small, 8.0, &mut distances);
        assert!(!distances.is_empty(), "a CPU tick folds the path so far");
    }

    #[test]
    fn a_checkpoint_job_places_its_strokes_on_rendered_slots() {
        const OTHER: &str = "0123456789abcdef0123456789abcdef";
        let held = |id: &str| id == CHECKPOINT || id == OTHER;
        let job = job_of(vec![
            frame_stroke(3, 8),
            checkpoint_stroke(30),
            stroke_from(OTHER, 20),
            checkpoint_stroke(12),
        ]);
        let placed = placed_strokes(info(), &job, &held).unwrap();
        let sources: Vec<blend::PlacedSource> = placed.strokes.iter().map(|p| p.source).collect();
        assert_eq!(
            sources,
            [
                blend::PlacedSource::Frame(3),
                blend::PlacedSource::Rendered(0),
                blend::PlacedSource::Rendered(1),
                blend::PlacedSource::Rendered(0),
            ],
            "one slot per distinct id, frames unchanged"
        );
        assert_eq!(placed.slots, [CHECKPOINT, OTHER]);

        let error = placed_strokes(info(), &job, &|id: &str| id == OTHER)
            .err()
            .expect("an id with no rendered source is refused");
        assert!(error.contains(CHECKPOINT), "{error}");
        assert!(!error.contains(OTHER), "{error}");
    }

    #[test]
    fn the_overlay_skips_a_checkpoint_stroke_it_has_no_colour_for() {
        let whole = Rect::new(0, 0, 48, 32);
        let indices = vec![1u16; 48 * 32];
        let colors = |ops: Vec<Op>| {
            let mut draw = OverlayDraw::for_opacity(6, 1.0);
            draw.ops = ops.into();
            draw.colors(info(), whole, NonZeroU32::MIN, &indices)
        };
        let stored = colors(Vec::new());
        let framed = colors(vec![frame_stroke(4, 8)]);
        assert_ne!(framed, stored, "a frame stroke recolours the overlay");
        assert_eq!(colors(vec![checkpoint_stroke(8)]), stored);
        for ops in [
            vec![frame_stroke(4, 8), checkpoint_stroke(30)],
            vec![checkpoint_stroke(30), frame_stroke(4, 8)],
        ] {
            assert_eq!(
                colors(ops),
                framed,
                "the checkpoint stroke is skipped, the frame stroke beside it still recolours"
            );
        }
    }

    #[test]
    #[ignore = "measurement: one overlay refresh over fixtures/mantis-512 with a checkpoint and a frame Lighten stroke"]
    fn overlay_refresh_time_with_checkpoint_lighten() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512");
        let reference = fixtures.join("reference.tif");
        let frames: Vec<PathBuf> = (0..3)
            .map(|i| fixtures.join(format!("frames/{i:02}.tif")))
            .collect();
        let scratch =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.scratch/overlay-refresh-time");
        std::fs::create_dir_all(&scratch).expect("the scratch directory is created");
        let copy = scratch.join("checkpoint.tif");
        std::fs::copy(&reference, &copy).expect("the reference is copied");
        let source = CheckpointSource {
            stack: Arc::new(TiffStack::open_staged(&copy).expect("the copy opens")),
            path: copy,
            owned: true,
            bytes: 0,
            reads: AtomicU64::new(0),
        };
        let readers = OriginReaders::open(
            &reference,
            FrameSource::Open {
                frames,
                budget: host_budget(),
                precision: Default::default(),
            },
            Registration::default(),
        )
        .expect("the readers open");
        let (width, height) = readers.ancestor().dimensions();
        let info = ZMapInfo::new(width, height, 3).expect("a valid map");
        let whole = Rect::new(0, 0, width, height);
        let lighten = |source: StrokeSource| Op::BrushStroke {
            source,
            path: vec![Point {
                x: width as i32 / 2,
                y: height as i32 / 2,
            }],
            radius: width.max(height) as f32,
            softness: 0.0,
            mode: BrushMode::Lighten,
            opacity: 1.0,
        };
        let indices = vec![0u16; (width * height) as usize];
        let mut draw = OverlayDraw::for_opacity(3, 0.5);
        draw.origin = Some(crate::canvas::SharedOrigin(Arc::new(readers)));
        draw.checkpoint_colors = Arc::new(std::collections::BTreeMap::from([(
            CHECKPOINT.to_string(),
            [250, 190, 10],
        )]));
        draw.checkpoint_sources = crate::canvas::SharedCheckpointSources(HashMap::from([(
            CHECKPOINT.to_string(),
            Arc::new(source),
        )]));
        for (what, source) in [
            ("frame", StrokeSource::Frame(1)),
            (
                "checkpoint",
                StrokeSource::Checkpoint(CHECKPOINT.to_string()),
            ),
        ] {
            draw.ops = Arc::from([lighten(source)]);
            let started = std::time::Instant::now();
            let colors = draw.colors(info, whole, NonZeroU32::MIN, &indices);
            println!(
                "overlay refresh over {width}x{height} with a viewport-filling Lighten stroke from a {what}: {:?}",
                started.elapsed()
            );
            assert_eq!(colors.len(), indices.len());
        }
    }
}
