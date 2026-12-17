// SPDX-License-Identifier: GPL-3.0-only

//! The project container: what a stacking run writes instead of an image.
//!
//! A project is one file. [`container`] describes its layout: a header,
//! records appended one after another and a footer that indexes the live
//! ones and commits them. Three kinds of record exist:
//!
//! ```text
//! manifest.json                  the head's description
//! blobs/<hash>.zst               a plane, zstd-compressed
//! checkpoints/<id>.json          one checkpoint
//! ```
//!
//! A save appends records and a footer and never rewrites a byte; a torn tail
//! after the last valid footer is ignored on open and cut off by the next
//! save. Nothing outside those three paths is ever written, and a test asserts
//! it (`container_layout_is_exactly_the_named_entries`). Two seals of the same
//! inputs produce identical bytes (`the_container_is_reproducible`).
//!
//! # Format commitments
//!
//! The format enumerates four commitments rather than leaving them to
//! whoever built the writer. Each is pinned by a named test in
//! `crates/core/tests/it/project_format.rs`:
//!
//! | Commitment | Where it lives | Test |
//! |---|---|---|
//! | 1. the record layout | [`container`] | `container_layout_is_exactly_the_named_entries` |
//! | 2. a blob kind field | [`BlobRecord::kind`] | `blob_kind_is_recorded_and_required` |
//! | 3. a hash over uncompressed content, algorithm named | [`blob::stage_plane`], [`Manifest::hash_algorithm`] | `hash_is_over_uncompressed_content` |
//! | 4. a fully serialized `Checkpoint` with all four `Op` variants | [`Checkpoint`], [`Op`] | `checkpoint_serializes_every_field_with_no_parent_and_no_ops`, `every_op_variant_round_trips` |
//!
//! Two of the four are **invisible** failures rather than loud ones -- an
//! absent blob kind or a hash taken over compressed bytes produces a
//! project that opens without error and cannot be extended later.
//!
//! # What this format deliberately does not do
//!
//! No undo/redo kept across a session, no merging two branches, no drawn
//! tree or graph, no browser.
//!
//! # What `core` does not do
//!
//! Nothing here prints. Unresolved sources come back as **data**
//! ([`Project::unresolved_sources`]) and reporting them is the CLI's.

pub mod append;
pub mod blob;
pub mod capture_log;
pub mod checkpoint;
pub mod container;
pub mod error;
pub mod export;
pub mod manifest;
pub mod pixel_grid;
mod render;
pub mod review;
pub mod seal;
pub mod validate;

#[cfg(feature = "test-algorithms")]
use std::cell::Cell;
#[cfg(feature = "test-algorithms")]
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

pub use append::{
    AppendRequest, Deleted, append, append_at_precision, append_op_chain, append_ops,
    append_ops_onto, delete_checkpoint, delete_checkpoint_in,
};
pub use blob::{
    FileStamp, Plane, PlaneBlob, StagedBlob, short_hash, source_hash, source_hash_change_checked,
    source_hash_single_threaded, stack_fingerprint,
};
pub use checkpoint::{
    BrushMode, Checkpoint, FuseRecord, History, Op, Point, StrokeSource, strokes_using_in,
};
pub use container::partial_path;
use container::{ContainerWriter, Index};
pub use error::ProjectError;
pub use export::{export_checkpoint, export_held, export_pending};
pub use manifest::{
    AlignRecord, BlobKind, BlobRecord, ByteOrderTag, Manifest, Metrics, PlaneRef, SecondAxisValue,
    SourceCapture, SourceRef, SourceResolution, required_format_version,
};
use manifest::{FORMAT_VERSION, FormatProbe};
pub use pixel_grid::{GridMismatch, PixelGrid};
pub use render::{
    CheckpointImage, PendingState, check_checkpoint_sources, render_checkpoint,
    render_unsaved_checkpoint,
};
pub use review::ReviewMetrics;
pub use seal::{
    GONE_KEY, HeldCheckpoint, InMemoryCheckpoint, InMemoryKind, ParentRef, SealRequest,
    SealedProject, entry_colour_index, held_index, held_key, kept_entries, now_unix, seal,
    seal_at_precision, seal_in_memory, seal_in_memory_opened, stroke_chain,
};
pub use validate::{
    FingerprintMismatch, Opened, PendingProject, SourceCheck, Validation, check_sources,
};

/// Decompresses `which` into an uncompressed TIFF (the composite) or Z-Map
/// file at `path`: writes a `.partial` sibling first and renames it onto
/// `path` only once [`Project::read_plane_into`] has verified the blob's
/// hash, so a tampered blob leaves nothing behind rather than a corrupt
/// image.
#[cfg(feature = "test-algorithms")]
pub fn materialize_plane(
    project: &mut Project,
    which: Plane,
    path: &Path,
) -> Result<(), ProjectError> {
    match which {
        Plane::Composite => {
            let plane_ref = project.plane(which).clone();
            let partial = partial_path(path);
            let writer = crate::io::TiffWriter::create(
                &partial,
                crate::io::TiffSpec {
                    width: plane_ref.width,
                    height: plane_ref.height,
                    samples_per_pixel: plane_ref.samples_per_pixel,
                    description: Some(plane_ref.description.clone()),
                },
            )
            .map_err(|err| ProjectError::container(&partial, err))?;
            stream_plane(project, &plane_ref, &partial, path, writer)
        }
        Plane::ZMap => {
            let head = project.checkpoint().clone();
            materialize_zmap(project, &head, path)
        }
    }
}

/// The `finish()`/`write_tile()` half of both writers `materialize_plane`
/// drives, so the streaming loop below has one shape rather than two
/// near-copies.
trait PlaneWriter {
    fn write_tile(&mut self, rect: crate::io::Rect, samples: &[u16]) -> Result<(), String>;
    fn finish(self) -> Result<(), String>;
}

impl PlaneWriter for crate::io::TiffWriter {
    fn write_tile(&mut self, rect: crate::io::Rect, samples: &[u16]) -> Result<(), String> {
        crate::io::TiffWriter::write_tile(self, rect, samples).map_err(|err| err.to_string())
    }
    fn finish(self) -> Result<(), String> {
        crate::io::TiffWriter::finish(self).map_err(|err| err.to_string())
    }
}

impl PlaneWriter for crate::zmap::ZMapWriter {
    fn write_tile(&mut self, rect: crate::io::Rect, samples: &[u16]) -> Result<(), String> {
        crate::zmap::ZMapWriter::write_tile(self, rect, samples).map_err(|err| err.to_string())
    }
    fn finish(self) -> Result<(), String> {
        crate::zmap::ZMapWriter::finish(self).map_err(|err| err.to_string())
    }
}

fn stream_plane<W: PlaneWriter>(
    project: &mut Project,
    plane_ref: &PlaneRef,
    partial: &Path,
    final_path: &Path,
    writer: W,
) -> Result<(), ProjectError> {
    let outcome = stream_bands(project, plane_ref, final_path, writer)
        .and_then(|writer| {
            writer
                .finish()
                .map_err(|err| ProjectError::container(final_path, err))
        })
        .and_then(|()| {
            std::fs::rename(partial, final_path).map_err(|err| ProjectError::io(final_path, err))
        });
    if outcome.is_err() {
        let _ = std::fs::remove_file(partial);
    }
    outcome
}

/// The `read_plane_ref_into`/`write_tile` loop [`stream_plane`] drives,
/// stopping short of `finish()`.
fn stream_bands<W: PlaneWriter>(
    project: &mut Project,
    plane_ref: &PlaneRef,
    final_path: &Path,
    mut writer: W,
) -> Result<W, ProjectError> {
    let mut failure: Option<String> = None;
    project.read_plane_ref_into(plane_ref, None, &mut |band, rect| {
        if failure.is_some() {
            return;
        }
        if let Err(err) = writer.write_tile(rect, band) {
            failure = Some(err);
        }
    })?;
    match failure {
        Some(err) => Err(ProjectError::container(final_path, err)),
        None => Ok(writer),
    }
}

/// The composite extent (width, height, frame count) of `id`'s fused
/// ancestor.
pub(super) fn fused_extent(project: &Project, id: &str) -> Result<(u32, u32, u32), ProjectError> {
    let record = project.fuse_state(id)?;
    Ok((
        record.composite.width,
        record.composite.height,
        record.composite.frame_count,
    ))
}

/// Streams a Z-Map that is not necessarily the project's head: `checkpoint`
/// names its own `zmap_blob`, resolved against [`Manifest::blobs`] to its
/// `full` record. `materialize_plane` delegates here for the head's
/// `Plane::ZMap`.
pub fn materialize_zmap(
    project: &mut Project,
    checkpoint: &Checkpoint,
    path: &Path,
) -> Result<(), ProjectError> {
    let mut plane_ref = project.manifest().zmap.clone();
    (plane_ref.width, plane_ref.height, plane_ref.frame_count) =
        fused_extent(project, &checkpoint.id)?;
    plane_ref.blob = full_blob(
        &project.manifest().blobs,
        &checkpoint.zmap_blob,
        project.path(),
    )?
    .hash
    .clone();

    let partial = partial_path(path);
    let info = crate::zmap::ZMapInfo::new(plane_ref.width, plane_ref.height, plane_ref.frame_count)
        .map_err(|err| ProjectError::container(&partial, err))?;
    let writer = crate::zmap::ZMapWriter::create(&partial, info)
        .map_err(|err| ProjectError::container(&partial, err))?;
    stream_plane(project, &plane_ref, &partial, path, writer)
}

/// The `full` [`BlobRecord`] named `hash`, or [`ProjectError::MissingEntry`]
/// when the project lists none.
pub(super) fn full_blob<'a>(
    blobs: &'a [BlobRecord],
    hash: &str,
    path: &Path,
) -> Result<&'a BlobRecord, ProjectError> {
    blobs
        .iter()
        .find(|b| b.kind == BlobKind::Full && b.hash == hash)
        .ok_or_else(|| ProjectError::MissingEntry {
            path: path.to_path_buf(),
            entry: blob_entry(hash),
        })
}

use crate::algorithm::StackAlgorithm;
use crate::defect_repair::DefectSettings;
use crate::equalize::EqualizeSettings;
use crate::io::RawPrecision;
use crate::io::raw::{HighlightClip, document_clip, narrow_document_band};
use crate::params::{ParamDesc, ParamKind, ParamValue, ParamValues, validate};
use crate::tile::{Rect, Sample, SampleFormat};
use crate::timing::{measurement_scope, measurement_scope_with_fields};

/// The alignment switch: `align`. The settings panel's align section renders
/// exactly this schema, ahead of the algorithm's own parameters.
pub static ALIGN_PARAMS: LazyLock<Vec<ParamDesc>> = LazyLock::new(|| {
    vec![ParamDesc {
        id: "align".to_string(),
        label: "Enabled".to_string(),
        help: "Registers every frame onto the reference before fusing; \
               off fuses the frames as read."
            .to_string(),
        kind: ParamKind::Bool,
        default: ParamValue::Bool(true),
        advanced: false,
        auto: None,
        host_default: None,
        enabled_by: None,
        stack_max: None,
    }]
});

/// The project parameters that act after fusing: `auto-crop`. The settings
/// panel's finish section renders exactly this schema.
pub static FINISH_PARAMS: LazyLock<Vec<ParamDesc>> = LazyLock::new(|| {
    vec![ParamDesc {
        id: "auto-crop".to_string(),
        label: "Auto-crop".to_string(),
        help: "Trims the result to the area every aligned frame covers; turn \
                   it off to keep the full frame."
            .to_string(),
        kind: ParamKind::Bool,
        default: ParamValue::Bool(true),
        advanced: false,
        auto: None,
        host_default: None,
        enabled_by: None,
        stack_max: None,
    }]
});

/// The default of `hot-pixel-threshold`: how many times its neighbourhood's
/// spread a pixel must differ from the neighbourhood's median to count as a
/// hot pixel.
pub const HOT_PIXEL_THRESHOLD_DEFAULT: f64 = 7.0;

/// The project parameters that change the frames before alignment and
/// fusing: brightness equalization and sensor-defect removal. The settings
/// panel's prepare section renders exactly this schema.
pub static PREPARE_PARAMS: LazyLock<Vec<ParamDesc>> = LazyLock::new(|| {
    vec![
        ParamDesc {
            id: "equalize".to_string(),
            label: "Equalize brightness".to_string(),
            help: "Evens out brightness between frames before they are \
                   aligned by giving each frame one gain, the same on every \
                   channel, that brings its average brightness to a target \
                   shared by all frames, leaving the source files unchanged."
                .to_string(),
            kind: ParamKind::Bool,
            default: ParamValue::Bool(false),
            advanced: true,
            auto: None,
            host_default: None,
            enabled_by: None,
            stack_max: None,
        },
        ParamDesc {
            id: "equalize-max-gain".to_string(),
            label: "Max brightness boost (\u{00D7})".to_string(),
            help: "Only used when brightness equalization is on: the largest \
                   change in brightness a frame may get in either direction, \
                   so 1.25 allows gains from 0.8 to 1.25."
                .to_string(),
            kind: ParamKind::Float {
                min: 1.01,
                max: 2.0,
                step: 0.01,
                logarithmic: false,
            },
            default: ParamValue::Float(1.25),
            advanced: true,
            auto: None,
            host_default: None,
            enabled_by: None,
            stack_max: None,
        },
        ParamDesc {
            id: "equalize-target".to_string(),
            label: "Target brightness (stops)".to_string(),
            help: "Only used when brightness equalization is on: 0.0 keeps \
                   the average brightness of the stacked sources, and each \
                   stop up or down doubles or halves that shared target for \
                   every frame, leaving the source files unchanged."
                .to_string(),
            kind: ParamKind::Float {
                min: -0.5,
                max: 0.5,
                step: 0.1,
                logarithmic: false,
            },
            default: ParamValue::Float(0.0),
            advanced: true,
            auto: None,
            host_default: None,
            enabled_by: None,
            stack_max: None,
        },
        ParamDesc {
            id: "defect-removal".to_string(),
            label: "Remove sensor defects".to_string(),
            help: "Replaces stuck, hot and dead sensor pixels from their \
                   neighbours before the frames are aligned, leaving the \
                   source files unchanged."
                .to_string(),
            kind: ParamKind::Bool,
            default: ParamValue::Bool(false),
            advanced: true,
            auto: None,
            host_default: None,
            enabled_by: None,
            stack_max: None,
        },
        ParamDesc {
            id: "hot-pixels".to_string(),
            label: "Find hot pixels".to_string(),
            help: "Only used when defect removal is on: finds pixels that \
                   differ from their neighbours at the same position in more \
                   than half the frames."
                .to_string(),
            kind: ParamKind::Bool,
            default: ParamValue::Bool(true),
            advanced: true,
            auto: None,
            host_default: None,
            enabled_by: None,
            stack_max: None,
        },
        ParamDesc {
            id: "hot-pixel-threshold".to_string(),
            label: "Hot pixel threshold".to_string(),
            help: "Only used when hot pixels are found automatically: how \
                   many times its neighbourhood's spread a pixel must differ \
                   from the neighbourhood's median to count as a hot pixel; \
                   higher finds fewer."
                .to_string(),
            kind: ParamKind::Float {
                min: 2.0,
                max: 50.0,
                step: 0.5,
                logarithmic: false,
            },
            default: ParamValue::Float(HOT_PIXEL_THRESHOLD_DEFAULT),
            advanced: true,
            auto: None,
            host_default: None,
            enabled_by: None,
            stack_max: None,
        },
        ParamDesc {
            id: "defect-grow-radius".to_string(),
            label: "Grow defect mask".to_string(),
            help: "Only used with a defect mask file: widens every painted \
                   defect by this many pixels; 0 keeps the mask as painted."
                .to_string(),
            kind: ParamKind::Int { min: 0, max: 16 },
            default: ParamValue::Int(0),
            advanced: true,
            auto: None,
            host_default: None,
            enabled_by: None,
            stack_max: None,
        },
    ]
});

/// The project-level parameter schema, [`ALIGN_PARAMS`], [`FINISH_PARAMS`] then
/// [`PREPARE_PARAMS`]: values that describe how a project was prepared rather
/// than any one algorithm's own settings. `focusforge-cli stack` reads it
/// (`--no-crop`, `--set`) and the `algorithms` listing prints it.
pub static PROJECT_PARAMS: LazyLock<Vec<ParamDesc>> = LazyLock::new(|| {
    ALIGN_PARAMS
        .iter()
        .chain(FINISH_PARAMS.iter())
        .chain(PREPARE_PARAMS.iter())
        .cloned()
        .collect()
});

/// The project parameter schema for a run fused by `method`:
/// [`PROJECT_PARAMS`] with the defaults the method declares through
/// [`StackAlgorithm::project_defaults`]. Every front end resolves project
/// parameters against this schema, so a default is the same in the settings
/// panel, on the command line and in a listing.
pub fn params_for(method: &dyn StackAlgorithm) -> Vec<ParamDesc> {
    params_for_group(&PROJECT_PARAMS, method)
}

/// `group` ([`ALIGN_PARAMS`], [`PREPARE_PARAMS`], [`FINISH_PARAMS`] or [`PROJECT_PARAMS`]) with
/// the defaults `method` declares through [`StackAlgorithm::project_defaults`].
/// The declarations are checked against the whole project schema, so one for a
/// parameter outside `group` is still validated.
pub fn params_for_group(group: &[ParamDesc], method: &dyn StackAlgorithm) -> Vec<ParamDesc> {
    let declared: ParamValues = method
        .project_defaults()
        .iter()
        .map(|(id, value)| (id.to_string(), value.clone()))
        .collect();
    validate(&PROJECT_PARAMS, &declared)
        .expect("a method's project defaults satisfy the project schema");
    group
        .iter()
        .map(|desc| {
            let mut desc = desc.clone();
            if let Some(default) = declared.get(&desc.id) {
                desc.default = default.clone();
            }
            desc
        })
        .collect()
}

/// The settings brightness equalization runs with, `None` when the
/// `equalize` switch is off. An absent key reads as its default in `schema`,
/// the schema [`params_for`] returns for the run's fusion method.
pub fn equalization_settings(
    schema: &[ParamDesc],
    values: &ParamValues,
) -> Option<EqualizeSettings> {
    let read = |id: &str| {
        let desc = schema
            .iter()
            .find(|d| d.id == id)
            .expect("the project schema declares the equalization parameters");
        values.get(id).unwrap_or(&desc.default).clone()
    };
    read("equalize").as_bool().filter(|&on| on).and_then(|_| {
        Some(EqualizeSettings {
            max_gain: read("equalize-max-gain").as_f64()?,
            target_stops: read("equalize-target").as_f64()?,
        })
    })
}

/// The settings sensor defect repair runs with, `None` when the
/// `defect-removal` switch is off or neither source is active: the hot-pixel
/// detection (`hot-pixels`) and the painted mask file `mask`. An absent key
/// reads as its default in `schema`.
pub fn defect_settings(
    schema: &[ParamDesc],
    values: &ParamValues,
    mask: Option<&Path>,
) -> Option<DefectSettings> {
    let read = |id: &str| {
        let desc = schema
            .iter()
            .find(|d| d.id == id)
            .expect("the project schema declares the defect parameters");
        values.get(id).unwrap_or(&desc.default).clone()
    };
    read("defect-removal").as_bool().filter(|&on| on)?;
    let hot_pixels = read("hot-pixels").as_bool()?;
    if !hot_pixels && mask.is_none() {
        return None;
    }
    Some(DefectSettings {
        hot_pixel_threshold: if hot_pixels {
            Some(read("hot-pixel-threshold").as_f64()?)
        } else {
            None
        },
        mask: mask.map(Path::to_path_buf),
        grow_radius: u32::try_from(read("defect-grow-radius").as_i64()?).ok()?,
    })
}

/// The project file's extension.
pub const PROJECT_EXTENSION: &str = "ffp";

/// The content-hash algorithm, named in every manifest rather than implied.
pub const HASH_ALGORITHM: &str = "blake3";

/// Roughly how many decompressed bytes one band of [`Project::read_plane_into`]
/// holds. A reusable buffer of this size, never a whole plane -- the same
/// discipline [`blob::stage_plane`] uses on the way in.
const READ_BAND_BYTES: usize = 4 << 20;

/// A project opened for reading: enough to prove the round-trip and to drive
/// `focusforge-cli export`. The GUI editor opens one for editing.
pub struct Project {
    path: PathBuf,
    file: File,
    /// The records of the committed state; [`Self::index`] adds a pending
    /// save's.
    index: Arc<Index>,
    /// The appends of a save in progress, written by [`Self::commit`].
    pending: Option<ContainerWriter>,
    /// Whether `manifest` changed since it was last written.
    manifest_changed: bool,
    manifest: Arc<Manifest>,
    checkpoint: Checkpoint,
    history: Arc<History>,
    /// Every blob hashed in full since open, each once, in order of first
    /// verification: `(hash, uncompressed bytes)`. Verification is lazy --
    /// a blob outside this list has not been checked yet, and one on it is
    /// not hashed again.
    verified: Vec<(String, u64)>,
    /// Plane reads started since open, per blob hash.
    #[cfg(feature = "test-algorithms")]
    plane_reads: HashMap<String, u32>,
    /// The fingerprint mismatch [`PendingProject::proceed`] accepted to
    /// produce this project, carried forward as a warning.
    accepted_mismatch: Option<FingerprintMismatch>,
    /// A folder [`Self::relocate_sources`] pointed every source at, in
    /// memory only -- never written to the `.ffp`.
    relocated: Option<PathBuf>,
}

#[cfg(feature = "test-algorithms")]
thread_local! {
    static STRUCTURAL_OPENS: Cell<u64> = const { Cell::new(0) };
}

/// How many times this thread has parsed a project's checkpoints to open it.
#[doc(hidden)]
#[cfg(feature = "test-algorithms")]
pub fn structural_opens() -> u64 {
    STRUCTURAL_OPENS.with(Cell::get)
}

/// A project's parsed state, cheap to clone and to send to another thread:
/// see [`Project::snapshot`].
#[derive(Clone)]
pub struct ProjectSnapshot {
    path: PathBuf,
    index: Arc<Index>,
    manifest: Arc<Manifest>,
    history: Arc<History>,
    /// False when the state held changes not yet committed to the file.
    committed: bool,
    accepted_mismatch: Option<FingerprintMismatch>,
    relocated: Option<PathBuf>,
}

impl std::fmt::Debug for ProjectSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectSnapshot")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl ProjectSnapshot {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Opens the project file on a new handle over this parsed state when
    /// the file still ends with the footer the state was read from: its
    /// length and its index hash are unchanged. Otherwise the file is opened
    /// in full, as [`Project::open_unhashed`] does. Either way the located
    /// folder and the accepted mismatch carry over, and no blob counts as
    /// verified yet.
    pub fn open(&self) -> Result<Project, ProjectError> {
        let file = File::open(&self.path).map_err(|source| ProjectError::io(&self.path, source))?;
        let mut project = if self.committed && self.index.is_committed_state_of(&file) {
            Project {
                path: self.path.clone(),
                file,
                index: Arc::clone(&self.index),
                pending: None,
                manifest_changed: false,
                manifest: Arc::clone(&self.manifest),
                checkpoint: self.history.get(&self.manifest.checkpoint)?.clone(),
                history: Arc::clone(&self.history),
                verified: Vec::new(),
                #[cfg(feature = "test-algorithms")]
                plane_reads: HashMap::new(),
                accepted_mismatch: None,
                relocated: None,
            }
        } else {
            Project::open_unhashed(&self.path)?
        };
        project.accepted_mismatch = self.accepted_mismatch.clone();
        project.relocated = self.relocated.clone();
        Ok(project)
    }
}

impl Project {
    /// Opens `path`: refuses a foreign file, a truncated container or a
    /// manifest or checkpoint that does not parse; refuses a structurally
    /// broken history (a missing blob, a Z-Map blob with no record, an
    /// op-less checkpoint without a fuse record, a `stack_fingerprint`
    /// disagreeing with its sources); verifies the head's own Z-Map
    /// by hash. Never reads a source frame.
    pub fn open(path: &Path) -> Result<Self, ProjectError> {
        Self::open_structural(path, true)
    }

    /// [`Self::open`] without hashing the head's Z-Map: every structural
    /// check runs, and no blob is hashed until it is first read.
    pub fn open_unhashed(path: &Path) -> Result<Self, ProjectError> {
        Self::open_structural(path, false)
    }

    fn open_structural(path: &Path, hash_head: bool) -> Result<Self, ProjectError> {
        let file = File::open(path).map_err(|source| ProjectError::io(path, source))?;
        let index = Index::read_from(&file, path)?;
        if !index.contains("manifest.json") {
            return Err(ProjectError::NotAProject {
                path: path.to_path_buf(),
            });
        }
        let manifest_bytes = read_entry_bytes(&file, &index, path, "manifest.json")?;
        let probe: FormatProbe = serde_json::from_slice(&manifest_bytes).map_err(|err| {
            let field = if err.classify() == serde_json::error::Category::Data {
                "format_version: "
            } else {
                ""
            };
            ProjectError::container(path, format!("manifest.json: {field}{err}"))
        })?;
        let found = probe.format_version.unwrap_or(1);
        if found > FORMAT_VERSION {
            return Err(ProjectError::NewerFormat {
                path: path.to_path_buf(),
                found,
                supported: FORMAT_VERSION,
            });
        }
        if let Some(value) = &probe.raw_precision
            && value
                .as_str()
                .is_none_or(|name| name.parse::<RawPrecision>().is_err())
        {
            return Err(ProjectError::container(
                path,
                format!("manifest.json: raw_precision: unknown value {value}; expected f16 or f32"),
            ));
        }
        let manifest: Manifest = serde_json::from_slice(&manifest_bytes)
            .map_err(|err| ProjectError::container(path, format!("manifest.json: {err}")))?;

        #[cfg(feature = "test-algorithms")]
        STRUCTURAL_OPENS.with(|count| count.set(count.get() + 1));
        let names: Vec<&str> = index
            .names()
            .filter(|name| {
                name.strip_prefix("checkpoints/")
                    .is_some_and(|rest| rest.ends_with(".json"))
            })
            .collect();
        let _open =
            measurement_scope_with_fields("project_open", 0, 0, names.len() as u64, 0, false, 0);
        let parse = measurement_scope("project_open_parse");
        let checkpoints = names
            .into_iter()
            .map(|name| read_json::<Checkpoint>(&file, &index, path, name))
            .collect::<Result<Vec<_>, _>>()?;
        let history = History::build(checkpoints, path)?;
        drop(parse);
        let checkpoint = history
            .get(&manifest.checkpoint)
            .map_err(|_| ProjectError::MissingEntry {
                path: path.to_path_buf(),
                entry: format!("checkpoints/{}.json", manifest.checkpoint),
            })?
            .clone();

        for blob in &manifest.blobs {
            let name = blob_entry(&blob.hash);
            if !index.contains(&name) {
                return Err(ProjectError::MissingEntry {
                    path: path.to_path_buf(),
                    entry: name,
                });
            }
        }
        for c in history.all() {
            full_blob(&manifest.blobs, &c.zmap_blob, path)?;
            match &c.fuse {
                Some(fuse) => {
                    let Some(composite) = manifest
                        .blobs
                        .iter()
                        .find(|b| b.hash == fuse.composite.blob)
                    else {
                        return Err(ProjectError::MissingEntry {
                            path: path.to_path_buf(),
                            entry: format!("blobs/{}.zst", fuse.composite.blob),
                        });
                    };
                    if composite.kind == BlobKind::Full
                        && fuse.sources.first().is_some_and(|source| {
                            crate::io::has_extension(
                                Path::new(&source.path),
                                crate::io::RAW_EXTENSIONS,
                            )
                        })
                    {
                        return Err(ProjectError::ClippedRawResult {
                            path: path.to_path_buf(),
                        });
                    }
                    if c.stack_fingerprint != blob::stack_fingerprint(&fuse.sources) {
                        return Err(ProjectError::FingerprintDisagrees {
                            path: path.to_path_buf(),
                            checkpoint: c.id.clone(),
                        });
                    }
                }
                None if c.ops.is_empty() => {
                    return Err(ProjectError::container(
                        path,
                        format!(
                            "checkpoints/{}.json: an op-less checkpoint has no fuse record",
                            c.id
                        ),
                    ));
                }
                None => {
                    let Some(parent_id) = c.parent.as_deref() else {
                        return Err(ProjectError::OpsWithoutParent {
                            path: path.to_path_buf(),
                            checkpoint: c.id.clone(),
                        });
                    };
                    let parent = history.get(parent_id)?;
                    if c.stack_fingerprint != parent.stack_fingerprint {
                        return Err(ProjectError::FingerprintDisagrees {
                            path: path.to_path_buf(),
                            checkpoint: c.id.clone(),
                        });
                    }
                }
            }
        }
        if manifest.stack_fingerprint != checkpoint.stack_fingerprint
            || manifest.stack_fingerprint != blob::stack_fingerprint(&manifest.sources)
        {
            return Err(ProjectError::FingerprintDisagrees {
                path: path.to_path_buf(),
                checkpoint: checkpoint.id.clone(),
            });
        }

        let mut project = Project {
            path: path.to_path_buf(),
            file,
            index: Arc::new(index),
            pending: None,
            manifest_changed: false,
            manifest: Arc::new(manifest),
            checkpoint,
            history: Arc::new(history),
            verified: Vec::new(),
            #[cfg(feature = "test-algorithms")]
            plane_reads: HashMap::new(),
            accepted_mismatch: None,
            relocated: None,
        };
        if hash_head {
            let mut head_ref = project.manifest.zmap.clone();
            head_ref.blob = project.checkpoint.zmap_blob.clone();
            let _hash = measurement_scope("project_open_zmap_hash");
            project.read_plane_ref_into(&head_ref, None, &mut |_, _| {})?;
        }
        Ok(project)
    }

    /// The parsed state of this project's committed file, to reopen on
    /// another thread with [`ProjectSnapshot::open`] without parsing it
    /// again. A save in progress is not part of it.
    pub fn snapshot(&self) -> ProjectSnapshot {
        ProjectSnapshot {
            path: self.path.clone(),
            index: Arc::clone(&self.index),
            manifest: Arc::clone(&self.manifest),
            history: Arc::clone(&self.history),
            committed: self.pending.is_none() && !self.manifest_changed,
            accepted_mismatch: self.accepted_mismatch.clone(),
            relocated: self.relocated.clone(),
        }
    }

    /// Takes over the located folder and the accepted fingerprint mismatch
    /// of `other`, an earlier state of the same project.
    pub fn carry_session_state(&mut self, other: &Project) {
        self.accepted_mismatch = other.accepted_mismatch.clone();
        self.relocated = other.relocated.clone();
    }

    /// Every blob hashed in full since open, each once, in order of first
    /// verification: `(hash, uncompressed bytes)`. Verification is lazy,
    /// so a blob this project has not read yet is not in this list; a blob
    /// on it is not hashed again while the project stays open.
    #[cfg(feature = "test-algorithms")]
    pub fn verified_blobs(&self) -> &[(String, u64)] {
        &self.verified
    }

    /// How many plane reads of the blob `blob` this project has started
    /// since open, whether or not they ran to the last row.
    #[cfg(feature = "test-algorithms")]
    pub fn plane_reads(&self, blob: &str) -> u32 {
        self.plane_reads.get(blob).copied().unwrap_or(0)
    }

    /// The fingerprint mismatch a [`PendingProject::proceed`] accepted to
    /// produce this project, plus the count of sources this project cannot
    /// resolve, as data rather than a printed message.
    pub fn validation(&self) -> Validation {
        Validation {
            unresolved_sources: self.unresolved_sources().count(),
            accepted_mismatch: self.accepted_mismatch.clone(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn checkpoint(&self) -> &Checkpoint {
        &self.checkpoint
    }

    /// Every checkpoint of this project, indexed and validated.
    pub fn history(&self) -> &History {
        &self.history
    }

    /// The whole checkpoint chain, head first, walking [`Checkpoint::parent`]
    /// down to the original parentless one.
    #[cfg(feature = "test-algorithms")]
    pub fn checkpoint_chain(&self) -> Result<Vec<Checkpoint>, ProjectError> {
        Ok(self
            .history
            .ancestors(&self.checkpoint.id)?
            .into_iter()
            .cloned()
            .collect())
    }

    /// The composite, alignment, crop, sources and metrics of the fuse
    /// `checkpoint` sits under: the nearest op-less ancestor's own
    /// [`Checkpoint::fuse`] record.
    pub fn fuse_state(&self, checkpoint: &str) -> Result<FuseRecord, ProjectError> {
        self.fuse_record(checkpoint).cloned()
    }

    /// [`Self::fuse_state`], borrowed.
    pub fn fuse_record(&self, checkpoint: &str) -> Result<&FuseRecord, ProjectError> {
        Ok(self
            .fused_ancestor(checkpoint)?
            .fuse
            .as_ref()
            .expect("open refuses an op-less checkpoint without a fuse record"))
    }

    /// The pixel grid `fuse` renders on, with its sources resolved through
    /// [`Self::source_path`] so a held fuse made from the same files
    /// compares equal.
    pub fn pixel_grid<'a>(&self, fuse: &'a FuseRecord) -> PixelGrid<'a> {
        PixelGrid {
            hashes: Some(fuse.sources.iter().map(|s| s.hash.as_str()).collect()),
            paths: fuse.sources.iter().map(|s| self.source_path(s)).collect(),
            registration: &fuse.registration,
            width: fuse.composite.width,
            height: fuse.composite.height,
        }
    }

    /// Why `candidate` cannot be painted from while `edited` is being
    /// edited, `None` when their pixels line up one-to-one. Each id is
    /// judged through the fuse it renders against, so retouch checkpoints on
    /// one fuse are always compatible. A held retouch entry is judged by the
    /// caller through its fused parent.
    pub fn grid_mismatch(
        &self,
        edited: &str,
        candidate: &str,
    ) -> Result<Option<GridMismatch>, ProjectError> {
        let (edited, candidate) = (self.fuse_state(edited)?, self.fuse_state(candidate)?);
        Ok(self
            .pixel_grid(&edited)
            .mismatch(&self.pixel_grid(&candidate)))
    }

    /// The nearest ancestor of `id` (self included) whose `ops` is empty --
    /// the checkpoint whose fuse `id`'s Z-Map renders against.
    pub(super) fn fused_ancestor(&self, id: &str) -> Result<&Checkpoint, ProjectError> {
        self.history
            .ancestors(id)?
            .into_iter()
            .find(|c| c.ops.is_empty())
            .ok_or_else(|| {
                ProjectError::container(&self.path, "no fused ancestor in the checkpoint chain")
            })
    }

    /// Where one recorded source is looked for: under a located folder
    /// ([`Self::relocate_sources`]) when one is set, by its recorded file
    /// name; otherwise relative to the project's own directory when it was
    /// recorded as a descendant, or the absolute path exactly as it was
    /// given.
    pub fn source_path(&self, source: &SourceRef) -> PathBuf {
        if let Some(folder) = &self.relocated {
            let name = Path::new(&source.path)
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(&source.path));
            return folder.join(name);
        }
        match source.resolution {
            SourceResolution::Relative => self
                .path
                .parent()
                .unwrap_or(Path::new("."))
                .join(&source.path),
            SourceResolution::AsGiven => PathBuf::from(&source.path),
        }
    }

    /// Points every recorded source at `folder`, by file name, in memory
    /// only -- nothing is written to the `.ffp`. What a `Find frames…`
    /// resolution applies once the folder has been verified
    /// ([`check_sources`]) against the sources' recorded content.
    pub fn relocate_sources(&mut self, folder: PathBuf) {
        self.relocated = Some(folder);
    }

    /// The records of this project, a save in progress included.
    pub(super) fn index(&self) -> &Index {
        self.pending
            .as_ref()
            .map_or(&*self.index, ContainerWriter::index)
    }

    fn writer(&mut self) -> Result<&mut ContainerWriter, ProjectError> {
        if self.pending.is_none() {
            self.pending = Some(ContainerWriter::append(&self.path, &self.index)?);
        }
        Ok(self.pending.as_mut().expect("the writer was just opened"))
    }

    /// Adds the staged blob to the pending save, unless the project already
    /// holds that hash.
    pub(super) fn put_blob(&mut self, blob: &StagedBlob) -> Result<(), ProjectError> {
        blob::put_staged(self.writer()?, blob)
    }

    /// Compresses the staged plane at `source` straight into the pending
    /// save, unless the project already holds that hash.
    pub(super) fn put_plane(
        &mut self,
        source: &Path,
        plane: Plane,
    ) -> Result<PlaneBlob, ProjectError> {
        blob::put_plane(self.writer()?, source, plane)
    }

    /// Adds `checkpoint` to the pending save and to the history reads see.
    pub(super) fn put_checkpoint(&mut self, checkpoint: &Checkpoint) -> Result<(), ProjectError> {
        let bytes = serde_json::to_vec(checkpoint)
            .map_err(|err| ProjectError::container(&self.path, err))?;
        self.writer()?
            .put_bytes(&checkpoint_entry(&checkpoint.id), &bytes)?;
        Arc::make_mut(&mut self.history).insert(checkpoint.clone())
    }

    /// Makes `manifest` the project's manifest and its checkpoint the head;
    /// the record is written once, by [`Self::commit`]. The head's
    /// checkpoint must be in the history already.
    pub(super) fn set_manifest(&mut self, manifest: Manifest) -> Result<(), ProjectError> {
        self.checkpoint = self.history.get(&manifest.checkpoint)?.clone();
        self.manifest = Arc::new(manifest);
        self.manifest_changed = true;
        Ok(())
    }

    /// Stops listing the checkpoints `ids` in the pending save and in the
    /// history. A checkpoint is dropped with every one built on it.
    pub(super) fn drop_checkpoints(&mut self, ids: &[String]) -> Result<(), ProjectError> {
        for id in ids {
            self.writer()?.drop_entry(&checkpoint_entry(id));
        }
        let rest: Vec<Checkpoint> = self
            .history
            .all()
            .into_iter()
            .filter(|c| !ids.contains(&c.id))
            .cloned()
            .collect();
        self.history = Arc::new(History::build(rest, &self.path)?);
        Ok(())
    }

    /// Stops listing the blob `hash` in the pending save.
    pub(super) fn drop_blob(&mut self, hash: &str) -> Result<(), ProjectError> {
        self.writer()?.drop_entry(&blob_entry(hash));
        Ok(())
    }

    /// Writes the manifest if it changed, then the footer: every record put
    /// since the project was opened becomes the committed state at once. The
    /// manifest's `format_version` is raised to what the history needs and
    /// never lowered. After an error the project is stale; reopen it.
    pub(super) fn commit(&mut self) -> Result<(), ProjectError> {
        let required = required_format_version(&self.history);
        if required > self.manifest.format_version.unwrap_or(1).max(1) {
            Arc::make_mut(&mut self.manifest).format_version = Some(required);
            self.manifest_changed = true;
        }
        if self.manifest_changed {
            let bytes = serde_json::to_vec(&*self.manifest)
                .map_err(|err| ProjectError::container(&self.path, err))?;
            self.writer()?.put_bytes("manifest.json", &bytes)?;
            self.manifest_changed = false;
        }
        if let Some(writer) = self.pending.take() {
            self.index = Arc::new(writer.finish()?);
        }
        Ok(())
    }

    /// Every source with no file at the path it resolves to: the located
    /// folder, the project's directory, or the absolute path as given. A
    /// source recorded [`SourceResolution::AsGiven`] is listed only when that
    /// path is absent, like a relative one -- what a user hits first on
    /// copying a project to another disk without its frames.
    ///
    /// Returned as data, never printed: `core` neither prints nor links the
    /// GUI. The CLI is what names them on stderr, as a **warning**: a
    /// project with unresolvable sources says so on open, rather than
    /// refusing to open.
    pub fn unresolved_sources(&self) -> impl Iterator<Item = &SourceRef> {
        self.manifest
            .sources
            .iter()
            .filter(|s| !self.source_path(s).is_file())
    }

    /// The [`PlaneRef`] of one payload plane.
    pub fn plane(&self, which: Plane) -> &PlaneRef {
        match which {
            Plane::Composite => &self.manifest.composite,
            Plane::ZMap => &self.manifest.zmap,
        }
    }

    /// Streams one payload plane out of the container, band by band, in
    /// top-to-bottom order.
    ///
    /// `sink` is handed a `&[u16]` of `rect.width * rect.height *
    /// samples_per_pixel` samples and the rect those samples cover, in
    /// plane coordinates. Never a whole-plane buffer: a band-sized reusable
    /// one, the same discipline the writer used.
    ///
    /// The blake3 hash of the decompressed bytes is verified **as they
    /// pass**, and a mismatch is a [`ProjectError::HashMismatch`] at the end
    /// of the stream rather than a corrupt image. A caller that writes what
    /// the sink hands it must therefore write to a `.partial` and rename
    /// only once this call returns `Ok` -- which is exactly what `export`
    /// does.
    ///
    /// A composite of `f32` samples narrows to 16 bits as an export of the
    /// checkpoint does: a RAW document's highlights clip in camera space.
    pub fn read_plane_into(
        &mut self,
        which: Plane,
        sink: &mut impl FnMut(&[u16], Rect),
    ) -> Result<(), ProjectError> {
        let plane = self.plane(which).clone();
        let clip = match which {
            Plane::Composite => {
                let record = self.fuse_state(&self.checkpoint.id)?;
                let first_source = record.sources.first().map(|s| self.source_path(s));
                document_clip(
                    first_source.as_deref(),
                    record.registration.gains(),
                    self.plane_format(&plane)?,
                    plane.samples_per_pixel,
                )
            }
            Plane::ZMap => None,
        };
        self.read_plane_ref_into(&plane, clip.as_ref(), sink)
    }

    /// [`Self::read_plane_into`]'s body, over an arbitrary [`PlaneRef`]
    /// rather than one of `self.manifest`'s own two -- what
    /// [`materialize_zmap`] uses to read a non-head checkpoint's own Z-Map
    /// blob under the manifest's declared shape. A blob of `f32` samples is
    /// narrowed with `clip`, clamped per sample without one.
    fn read_plane_ref_into(
        &mut self,
        plane: &PlaneRef,
        clip: Option<&HighlightClip>,
        sink: &mut impl FnMut(&[u16], Rect),
    ) -> Result<(), ProjectError> {
        match self.plane_format(plane)? {
            SampleFormat::U16 => self.read_plane_ref_as::<u16>(plane, plane.height, sink),
            SampleFormat::F32 => {
                let mut narrowed: Vec<u16> = Vec::new();
                self.read_plane_ref_as::<f32>(plane, plane.height, &mut |band, rect| {
                    narrow_document_band(clip, band, &mut narrowed);
                    sink(&narrowed, rect);
                })
            }
        }
    }

    /// The sample type of the blob `plane` names, from its manifest record.
    pub(super) fn plane_format(&self, plane: &PlaneRef) -> Result<SampleFormat, ProjectError> {
        self.manifest
            .blobs
            .iter()
            .find(|b| b.hash == plane.blob)
            .map(|b| b.kind.sample_format())
            .ok_or_else(|| ProjectError::MissingEntry {
                path: self.path.clone(),
                entry: blob_entry(&plane.blob),
            })
    }

    /// [`Self::read_plane_ref_into`] in the blob's own sample type `S`;
    /// a blob that holds the other type is refused. The first read of a blob
    /// in this project hashes every byte and checks its length and hash after
    /// the last band, whatever `rows` is. A blob already on
    /// `Self::verified_blobs` is not hashed again, and the read stops after
    /// the band that reaches row `rows` (exclusive; `plane.height` for all).
    pub(super) fn read_plane_ref_as<S: Sample>(
        &mut self,
        plane: &PlaneRef,
        rows: u32,
        sink: &mut impl FnMut(&[S], Rect),
    ) -> Result<(), ProjectError> {
        let held = self.plane_format(plane)?;
        if held != S::FORMAT {
            return Err(ProjectError::container(
                &self.path,
                format!(
                    "blob {} holds {held:?} samples, not the {:?} asked for",
                    plane.blob,
                    S::FORMAT
                ),
            ));
        }
        #[cfg(feature = "test-algorithms")]
        {
            *self.plane_reads.entry(plane.blob.clone()).or_default() += 1;
        }
        let width = S::FORMAT.bytes() as usize;
        let expected_len = plane.width as u64
            * plane.height as u64
            * plane.samples_per_pixel as u64
            * width as u64;

        let file = container::record_reader(
            &self.file,
            self.index(),
            &self.path,
            &blob_entry(&plane.blob),
        )?;
        let mut decoder = zstd::stream::read::Decoder::new(file)
            .map_err(|source| ProjectError::io(&self.path, source))?;
        let known = self.verified.iter().any(|(blob, _)| *blob == plane.blob);
        let stop = if known {
            rows.min(plane.height)
        } else {
            plane.height
        };

        let row_samples = plane.width as usize * plane.samples_per_pixel as usize;
        let band = (READ_BAND_BYTES / (row_samples * width)).clamp(1, plane.height as usize) as u32;

        let mut hasher = blake3::Hasher::new();
        let mut bytes = vec![0u8; row_samples * band as usize * width];
        let mut samples = vec![S::default(); row_samples * band as usize];
        let mut total = 0u64;

        let mut y = 0;
        while y < stop {
            let band_rows = band.min(plane.height - y);
            let len = row_samples * band_rows as usize;
            decoder
                .read_exact(&mut bytes[..len * width])
                .map_err(|source| ProjectError::io(&self.path, source))?;
            if !known {
                hasher.update(&bytes[..len * width]);
                total += (len * width) as u64;
            }
            for (sample, chunk) in samples[..len]
                .iter_mut()
                .zip(bytes[..len * width].chunks_exact(width))
            {
                *sample = S::from_le(chunk);
            }
            sink(&samples[..len], Rect::new(0, y, plane.width, band_rows));
            y += band_rows;
        }

        if known {
            return Ok(());
        }
        if total != expected_len {
            return Err(ProjectError::container(
                &self.path,
                format!(
                    "blob {} holds {total} bytes, not the {expected_len} its plane declares",
                    plane.blob
                ),
            ));
        }
        let actual = hasher.finalize().to_hex().to_string();
        if actual != plane.blob {
            return Err(ProjectError::HashMismatch {
                path: self.path.clone(),
                blob: plane.blob.clone(),
                actual,
            });
        }
        self.verified.push((plane.blob.clone(), total));
        Ok(())
    }
}

/// The record name of the blob with content hash `hash`.
pub(super) fn blob_entry(hash: &str) -> String {
    format!("blobs/{hash}.zst")
}

pub(super) fn checkpoint_entry(id: &str) -> String {
    format!("checkpoints/{id}.json")
}

fn read_entry_bytes(
    file: &File,
    index: &Index,
    path: &Path,
    entry: &str,
) -> Result<Vec<u8>, ProjectError> {
    let mut bytes = Vec::new();
    container::record_reader(file, index, path, entry)?
        .read_to_end(&mut bytes)
        .map_err(|source| ProjectError::io(path, source))?;
    Ok(bytes)
}

fn read_json<T: serde::de::DeserializeOwned>(
    file: &File,
    index: &Index,
    path: &Path,
    entry: &str,
) -> Result<T, ProjectError> {
    let bytes = read_entry_bytes(file, index, path, entry)?;
    serde_json::from_slice(&bytes)
        .map_err(|err| ProjectError::container(path, format!("{entry}: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(id: &str) -> &'static ParamDesc {
        PROJECT_PARAMS
            .iter()
            .find(|d| d.id == id)
            .unwrap_or_else(|| panic!("no project parameter {id}"))
    }

    #[test]
    fn project_params_hold_align_auto_crop_and_the_equalization_descriptors() {
        let ids: Vec<&str> = PROJECT_PARAMS.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "align",
                "auto-crop",
                "equalize",
                "equalize-max-gain",
                "equalize-target",
                "defect-removal",
                "hot-pixels",
                "hot-pixel-threshold",
                "defect-grow-radius"
            ]
        );

        let align = desc("align");
        assert_eq!(align.label, "Enabled");
        assert_eq!(align.kind, ParamKind::Bool);
        assert_eq!(align.default, ParamValue::Bool(true));
        assert!(!align.advanced);

        let crop = desc("auto-crop");
        assert_eq!(crop.label, "Auto-crop");
        assert_eq!(crop.kind, ParamKind::Bool);
        assert_eq!(crop.default, ParamValue::Bool(true));
        assert!(!crop.advanced);

        let on = desc("equalize");
        assert_eq!(on.label, "Equalize brightness");
        assert_eq!(on.kind, ParamKind::Bool);
        assert_eq!(on.default, ParamValue::Bool(false));

        let bound = desc("equalize-max-gain");
        assert_eq!(bound.label, "Max brightness boost (\u{00D7})");
        assert_eq!(
            bound.kind,
            ParamKind::Float {
                min: 1.01,
                max: 2.0,
                step: 0.01,
                logarithmic: false
            }
        );
        assert_eq!(bound.default, ParamValue::Float(1.25));

        let target = desc("equalize-target");
        assert_eq!(target.label, "Target brightness (stops)");
        assert_eq!(
            target.kind,
            ParamKind::Float {
                min: -0.5,
                max: 0.5,
                step: 0.1,
                logarithmic: false
            }
        );
        assert_eq!(target.default, ParamValue::Float(0.0));

        for d in PROJECT_PARAMS.iter() {
            assert!(d.auto.is_none() && d.host_default.is_none(), "{}", d.id);
        }
    }

    #[test]
    fn the_equalization_descriptors_are_advanced_and_no_registered_id_collides() {
        for id in ["equalize", "equalize-max-gain", "equalize-target"] {
            assert!(desc(id).advanced, "{id}");
        }
        for algorithm in crate::registry::stack_algorithms() {
            for p in algorithm.params() {
                assert!(
                    PROJECT_PARAMS.iter().all(|d| d.id != p.id),
                    "{} declares the project parameter id {}",
                    algorithm.id(),
                    p.id
                );
            }
        }
    }

    #[test]
    fn the_equalization_help_states_what_it_is_and_is_not() {
        for id in ["equalize", "equalize-max-gain", "equalize-target"] {
            let help = desc(id).help.to_lowercase();
            assert!(!help.contains("linear-light"), "{id}: {help}");
            assert!(!help.contains("code values"), "{id}: {help}");
        }
        let switch = desc("equalize").help.to_lowercase();
        assert!(
            switch.contains("one gain")
                && switch.contains("same on every channel")
                && switch.contains("shared by all frames")
                && switch.contains("before they are aligned")
                && switch.contains("source files unchanged"),
            "{switch}"
        );
        assert!(!switch.contains("depends on the fusion method"), "{switch}");
        assert!(
            !switch.contains("reference") && !switch.contains("mid-tone"),
            "{switch}"
        );
        let bound = &desc("equalize-max-gain").help;
        assert!(bound.contains("0.8") && bound.contains("1.25"), "{bound}");
        let target = &desc("equalize-target").help;
        assert!(
            target.contains("0.0 keeps the average brightness of the stacked sources")
                && target.contains("stop")
                && target.contains("source files unchanged"),
            "{target}"
        );
    }

    fn schema_for(id: &str) -> Vec<ParamDesc> {
        params_for(crate::registry::find_stack(id).expect("a registered fusion method"))
    }

    fn default_of(schema: &[ParamDesc], id: &str) -> ParamValue {
        schema
            .iter()
            .find(|d| d.id == id)
            .unwrap_or_else(|| panic!("no project parameter {id}"))
            .default
            .clone()
    }

    #[test]
    fn equalize_defaults_off_for_every_method() {
        for algorithm in crate::registry::stack_algorithms() {
            assert_eq!(
                default_of(&params_for(algorithm), "equalize"),
                ParamValue::Bool(false),
                "{}",
                algorithm.id()
            );
        }
    }

    fn ids(group: &[ParamDesc]) -> Vec<&str> {
        group.iter().map(|d| d.id.as_str()).collect()
    }

    #[test]
    fn align_prepare_and_finish_partition_the_project_params() {
        assert_eq!(ids(&ALIGN_PARAMS), ["align"]);
        assert_eq!(
            ids(&PREPARE_PARAMS),
            [
                "equalize",
                "equalize-max-gain",
                "equalize-target",
                "defect-removal",
                "hot-pixels",
                "hot-pixel-threshold",
                "defect-grow-radius"
            ]
        );
        assert_eq!(ids(&FINISH_PARAMS), ["auto-crop"]);
        assert_eq!(
            ids(&PROJECT_PARAMS),
            [
                "align",
                "auto-crop",
                "equalize",
                "equalize-max-gain",
                "equalize-target",
                "defect-removal",
                "hot-pixels",
                "hot-pixel-threshold",
                "defect-grow-radius"
            ]
        );
        for d in PROJECT_PARAMS.iter() {
            let groups = [&*ALIGN_PARAMS, &*PREPARE_PARAMS, &*FINISH_PARAMS]
                .into_iter()
                .filter(|group| group.iter().any(|g| g.id == d.id))
                .count();
            assert_eq!(groups, 1, "{} sits in exactly one group", d.id);
        }
        assert_eq!(
            ALIGN_PARAMS.len() + PREPARE_PARAMS.len() + FINISH_PARAMS.len(),
            PROJECT_PARAMS.len()
        );

        let focus_map = crate::registry::find_stack("depth-map").expect("a registered method");
        let prepare = params_for_group(&PREPARE_PARAMS, focus_map);
        let finish = params_for_group(&FINISH_PARAMS, focus_map);
        assert_eq!(
            ids(&prepare),
            [
                "equalize",
                "equalize-max-gain",
                "equalize-target",
                "defect-removal",
                "hot-pixels",
                "hot-pixel-threshold",
                "defect-grow-radius"
            ]
        );
        assert_eq!(ids(&finish), ["auto-crop"]);
        assert_eq!(default_of(&prepare, "equalize"), ParamValue::Bool(false));
        assert_eq!(default_of(&finish, "auto-crop"), ParamValue::Bool(true));
        assert_eq!(
            default_of(&prepare, "equalize-max-gain"),
            ParamValue::Float(1.25)
        );
        assert_eq!(
            default_of(&prepare, "equalize-target"),
            ParamValue::Float(0.0)
        );
        assert_eq!(
            default_of(&prepare, "defect-removal"),
            ParamValue::Bool(false)
        );
        assert_eq!(default_of(&prepare, "hot-pixels"), ParamValue::Bool(true));
        assert_eq!(
            default_of(&prepare, "hot-pixel-threshold"),
            ParamValue::Float(HOT_PIXEL_THRESHOLD_DEFAULT)
        );
        assert_eq!(
            default_of(&prepare, "defect-grow-radius"),
            ParamValue::Int(0)
        );
    }

    #[test]
    fn defect_grow_radius_is_an_int_from_0_to_16_after_the_hot_pixel_threshold() {
        let at = PREPARE_PARAMS
            .iter()
            .position(|d| d.id == "defect-grow-radius")
            .expect("the radius is a PREPARE parameter");
        assert_eq!(PREPARE_PARAMS[at - 1].id, "hot-pixel-threshold");
        assert_eq!(at, PREPARE_PARAMS.len() - 1);
        let radius = &PREPARE_PARAMS[at];
        assert_eq!(radius.kind, ParamKind::Int { min: 0, max: 16 });
        assert_eq!(radius.default, ParamValue::Int(0));
        assert!(radius.advanced);
        let check = |value| {
            let values = ParamValues::from([("defect-grow-radius".to_string(), value)]);
            crate::params::validate(&PREPARE_PARAMS, &values)
        };
        assert!(check(ParamValue::Int(0)).is_ok());
        assert!(check(ParamValue::Int(16)).is_ok());
        let refused = check(ParamValue::Int(17)).expect_err("17 is out of range");
        assert!(
            refused
                .to_string()
                .contains("outside the allowed range [0, 16]"),
            "{refused}"
        );
    }

    #[test]
    fn a_method_changes_only_the_defaults_it_declares() {
        for algorithm in crate::registry::stack_algorithms() {
            let schema = params_for(algorithm);
            assert_eq!(schema.len(), PROJECT_PARAMS.len(), "{}", algorithm.id());
            let declared = algorithm.project_defaults();
            for (own, base) in schema.iter().zip(PROJECT_PARAMS.iter()) {
                let expected = declared
                    .iter()
                    .find(|(id, _)| *id == base.id)
                    .map_or(&base.default, |(_, value)| value);
                assert_eq!(&own.default, expected, "{}/{}", algorithm.id(), base.id);
                assert_eq!(own.kind, base.kind, "{}/{}", algorithm.id(), base.id);
            }
        }
    }

    #[test]
    fn equalization_settings_follow_the_defaults_and_explicit_values_win() {
        let focus_map = schema_for("depth-map");
        let details = schema_for("laplacian");
        let default = EqualizeSettings {
            max_gain: 1.25,
            target_stops: 0.0,
        };
        let mut values = ParamValues::new();
        assert_eq!(equalization_settings(&focus_map, &values), None);
        assert_eq!(equalization_settings(&details, &values), None);

        values.insert("equalize".into(), ParamValue::Bool(true));
        assert_eq!(equalization_settings(&focus_map, &values), Some(default));
        assert_eq!(equalization_settings(&details, &values), Some(default));
        values.insert("equalize".into(), ParamValue::Bool(false));
        assert_eq!(equalization_settings(&focus_map, &values), None);
        assert_eq!(equalization_settings(&details, &values), None);
        values.insert("equalize".into(), ParamValue::Bool(true));
        values.insert("equalize-max-gain".into(), ParamValue::Float(1.4));
        values.insert("equalize-target".into(), ParamValue::Float(-0.3));
        assert_eq!(
            equalization_settings(&details, &values),
            Some(EqualizeSettings {
                max_gain: 1.4,
                target_stops: -0.3
            })
        );
    }

    #[test]
    fn defect_settings_need_the_switch_and_a_source() {
        use crate::defect_repair::DefectSettings;
        let schema = schema_for("laplacian");
        let mask = Path::new("spots.tif");
        let mut values = ParamValues::new();
        assert_eq!(defect_settings(&schema, &values, Some(mask)), None);

        values.insert("defect-removal".into(), ParamValue::Bool(true));
        assert_eq!(
            defect_settings(&schema, &values, None),
            Some(DefectSettings {
                hot_pixel_threshold: Some(HOT_PIXEL_THRESHOLD_DEFAULT),
                mask: None,
                grow_radius: 0,
            })
        );
        values.insert("hot-pixel-threshold".into(), ParamValue::Float(9.5));
        values.insert("defect-grow-radius".into(), ParamValue::Int(3));
        assert_eq!(
            defect_settings(&schema, &values, Some(mask)),
            Some(DefectSettings {
                hot_pixel_threshold: Some(9.5),
                mask: Some(mask.to_path_buf()),
                grow_radius: 3,
            })
        );
        values.insert("hot-pixels".into(), ParamValue::Bool(false));
        assert_eq!(
            defect_settings(&schema, &values, Some(mask)),
            Some(DefectSettings {
                hot_pixel_threshold: None,
                mask: Some(mask.to_path_buf()),
                grow_radius: 3,
            })
        );
        assert_eq!(defect_settings(&schema, &values, None), None);
    }
}
