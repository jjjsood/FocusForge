// SPDX-License-Identifier: GPL-3.0-or-later

//! Plain-Rust shell state and the callback-forwarding seam. No `use slint::`
//! anywhere in this file: every Slint callback in the crate forwards into
//! `AppController`, whose method signatures name no Slint type, so the
//! window's behaviour is reachable from `cargo test` without a window.
//!
//! The canvas methods below (`undock_enabled`, `frame_count`,
//! `frame_draw`, `plane_draw`, ...) live here rather than in `crate::canvas`
//! so they can reach `ShellState`'s private fields; `crate::canvas` owns
//! only the plain types and pure functions. The entry path's own state
//! (`GuiProject`, `ProjectTab`, `pending`) is per-project.
//!
//! The input dispatch methods below (`wheel`, `pointer`, `pointer_moved`,
//! `key`, ...) are the **one** point in the crate that maps a gesture to an
//! `Action`. They read `crate::input_map`'s types only -- no `use slint::`
//! here either.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::analytics::{self, AnalyticsView, CountError, CountPriority, RowValue, SharpAreas};
use crate::appearance_settings::{self, AppearanceSettings, SourcePresentation};
use crate::brush;
use crate::calculator::{Calculator, CalculatorView, trimmed};
use crate::canvas::{
    FrameView, LandedStroke, OpsKey, OverlayDraw, PaneSource, SharedCheckpointSources, SharedOrigin,
};
use crate::checkpoints;
use crate::diagnostics::{
    DiagnosticsEntryView, DiagnosticsScan, DiagnosticsScanEntry, DiagnosticsStatus,
    DiagnosticsView, EditSpanFields, clamp_manifest_scroll, manifest_content_height,
    measurement_scope, measurement_scope_with_edit, measurement_scope_with_fields, size_text,
    timing_enabled,
};
use crate::editor_settings::{self, EditorSettings};
use crate::entry;
use crate::export_settings::{self, ExportChoice, ExportView};
use crate::function_bar::{self, ChipModel, FlyoutModel, SearchGroup, SearchRow};
use crate::function_bar_settings;
use crate::function_registry::{Availability, FunctionId};
use crate::images;
use crate::input_map::{
    Action, ActionEvent, Button, InputGroupView, InputTable, Modifiers, PointerKind, Trigger,
};
use crate::job::{self, ExportFormat, ExportOptions, ProjectSnapshot, params_for};
use crate::live_stack::{
    self, AxisState, CaptureView, FrameList, GapMarks, JogBarView, JogMotion, LivePlanes,
    LivePreview, LiveSettingsView, LiveStack, RangeField, RunCard, SearchField,
};
use crate::notifications::{Banner, CrashEvidence, Kind, Notification, Notifications, Source};
use crate::overlay::{self, CardView, FailureCard, FailureKind};
use crate::performance_settings::{self, CapNotes, CapUnit, DeviceState, PerformanceSettings};
use crate::recent;
use crate::rig::{
    CaptureRequest, CaptureState, Column, DeviceLister, RigSession, RigStatus, SweepState,
};
use crate::settings_panel::{
    self, PanelModel, ParamValue, ParamValues, ParamViolation, StackContext, slider_value,
};
use crate::source_previews::{
    HeldSnapshot, MAX_CACHE_BYTES, PlaneCache, PreviewError, PreviewPixels, PreviewProject,
    PreviewRequest, PreviewSource, PreviewWorker,
};
use crate::update_settings::{self, PreviewRelease, UpdateSettings};
use crate::viewport::{ImageSize, PaneDraw, PaneRect, Viewport};
use focusforge_capture::run_folder::{RUN_PREFIX, UnfinishedRun, ZonedDateTime, free_run_dir};
use focusforge_capture::sequencer::Start;
use focusforge_gpu::blend::Blender;

pub use crate::entry::{
    EntryError, GroupingQuestion, GuiProject, ImportRefused, LocateTarget, OpenAs, OpenOutcome,
    Opened, PendingOpen, Proposal,
};

/// The stacking/editor mode switch's two positions. Editor is reachable only
/// on a tab whose planes are fused and whose frame list still matches them --
/// `AppController::set_mode` and `editor_enabled` enforce that, not the
/// Slint side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShellMode {
    #[default]
    Stacking,
    Editor,
}

/// The dock's tab row (Images / Settings).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DockTab {
    #[default]
    Images,
    Settings,
}

/// The settings modal's sections, top to bottom in the nav rail. [`ALL`]
/// is the one list of them; each section has one slug, used by the rail's
/// selection callback and by `--settings-section`.
///
/// [`ALL`]: SettingsSection::ALL
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsSection {
    #[default]
    Performance,
    Appearance,
    Storage,
    InputMap,
    Diagnostics,
    About,
}

impl SettingsSection {
    /// Every section, in nav-rail order.
    pub const ALL: [SettingsSection; 6] = [
        SettingsSection::Performance,
        SettingsSection::Appearance,
        SettingsSection::Storage,
        SettingsSection::InputMap,
        SettingsSection::Diagnostics,
        SettingsSection::About,
    ];

    /// The section's slug: lowercase, hyphen-separated.
    pub fn slug(self) -> &'static str {
        match self {
            SettingsSection::Performance => "performance",
            SettingsSection::Appearance => "appearance",
            SettingsSection::Storage => "storage",
            SettingsSection::InputMap => "input-map",
            SettingsSection::Diagnostics => "diagnostics",
            SettingsSection::About => "about",
        }
    }

    /// The section whose [`slug`](Self::slug) is exactly `slug`.
    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|section| section.slug() == slug)
    }
}

/// One location the Storage tab lists.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StoragePath {
    /// The path as shown, the home directory written `~`; empty when the
    /// location did not resolve.
    pub path: String,
    /// The folder its button opens does not exist yet: for the settings
    /// file, the folder that holds it.
    pub missing: bool,
    /// Whether the location resolved at all.
    pub available: bool,
}

/// How a Storage tab status line is coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageTone {
    None,
    Success,
    Warning,
    Failure,
}

impl StorageTone {
    /// The tone name `FFStatusText` takes.
    pub fn as_str(self) -> &'static str {
        match self {
            StorageTone::None => "none",
            StorageTone::Success => "success",
            StorageTone::Warning => "warning",
            StorageTone::Failure => "failure",
        }
    }
}

/// Everything the Storage tab shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageView {
    pub settings_file: StoragePath,
    pub logs: StoragePath,
    pub crashes: StoragePath,
    pub scratch: StoragePath,
    /// Whether the clear button can be pressed.
    pub clear_enabled: bool,
    pub status: String,
    pub status_tone: StorageTone,
}

/// Everything the About tab's update controls show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateControlsView {
    pub check_on_start: bool,
    /// Whether Check now can be pressed: false while a check runs.
    pub check_enabled: bool,
    /// True only while a Check now request is in flight.
    pub checking: bool,
    pub status: String,
    pub status_tone: StorageTone,
    /// A newer version or a failure is shown below the Check now row.
    pub result_visible: bool,
    /// `FocusForge {version} is available.` with a newer version, else empty.
    pub result_text: String,
    /// The newer version is the one the user skipped.
    pub skipped: bool,
    pub skip_enabled: bool,
    /// `Couldn't check for updates: {reason}` after a failed check, else
    /// empty.
    pub failure: String,
    /// The write error of the last settings save, empty without one.
    pub save_error: String,
}

/// The calculator field slot Wait before shot takes on the Live stack tab, after
/// the calculator's own five.
const SETTLE_SLOT: usize = 5;

/// The sequencer parameter the calculator's Wait before shot edits.
const SETTLE_ID: &str = "settle_s";

/// Rows past the visible window whose previews are requested, on each side.
const PREFETCH_ROWS: usize = 2;
/// Rows past the visible window the list instantiates, on each side.
const LIST_ROW_MARGIN: usize = 1;
/// Shown while a run is live and the clear is refused.
const STORAGE_REFUSAL: &str = "Not while fusing.";
const BUILT_IN_BINDINGS_LINE: &str = "Default shortcuts.";

/// The notice a run's refused drop-folder files share: its record once raised,
/// the first refused file's words, how many files the run refused and the
/// sentence counting the files that were in the folder before it.
#[derive(Default)]
struct RejectionNotice {
    id: Option<u64>,
    first: String,
    files: usize,
    existing: Option<String>,
}

fn rejection_message(notice: &RejectionNotice) -> String {
    let mut message = format!("{}.", notice.first);
    if let Some(existing) = &notice.existing {
        message.push_str(&format!(" {existing}."));
    }
    if notice.files > 1 {
        message.push_str(&format!(" {} files so far.", notice.files));
    }
    message
}

/// An error's text without a trailing ` (os error N)` and a closing period,
/// so a line built from it ends in exactly one period.
fn plain_cause(text: &str) -> &str {
    text.strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" (os error "))
        .filter(|(_, code)| !code.is_empty() && code.bytes().all(|b| b.is_ascii_digit()))
        .map_or(text, |(head, _)| head)
        .trim_end_matches('.')
}

/// `path` with a leading `home` written as `~`.
fn home_relative(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => Path::new("~").join(rest).display().to_string(),
        None => path.display().to_string(),
    }
}

/// The four locations a window session uses, from the directories it
/// resolved. `home` only changes how a path is written, never which one.
pub fn storage_view(
    config_dir: Option<&Path>,
    data_dir: Option<&Path>,
    scratch_root: &Path,
    home: Option<&Path>,
) -> StorageView {
    let row = |path: Option<PathBuf>| {
        path.map_or_else(StoragePath::default, |path| StoragePath {
            missing: !path.is_dir(),
            available: true,
            path: home_relative(&path, home),
        })
    };
    let mut settings_file = row(config_dir.map(|dir| dir.join(crate::settings::FILE_NAME)));
    settings_file.missing = config_dir.is_some_and(|dir| !dir.is_dir());
    StorageView {
        settings_file,
        logs: row(data_dir.map(focusforge_diagnostics::log_dir)),
        crashes: row(data_dir.map(focusforge_diagnostics::crash_dir)),
        scratch: row(Some(scratch_root.to_path_buf())),
        clear_enabled: true,
        status: String::new(),
        status_tone: StorageTone::None,
    }
}

/// Every event the shell can raise, reaching an installed sink through
/// [`AppController::set_sink`].
/// `PartialEq` only, not `Eq`, since one variant carries `f32`.
#[derive(Debug, Clone, PartialEq)]
pub enum ShellEvent {
    ModeChanged(ShellMode),
    DockTabSelected(DockTab),
    WindowMinimizeRequested,
    /// Carries the new maximized state, so the bridge can push it straight
    /// into `AppWindow`'s `window-maximized` property (the glyph binding)
    /// without a second lock on the controller.
    WindowMaximizeToggled(bool),
    WindowCloseRequested,
    /// A native chrome operation directed at exactly one window.
    WindowChrome {
        target: WindowTarget,
        intent: WindowChromeIntent,
    },
    CheckpointExportRequested,
    /// A pane left the main window.
    PaneUndockRequested(PaneSource),
    /// A detached pane returned to the main window.
    PaneDocked(PaneSource),
    /// The main window is closing and its detached pane must close first.
    DetachedWindowCloseRequested,
    /// Raised by the one input dispatch point (`wheel`, `pointer`,
    /// `pointer_moved`, `key`) every time a trigger resolves to an
    /// `Action`.
    Input(ActionEvent),
    /// Raised by [`AppController::start_bundle_write`]'s background thread
    /// once the write attempt has settled, carrying its outcome.
    DiagnosticsWriteFinished(DiagnosticsStatus),
    /// Raised by [`AppController::start_manifest_scan`]'s background thread
    /// once a scan has settled, carrying the generation it started from and
    /// the scan itself.
    DiagnosticsScanFinished {
        generation: u64,
        scan: DiagnosticsScan,
    },
    /// Raised by the thread [`AppController::set_destination`] starts once it
    /// knows whether the destination exists, carrying the destination
    /// generation it checked.
    DiagnosticsDestinationChecked {
        generation: u64,
        exists: bool,
    },
    /// Raised by [`AppController::start_update_check`]'s background thread
    /// once the check has settled.
    UpdateChecked(job::UpdateCheck),
    /// Raised by [`AppController::check_for_updates_now`]'s background thread
    /// once the check has settled.
    UpdateCheckedNow(job::UpdateCheck),
    /// The open project set changed: a tab opened, closed or was selected.
    ProjectsChanged,
    /// Only the tab strip's scroll state moved -- its offset, overflow
    /// layout or arrow flags: an arrow click or a tabs-region resize.
    TabScrollChanged,
    /// A folder read as more than one stack -- the one grouping question,
    /// asked once.
    QuestionRaised(GroupingQuestion),
    /// A saved project's source content no longer matches the fingerprint
    /// it was recorded with -- the mismatch dialog, raised once.
    MismatchRaised,
    /// The settings panel's own state moved: a value, an algorithm choice,
    /// a reset or an open menu -- never a tab switch, which
    /// `ProjectsChanged` already rebuilds the panel for.
    SettingsChanged,
    /// Only the settings panel's scroll offset or viewport height moved; no
    /// row changed.
    SettingsScrolled,
    /// An open attempt was refused. Carries its already-rendered message:
    /// `perform` (`crate::bridge`) must not format user-facing text.
    EntryRefused(String),
    /// A fuse run's state or progress moved -- started, paused, resumed,
    /// cancelled, failed or completed.
    JobChanged,
    /// The `Images` panel's own state moved: a row's exclusion, the frame
    /// order, the sort selection, or a frame-set-change warning opened or
    /// closed -- never a tab switch, which `ProjectsChanged` already
    /// rebuilds the panel for.
    ImagesChanged,
    /// Only the `Images` list's scroll offset moved; no row changed.
    ImagesScrolled,
    /// The `Checkpoints` panel's own state moved: a row selected or the
    /// scroll offset -- never a tab switch, which `ProjectsChanged` already
    /// rebuilds the panel for.
    CheckpointsChanged,
    /// The editor toolbar's own state moved: the brush size, its softness,
    /// the pipette's armed state, or undo/redo availability.
    EditorChanged,
    /// The projects overlay's own state moved: opened, closed, its gallery
    /// scrolled, or its failure cards changed.
    OverlayChanged,
    /// The step calculator opened, closed or took an entry.
    CalculatorChanged,
    /// The Live stack tab's settings took an entry.
    LiveStackChanged,
    /// The Analytics overlay opened, closed, started counting or took a result.
    AnalyticsChanged,
    /// The Analytics count finished on its worker; [`AppController::settle_analytics`] applies it.
    AnalyticsReady,
    /// Only the gallery's scroll offset or viewport height moved; no card
    /// changed.
    GalleryScrolled,
    /// A background load ([`AppController::open_paths`]) started.
    LoadStarted,
    /// A background load ticked: how many frames its worker has read of how
    /// many it found. The first tick a load raises carries the frame total;
    /// before it, the total is unknown.
    LoadProgress {
        frames_read: u32,
        frame_total: u32,
    },
    /// A background load's result is ready to settle
    /// ([`AppController::settle_open`]).
    LoadReady,
    /// An import scan ([`AppController::add_frames`]) is ready to settle
    /// ([`AppController::settle_import`]).
    ImportReady,
    /// A `Find frames…` verification ([`AppController::locate_frames`]) is
    /// ready to settle ([`AppController::settle_locate`]).
    LocateReady,
    /// A save's worker has parked its outcome
    /// ([`AppController::settle_save`]).
    SaveReady,
    /// A region-render worker has parked its rendered regions
    /// ([`AppController::settle_region_renders`]).
    RegionRenderReady,
    /// An edit-session open, a checkpoint-source render or a frame-set
    /// re-open has parked its result ([`AppController::settle_edit_session`]).
    EditSessionReady,
    /// An origin-readers worker has parked its readers
    /// ([`AppController::settle_origin_readers`]).
    OriginReadersReady,
    /// A checkpoint render has parked its outcome
    /// ([`AppController::settle_checkpoint_render`]).
    CheckpointRenderReady,
    /// A thumbnail worker has parked its picture
    /// ([`AppController::settle_thumbnails`]).
    ThumbnailsReady,
    /// An export worker has parked its outcome
    /// ([`AppController::settle_export`]).
    ExportReady,
    /// A source-preview worker has parked outcomes
    /// ([`AppController::poll_source_previews`]).
    SourcePreviewsReady,
}

/// The native window that owns a chrome operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowTarget {
    Main,
    Comparison,
}

/// A drawn chrome control's requested native operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowChromeIntent {
    Minimize,
    ToggleMaximize,
}

/// One live drag: which action it started and the last position seen, so
/// `pointer_moved` can difference successive positions into deltas
/// (slint-ui/slint#13189 -- `PointerEvent` carries no delta of its own).
#[derive(Debug, Clone, Copy, PartialEq)]
struct DragState {
    action: Action,
    last: (f32, f32),
    pane: Option<PaneSource>,
}

/// The one dispatch point's own state: the active table, where it came
/// from, the controller-tracked `space` pseudo-modifier, any live drag,
/// every action fired so far with no implementation, and the two pieces of
/// state zoom/pan needs: the last known cursor position (`wheel` and
/// `pointer` both record it, so a drag and a wheel share one notion of
/// where the cursor is) and the wheel's own sub-detent accumulator.
#[derive(Debug, Clone, Default)]
struct InputState {
    table: InputTable,
    /// The provenance line and one line per refused `[input]` problem;
    /// `None` until a source is installed.
    source: Option<(String, Vec<String>)>,
    space_held: bool,
    /// `Alt` as the last hover move reported it -- shows the pipette cursor
    /// while held; it arms nothing.
    alt_held: bool,
    drag: Option<DragState>,
    last_pointer: (f32, f32),
    /// Set only by an independent window entry point, whose local origin can
    /// overlap the main window's origin.
    explicit_pane: Option<PaneSource>,
    /// Accumulated wheel delta not yet spent into a ladder step -- one stop
    /// per accumulated 60 px. Reset on a sign change so reversing direction
    /// never burns a leftover, and whenever the resolved action differs from
    /// `last_wheel_action`.
    wheel_accum: f32,
    /// The action the previous wheel detent spent into, so switching from
    /// one wheel-bound action to another mid-session never carries over a
    /// leftover fraction of a step.
    last_wheel_action: Option<Action>,
}

/// The brush's display state: `size` is a diameter in image px, `soft` a
/// percentage -- the controller's one conversion point to storage units is
/// [`AppController::brush_radius_softness`]. Every write clamps `size` to
/// `1..=` the active tab's ceiling, and every reader clamps it again, so a
/// tab switch to a smaller image takes effect on the next read without a
/// hook of its own.
#[derive(Debug, Clone, Copy, PartialEq)]
struct BrushState {
    size: f32,
    soft: f32,
    mode: job::BrushMode,
    /// A whole percentage, `1.0..=100.0`.
    opacity: f32,
    /// The function whose flyout is showing; at most one.
    open_flyout: Option<FunctionId>,
    picking: bool,
    /// Whether the brush circle previews the stroke's result.
    preview: bool,
}

impl Default for BrushState {
    fn default() -> Self {
        Self {
            size: 64.0,
            soft: 30.0,
            mode: job::BrushMode::Normal,
            opacity: 100.0,
            open_flyout: None,
            picking: false,
            preview: false,
        }
    }
}

/// The id `mode` has in the brush settings and in the toolbar's mode list.
pub(crate) fn brush_mode_id(mode: job::BrushMode) -> &'static str {
    match mode {
        job::BrushMode::Normal => "normal",
        job::BrushMode::Lighten => "lighten",
        job::BrushMode::Darken => "darken",
        job::BrushMode::Detail => "detail",
    }
}

pub(crate) fn brush_mode_from_id(id: &str) -> Option<job::BrushMode> {
    [
        job::BrushMode::Normal,
        job::BrushMode::Lighten,
        job::BrushMode::Darken,
        job::BrushMode::Detail,
    ]
    .into_iter()
    .find(|mode| brush_mode_id(*mode) == id)
}

/// The rainbow overlay's own state: window-wide, since the same values
/// render for whichever tab is active. Starts off, at 65 % once turned on.
#[derive(Debug, Clone, Copy, PartialEq)]
struct OverlayState {
    on: bool,
    opacity: f32,
}

impl Default for OverlayState {
    fn default() -> Self {
        Self {
            on: false,
            opacity: 0.65,
        }
    }
}

/// The preview of the one-point stroke a press at source point `point` would
/// store; `None` when that point is off the image.
fn press_preview(
    (width, height): (u32, u32),
    (sx, sy): (f64, f64),
    radius: f32,
    softness: f32,
    mode: job::BrushMode,
    opacity: f32,
) -> Option<brush::BrushPreviewSpec> {
    let on_image =
        sx >= 0.0 && sy >= 0.0 && (sx.floor() as u32) < width && (sy.floor() as u32) < height;
    on_image.then(|| brush::preview_spec((sx, sy), radius, softness, mode, opacity))
}

/// `size = ceiling^fraction` -- the logarithmic slider mapping, so the
/// track's right end is always the ceiling.
fn size_from_fraction(fraction: f32, ceiling: u32) -> f32 {
    let ceiling = (ceiling.max(1)) as f32;
    if ceiling <= 1.0 {
        1.0
    } else {
        ceiling.powf(fraction.clamp(0.0, 1.0))
    }
}

/// [`size_from_fraction`]'s inverse -- the slider's own thumb position for
/// the toolbar's current `size`.
fn fraction_from_size(size: f32, ceiling: u32) -> f32 {
    let ceiling = (ceiling.max(1)) as f32;
    if ceiling <= 1.0 {
        0.0
    } else {
        (size.max(1.0).ln() / ceiling.ln()).clamp(0.0, 1.0)
    }
}

/// The editor toolbar's brush readout -- [`AppController::brush_toolbar_view`]'s
/// return value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BrushToolbarView {
    /// A diameter in image px, already clamped to `size_ceiling`.
    pub size: f32,
    /// `min(width, height)` of the active tab's fused image.
    pub size_ceiling: u32,
    /// The logarithmic slider's own thumb position, `0.0..=1.0`.
    pub size_fraction: f32,
    /// A percentage, `0.0..=100.0`.
    pub soft: f32,
    /// The linear slider's own thumb position, `0.0..=1.0`.
    pub soft_fraction: f32,
    pub mode: job::BrushMode,
    /// A whole percentage, `1.0..=100.0`.
    pub opacity: f32,
    /// The opacity slider's thumb position, `0.01..=1.0`.
    pub opacity_fraction: f32,
    /// Whether the brush circle previews the stroke's result.
    pub preview: bool,
    pub picking: bool,
    /// Whether the active tab's edit session has an op to undo/redo.
    pub can_undo: bool,
    pub can_redo: bool,
    /// Whether the active tab's session holds ops: what `Save checkpoint` keeps.
    pub can_save_checkpoint: bool,
}

/// The bottom bar's overlay controls -- [`AppController::overlay_view`]'s
/// return value. `opacity` is `0.0..=1.0`; the bar's own percentage readout
/// is formatted by the caller.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayView {
    pub on: bool,
    pub opacity: f32,
}

/// What the left pane shows -- [`AppController::frame_pane`]'s return value.
#[derive(Debug, Clone, PartialEq)]
pub enum FramePane {
    /// The selected frame, with its view onto the newest fuse.
    Frame(PathBuf, Option<FrameView>),
    /// The scratch render of the chosen checkpoint, read as it is.
    Checkpoint(PathBuf),
    /// The chosen checkpoint is still rendering and a reduced picture of it
    /// is ready: `pixels` stand in at the result's full `extent` until the
    /// full picture opens. Display only; no sample is read from it.
    Preview {
        pixels: Arc<PreviewPixels>,
        extent: (u32, u32),
    },
    /// The chosen checkpoint is still rendering; the pane shows nothing.
    Rendering,
    /// The chosen checkpoint cannot be rendered; the pane shows these lines.
    Refused(Vec<String>),
}

/// The mark ahead of the left pane label -- [`AppController::frame_pane_label_mark`]'s
/// return value, in the colour carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelMark {
    /// The checkpoint glyph, in the checkpoint's colour.
    Icon([u8; 3]),
    /// A filled square in the selected frame's source colour.
    Swatch([u8; 3]),
}

/// The brush cursor overlay's own view -- [`AppController::brush_cursor_view`]'s
/// return value.
#[derive(Debug, Clone, PartialEq)]
pub struct BrushCursorView {
    pub extent: f32,
    pub ring_commands: String,
    pub core_commands: String,
    /// The pipette is armed or `Alt` is held.
    pub picking: bool,
    /// The colour a pick would land on right now -- the Z-Map source under
    /// the pointer while `picking`, or the current brush source otherwise --
    /// shown in the cursor's swatch.
    pub pick_color: [u8; 3],
    /// The shared source point projected into each pane's local coordinates.
    pub frame_position: (f32, f32),
    pub composite_position: (f32, f32),
    /// The active brush mode's one-letter tag, empty while `picking`.
    pub mode_tag: &'static str,
    /// The tag chip's top-left on both axes of the cursor square.
    pub tag_origin: f32,
    /// The chosen checkpoint's colour while the brush source is a checkpoint,
    /// `None` for a frame source.
    pub checkpoint_colour: Option<[u8; 3]>,
}

/// The diagnostics panel's own state: the data directory a bundle is
/// built from, the include-minidumps choice, the write destination and
/// where a write attempt stands. The message shown for each status is
/// fixed wording, not stored state -- `diagnostics_view()` derives it.
#[derive(Debug, Clone, Default)]
struct DiagnosticsState {
    data_dir: Option<PathBuf>,
    include_minidumps: bool,
    destination: PathBuf,
    status: DiagnosticsStatus,
    /// The manifest list's scroll offset and the two measurements needed to
    /// clamp and draw it: its content height (cached from the last
    /// [`AppController::diagnostics_view`] build) and its viewport height
    /// (pushed by the list's own `viewport-height-changed`).
    manifest_scroll_y: f32,
    manifest_content_height: f32,
    manifest_viewport_height: f32,
    /// The grabbed point's offset from the thumb's top edge while a
    /// scrollbar drag is live, `None` otherwise.
    manifest_scrollbar_drag: Option<f32>,
    /// The destination field's horizontal scroll offset, pushed by
    /// [`AppController::diagnostics_destination_cursor_moved`] whenever the
    /// cursor would otherwise land outside the field's visible width.
    destination_scroll_x: f32,
    /// Bumped by every destination change, so an existence check answering
    /// for an earlier destination can be told apart from the current one.
    destination_generation: u64,
    /// Bumped by every [`AppController::start_manifest_scan`] call, so a
    /// report from a superseded scan can be told apart from the current one.
    scan_generation: u64,
    /// The last manifest scan to report, tagged with the generation it came
    /// from. `None` until the first scan completes; a stored generation
    /// behind [`Self::scan_generation`] means a rescan is in flight.
    scan: Option<(u64, DiagnosticsScan)>,
}

/// One tab: its project state, its title, and the per-tab image
/// size/viewport -- each tab carries its own zoom. `image` is set once when
/// the tab is created and never changes; `viewport` starts `None` and is
/// fitted by the first `set_pane_geometry` call after the tab becomes
/// active.
struct ProjectTab {
    /// Assigned once by a monotonic counter on [`AppController`] and never
    /// reused -- what the live-run slot and the queue identify a tab by, so
    /// a run stays attached to its own tab across a close that shifts every
    /// later index down.
    id: u64,
    project: GuiProject,
    title: String,
    image: Option<ImageSize>,
    viewport: Option<Viewport>,
    /// This tab's [`StackContext`], read once here -- the settings panel
    /// resolves `auto` against it on every render rather than re-opening a
    /// header. `None` only for an unreadable or frame-less group, which the
    /// entry path never actually produces.
    ctx: Option<StackContext>,
    /// The active Fuse/Align algorithm id, seeded from the first id-sorted
    /// registry entry of each family for an unsaved tab, or from the sealed
    /// manifest for a reopened one.
    fuse_id: String,
    align_id: String,
    /// Only the explicitly-set keys of each section -- `resolve_in` derives
    /// everything else. A reopened project's manifest values land here as
    /// explicit.
    fuse_values: ParamValues,
    align_values: ParamValues,
    project_values: ParamValues,
    /// The explicit values of every method this tab switched away from,
    /// keyed by `settings_panel::menu_key(section, id)`; in memory only.
    remembered: BTreeMap<String, ParamValues>,
    /// One violation per offending `"<section>:<id>"` key -- what lets two
    /// fields carry a message at the same time.
    errors: BTreeMap<String, ParamViolation>,
    /// The one open picker/enum menu's `"<section>:<id>"` key, if any.
    menu_open: Option<String>,
    /// The sections whose `More` fold-out is open.
    expanded: BTreeSet<String>,
    /// Every checkpoint kept in memory since the last save, oldest first --
    /// fused and op-bearing ones alike, in no `.ffp` until
    /// [`AppController::save_active_project`] writes them. A parent is an
    /// index into this list or a saved checkpoint's id.
    held: Vec<job::InMemoryCheckpoint>,
    /// The threads compressing the composites of `held`'s fused entries, each
    /// with the composite file it reads; a save joins them.
    compressing: Vec<(PathBuf, job::Compression)>,
    /// Rows (saved or in memory) whose deletion waits for the next project
    /// save; the list already leaves them out.
    pending_deletes: Vec<job::ParentRef>,
    /// Saved checkpoint ids whose planes sit in the plane cache, newest last.
    viewed: Vec<String>,
    /// The checkpoint list's own current row, by its `checkpoints::
    /// CheckpointEntry` id -- seeded to the newest saved checkpoint on open,
    /// `None` for an `Unsaved` tab with nothing fused yet.
    selected_checkpoint: Option<String>,
    /// The row a checkpoint creation just added while this tab was in view,
    /// by list id, with the creation's generation. A save rewrites the id
    /// and keeps the generation.
    fresh_checkpoint: Option<(String, u64)>,
    /// The current saved row's planes once asked for; reset whenever the
    /// current row changes. Held rows never use it: they carry their own.
    row_planes: Option<RowPlanes>,
    /// A completed run whose alignment left frames unregistered, waiting for
    /// [`AppController::keep_fused`] or [`AppController::discard_fused`];
    /// not counted in `checkpoints` or `held` until kept.
    parked: Option<ParkedRun>,
    /// What the tab's last completed run's alignment did.
    alignment: Option<job::AlignSummary>,
    /// The ordered frame set a fuse actually consumes -- session-only, seeded
    /// from [`entry::project_frames`] and re-seeded from the run's own frames
    /// on every successful run, so a fused tab's list always matches what it
    /// just fused. `excluded` is the same length, `true` at every position whose
    /// frame is left out of the next fuse without moving any other position.
    frames: Vec<PathBuf>,
    excluded: Vec<bool>,
    /// The frame the left canvas pane draws -- a position into `frames`,
    /// never an identity. Seeded to the first not-excluded position when the
    /// tab is created, and kept in step by every edit that moves or shortens
    /// `frames`.
    selected: usize,
    /// The checkpoint the left pane shows, and the brush paints from in the
    /// editor, by list id (`held:<n>` for an unsaved one), while one is chosen
    /// in place of the frame at `selected`. Counts only while the Results
    /// group lists it.
    source_checkpoint: Option<String>,
    /// Whether the editor list's Results and Frames groups hide their rows.
    results_collapsed: bool,
    frames_collapsed: bool,
    /// The sort menu's own selection -- `None` is the dragged state, where
    /// neither `Name` nor `Capture time` is checked. Cleared by a manual
    /// drag.
    frame_sort: Option<images::FrameSort>,
    /// Existence and capture time per source path, read when the path joins
    /// the tab and refreshed only by an explicit relink or a refused use.
    meta: HashMap<PathBuf, images::FrameMeta>,
    /// This tab's own card picture, decoded off the UI thread: by the load
    /// worker for an opened project, by [`AppController::request_thumbnail`]
    /// for a new tab and each fused composite. `Arc`-shared rather than
    /// cloned per push, since [`AppController::project_cards`] rebuilds far
    /// more often than a picture actually changes.
    thumbnail: Option<Arc<overlay::Thumbnail>>,
    /// The newest decode requested for [`Self::thumbnail`]; a result for an
    /// earlier one is dropped.
    thumbnail_generation: u64,
    /// This tab's own run: `Idle` until a fuse starts on it, and whatever it
    /// last settled to afterward -- read by every bottom-bar and card
    /// surface for the tab that owns it, regardless of which tab is active.
    run: job::RunState,
    /// The request behind this tab's own last run, kept for `Retry` --
    /// `None` until a run is started on this tab.
    request: Option<job::JobRequest>,
    /// This tab's own editor session, opened on a worker over the selected
    /// row's Z-Map and stroke chain when editor mode is entered or an
    /// op-bearing row is selected -- `None` until it lands, and cleared
    /// whenever the selected row or planes are replaced (a restore, a new
    /// checkpoint).
    edit: Option<job::EditState>,
    /// The readers that tell where this tab's Lighten and Darken strokes act,
    /// once opened for the current row and frames.
    origin: Option<Arc<job::OriginReaders>>,
    /// The checkpoint renders the strokes of a row opened without a session
    /// are decided against; the session's own map takes over once it is
    /// installed.
    origin_sources: HashMap<String, Arc<job::CheckpointSource>>,
    /// The full pictures of the results the left pane showed, least recently
    /// shown first. They outlive the session and are shared with its map;
    /// the tab's closing drops them.
    kept_sources: Vec<KeptSource>,
    /// The screen-size previews of the listed results, kept with the tab.
    result_previews: Vec<ResultPreview>,
    /// Results whose preview could not be made, by key and stamp.
    preview_failed: Vec<(String, Option<u64>)>,
    /// Whether opening or reading [`Self::origin`] failed for the current
    /// row and frames; they are not opened again until those change.
    origin_failed: bool,
    /// Bumped whenever the session this tab holds, or is opening, is dropped:
    /// an opening session lands only while its generation is still this one.
    session_generation: u64,
    /// The overlay's op list as last built, shared by every draw until the
    /// ops change.
    overlay_ops: Mutex<Option<OverlayOps>>,
    /// The memory limit the frame set behind [`Self::edit`] and
    /// [`Self::origin`] was last opened, or re-opened, under.
    frames_cap: Option<u64>,
    /// The developed RAW frames of this tab's session reader, kept so the next
    /// reader of the same frames reads them without developing again.
    developed: Option<job::DevelopedStore>,
    /// The frame set of this tab's last dropped session or origin readers,
    /// with the frame list it was opened for, while neither is open: the next
    /// session or origin readers over the same frames and memory limit read it
    /// instead of opening the set again.
    kept_frames: Option<(Vec<PathBuf>, job::SharedFrames)>,
    /// This tab's own failed, cancelled or sources-missing run, if its most
    /// recent attempt did not succeed -- `None` once a later success clears
    /// it. Keyed by tab rather than by path so it survives an Unsaved ->
    /// Opened identity change and disappears with the tab on close.
    failure: Option<TabFailure>,
}

/// The next [`OpsKey::base`]; a build takes one, so no two builds share it.
static NEXT_OPS_BASE: AtomicU64 = AtomicU64::new(1);

/// What a tab's overlay op list was built from, bar the dragged stroke.
struct OpsInputs {
    /// With a session: its generation and op revision.
    session: Option<(u64, u64)>,
    /// With none: the selected row and the count of in-memory rows.
    row: Option<String>,
    held: usize,
    /// The colour of a checkpoint stroke depends on the frame count.
    frames: usize,
}

impl OpsInputs {
    fn of(tab: &ProjectTab) -> Self {
        match &tab.edit {
            Some(edit) => Self {
                session: Some((tab.session_generation, edit.op_revision())),
                row: None,
                held: 0,
                frames: tab.frames.len(),
            },
            None => Self {
                session: None,
                row: tab.selected_checkpoint.clone(),
                held: tab.held.len(),
                frames: tab.frames.len(),
            },
        }
    }

    /// The dragged stroke that has landed on `tab` since these were taken,
    /// when that is the only change: its id and path length.
    fn landed_since(&self, tab: &ProjectTab) -> Option<(u64, usize)> {
        let (id, len, before) = tab.edit.as_ref()?.landed_stroke()?;
        (self.frames == tab.frames.len() && self.session == Some((tab.session_generation, before)))
            .then_some((id, len))
    }

    /// Whether `tab` still has these inputs, compared without copying.
    fn is_current(&self, tab: &ProjectTab) -> bool {
        self.frames == tab.frames.len()
            && match &tab.edit {
                Some(edit) => self.session == Some((tab.session_generation, edit.op_revision())),
                None => {
                    self.session.is_none()
                        && self.row.as_deref() == tab.selected_checkpoint.as_deref()
                        && self.held == tab.held.len()
                }
            }
    }
}

/// A tab's overlay op list and checkpoint colours as last built.
#[derive(Clone)]
struct OverlayOps {
    inputs: Arc<OpsInputs>,
    key: OpsKey,
    ops: Arc<[job::Op]>,
    checkpoint_colors: Arc<BTreeMap<String, [u8; 3]>>,
}

/// A run outcome recorded against its own tab rather than the project's
/// identity path -- [`ProjectTab::failure`]'s payload.
struct TabFailure {
    kind: FailureKind,
    stage: String,
    reason: String,
}

/// What a refusal dialog offers beside dismissing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalAction {
    /// Choose another folder to open.
    PickFolder,
    /// Locate the frames of the tab with this id.
    LocateTab(u64),
    /// Nothing beyond closing the dialog.
    Close,
}

/// A refusal's own title and the action its dialog offers.
struct Refusal {
    title: String,
    action: RefusalAction,
}

/// The missing-sources dialog's own payload: which tab it names, its
/// counts ([`overlay::sources_missing_body`]) and the project's file name
/// for its context line.
struct SourcesNotice {
    tab_id: u64,
    missing: usize,
    total: usize,
    file_name: String,
}

/// A saved row's planes, as far as they have got.
enum RowPlanes {
    /// A saved row whose planes are not cached yet; the canvas keeps what
    /// it showed until they are.
    Pending,
    /// The composite, and the Z-Map unless it failed to read.
    Ready(PathBuf, Option<PathBuf>),
    /// The right pane's refusal text, one entry per line.
    Refused(Vec<String>),
}

/// What the active tab can show in the right pane right now.
enum TabPlanes {
    Ready(PathBuf, Option<PathBuf>),
    Pending,
    None,
}

/// The one checkpoint render in flight, op-bearing or fused, if any, and
/// where its worker parks the result -- [`LoadSlot`]'s shape.
#[derive(Default)]
struct RenderSlot {
    /// The tab (by id) and row the running worker renders.
    in_flight: Option<(u64, String)>,
    /// Set when a worker starts, until [`AppController::take_render_started`].
    started: bool,
    outcome: Arc<Mutex<Option<RenderOutcome>>>,
}

type RenderOutcome = Result<(PathBuf, Option<PathBuf>), Vec<String>>;

/// The card-picture decodes in flight and where their workers park the
/// results: tab id, the generation the decode was requested for, and the
/// picture (`None` for a failed decode).
#[derive(Default)]
struct ThumbnailSlot {
    in_flight: usize,
    /// Set when a worker starts, until [`AppController::take_thumbnails_started`].
    started: bool,
    parked: Arc<Mutex<Vec<ParkedPicture>>>,
}

type ParkedPicture = (u64, u64, Option<overlay::Thumbnail>);

/// The editor sessions being opened and where their workers park the
/// results: tab id, the session generation each was started for, and the
/// opened session or why it failed. Two tabs may open at once.
#[derive(Default)]
struct EditSlot {
    in_flight: Vec<(u64, u64)>,
    /// Set when a worker starts, until [`AppController::take_session_started`].
    started: bool,
    parked: Arc<Mutex<Vec<ParkedSession>>>,
    /// Frame sets being re-opened under a changed memory limit: tab id,
    /// session generation and the limit each was started for.
    reopening: Vec<(u64, u64, Option<u64>)>,
    parked_reopens: Arc<Mutex<Vec<ParkedReopen>>>,
}

type ParkedSession = (u64, u64, Result<job::EditState, String>);

type ParkedReopen = (u64, u64, Option<u64>, Result<job::SharedFrames, String>);

impl EditSlot {
    fn opening(&self, tab_id: u64, generation: u64) -> bool {
        self.in_flight.contains(&(tab_id, generation))
    }

    /// Whether the tab's frame set is being re-opened for `generation`.
    fn reopening(&self, tab_id: u64, generation: u64) -> bool {
        self.reopening
            .iter()
            .any(|&(tab, started, _)| (tab, started) == (tab_id, generation))
    }
}

/// The checkpoint renders workers make for edit sessions: the tab id,
/// session generation and checkpoint key of each running one and of each that
/// failed, and where workers park the render or why it failed.
#[derive(Default)]
struct SourceSlot {
    in_flight: Vec<(u64, u64, String)>,
    failed: Vec<(u64, u64, String)>,
    parked: Arc<Mutex<Vec<ParkedSource>>>,
    /// Renders started so far; names the next scratch file.
    renders: u64,
    /// The tab, session generation and key of the one running render a
    /// choice of a result started.
    choice: Option<(u64, u64, String)>,
    /// The tab whose newest choice waits for the running one to end.
    waiting: Option<u64>,
    /// While set, a render worker waits before it renders.
    hold: Arc<AtomicBool>,
}

/// Tab id, session generation, key, held stamp the render was made for, and
/// the render or why it failed.
type ParkedSource = (
    u64,
    u64,
    String,
    Option<u64>,
    Result<job::CheckpointSource, String>,
);

/// A listed result's screen-size preview.
struct ResultPreview {
    key: String,
    /// The [`held_stamp`] the preview was made for; `None` for a saved id.
    stamp: Option<u64>,
    pixels: Arc<PreviewPixels>,
}

/// A result's full picture kept for a revisit.
struct KeptSource {
    key: String,
    /// The [`held_stamp`] the picture was rendered for; `None` for a saved id.
    stamp: Option<u64>,
    source: Arc<job::CheckpointSource>,
}

impl SourceSlot {
    /// Whether the render of `key` runs or failed for the tab's session.
    fn knows(&self, tab_id: u64, generation: u64, key: &str) -> bool {
        self.in_flight
            .iter()
            .chain(&self.failed)
            .any(|(tab, started, k)| (*tab, *started, k.as_str()) == (tab_id, generation, key))
    }
}

/// The origin readers being opened and where their workers park the results:
/// tab id, the session generation each was started for, the checkpoint the
/// worker renders into the plane cache (if any), and the readers or why they
/// failed.
#[derive(Default)]
struct OriginSlot {
    in_flight: Vec<(u64, u64, Option<String>)>,
    /// Set when a worker starts, until [`AppController::take_origin_started`].
    started: bool,
    parked: Arc<Mutex<Vec<ParkedOrigin>>>,
}

type ParkedOrigin = (u64, u64, Result<Arc<job::OriginReaders>, String>);

impl OriginSlot {
    fn opening(&self, tab_id: u64, generation: u64) -> bool {
        self.in_flight
            .iter()
            .any(|(tab, started, _)| (*tab, *started) == (tab_id, generation))
    }

    /// The checkpoints the running workers render into the plane cache.
    fn rendering(&self) -> Vec<String> {
        self.in_flight
            .iter()
            .filter_map(|(.., id)| id.clone())
            .collect()
    }
}

/// Where an origin worker finds the composite the strokes were drawn over.
enum OriginComposite {
    Cached(PathBuf),
    Render {
        project: ProjectSnapshot,
        scratch_root: PathBuf,
        id: String,
    },
}

/// Whether the active tab has an editor session, is opening one, or cannot.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionOpen {
    Open,
    Opening,
    Unavailable,
}

/// The export modal's own state: which tab it names, the context line
/// already composed for its row (per-kind prose, not a separate "kind"
/// label -- the kind is named through this prose, never through its own
/// badge), and how far the write itself has got.
struct ExportDialog {
    tab_id: u64,
    context: String,
    stage: ExportStage,
    /// The chosen destination's full path, set alongside
    /// `destination_name` -- kept so a refused export can be retried at the
    /// same path once `Find frames…` resolves its sources, without
    /// prompting the save dialog again.
    destination: Option<PathBuf>,
    /// The format and settings the modal shows; copied into
    /// `AppState::export_choice` and saved only once an export succeeds.
    choice: ExportChoice,
    /// The descriptor id whose list is open.
    open_menu: Option<String>,
}

/// Which position an export modal names -- the four kinds its own
/// context line tells apart.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExportKind {
    Saved,
    Held,
    /// A held retouch checkpoint with no unsealed edits after it.
    HeldRetouch,
    Live,
}

/// The export modal's own context line for `kind`: a saved, retouch or
/// live row names its algorithm and local time, a held fuse result does not
/// -- it has neither yet, only its own "just fused" state.
fn export_copy_for(kind: ExportKind, algorithm: &str, timestamp: &str) -> String {
    match kind {
        ExportKind::Saved => format!("{algorithm} · {timestamp}"),
        ExportKind::Held => "Unsaved result".to_string(),
        ExportKind::HeldRetouch => format!("Retouch checkpoint on {algorithm} · {timestamp}"),
        ExportKind::Live => format!("Unsaved edits on {algorithm} · {timestamp}"),
    }
}

enum ExportStage {
    Ready,
    Writing,
    Refused { lines: Vec<String>, locate: bool },
}

/// An export write's own outcome, as [`ExportSlot`] parks it: written, or
/// the modal's own refusal lines.
type ExportOutcome = Result<(), job::ExportRefusal>;

/// The one export write in flight, if any, and where its worker parks the
/// result -- [`RenderSlot`]'s twin for [`job::export_position`].
#[derive(Default)]
struct ExportSlot {
    in_flight: Option<u64>,
    started: bool,
    /// A window close arrived while the write ran and is held until it settles.
    quit_waiting: bool,
    outcome: Arc<Mutex<Option<ExportOutcome>>>,
}

/// What an in-memory row's planes and fuse state come from.
enum RowBase {
    /// The fused in-memory entry at this index.
    Held(usize),
    Saved(String),
}

/// The finished fuse `entry` holds, if it is one.
fn fused_of(entry: &job::InMemoryCheckpoint) -> Option<&job::HeldCheckpoint> {
    match &entry.kind {
        job::InMemoryKind::Fused(held) => Some(held),
        _ => None,
    }
}

/// A number that changes when unsaved entry `index` or any entry it builds
/// on changes: each link's creation time and its fuse files or op count
/// (ops are only appended), so a new stroke gives a new preview identity.
fn held_stamp(held: &[job::InMemoryCheckpoint], index: usize) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut next = Some(index);
    while let Some(at) = next.take() {
        let Some(entry) = held.get(at) else { break };
        at.hash(&mut hasher);
        match &entry.kind {
            job::InMemoryKind::Fused(fused) => {
                (fused.created_at, &fused.composite).hash(&mut hasher);
            }
            job::InMemoryKind::Ops { ops, created_at } => {
                (created_at, ops.len()).hash(&mut hasher);
            }
        }
        match &entry.parent {
            Some(job::ParentRef::Entry(parent)) if *parent < at => next = Some(*parent),
            Some(job::ParentRef::Saved(id)) => id.hash(&mut hasher),
            _ => {}
        }
    }
    hasher.finish()
}

/// The left pane's label for the checkpoint of `row`, the fields its Results
/// row shows.
fn checkpoint_pane_label(row: &images::ResultRow) -> String {
    let mut label = String::from("Checkpoint \u{b7} ");
    if let Some(name) = &row.label {
        label.push_str(name);
        label.push_str(" \u{b7} ");
    }
    label.push_str(&format!("{} {}", row.method, row.time));
    let strokes = images::stroke_text(row.strokes);
    if !strokes.is_empty() {
        label.push(' ');
        label.push_str(&strokes);
    }
    label
}

/// How many brush strokes `ops` hold.
fn stroke_count(ops: &[job::Op]) -> usize {
    ops.iter()
        .filter(|op| matches!(op, job::Op::BrushStroke { .. }))
        .count()
}

/// The delete question's body for a checkpoint `strokes` brush strokes
/// paint from, empty when none does.
fn used_checkpoint_body(strokes: usize) -> String {
    match strokes {
        0 => String::new(),
        1 => "1 brush stroke paints from this checkpoint. It is hidden, not deleted, so it \
              keeps working."
            .to_string(),
        n => format!(
            "{n} brush strokes paint from this checkpoint. It is hidden, not deleted, so they \
             keep working."
        ),
    }
}

/// A held checkpoint whose run diverged on `diverged`, by frame file name.
struct ParkedRun {
    held: job::HeldCheckpoint,
    diverged: Vec<String>,
}

impl ProjectTab {
    /// The RAW develop precision this tab's fuse runs at: an opened
    /// project's own, half precision for one not saved yet.
    fn raw_precision(&self) -> job::RawPrecision {
        match &self.project {
            GuiProject::Unsaved(_) => Default::default(),
            GuiProject::Opened(project) => project.manifest().raw_precision(),
        }
    }

    /// `thumbnail` is the picture the load worker already decoded, if any.
    /// `meta` and `geometry` (`entry::tab_geometry`) are the frames' metadata
    /// and first-frame geometry when already read; `None` reads each here.
    fn new(
        project: GuiProject,
        id: u64,
        thumbnail: Option<Arc<overlay::Thumbnail>>,
        meta: Option<HashMap<PathBuf, images::FrameMeta>>,
        geometry: Option<Option<(u32, u32, u32)>>,
    ) -> Self {
        let title = entry::tab_title(&project);
        let geometry = geometry.unwrap_or_else(|| entry::tab_geometry(&project));
        let ctx = entry::stack_context_from(&project, geometry);
        let image = geometry.map(|(width, height, _)| ImageSize { width, height });
        let (fuse_id, fuse_values, align_id, align_values, project_values) =
            settings_panel::seed_algorithm_state(&project);
        let selected_checkpoint = match &project {
            GuiProject::Unsaved(_) => None,
            GuiProject::Opened(p) => p.history().visible().first().map(|c| c.id.clone()),
        };
        let frames = entry::project_frames(&project);
        let excluded = vec![false; frames.len()];
        let selected = images::first_included(&excluded);
        let meta = meta.unwrap_or_else(|| images::read_metadata(&frames));
        ProjectTab {
            id,
            project,
            title,
            image,
            viewport: None,
            ctx,
            fuse_id,
            align_id,
            fuse_values,
            align_values,
            project_values,
            remembered: BTreeMap::new(),
            errors: BTreeMap::new(),
            menu_open: None,
            expanded: BTreeSet::new(),
            held: Vec::new(),
            compressing: Vec::new(),
            pending_deletes: Vec::new(),
            viewed: Vec::new(),
            selected_checkpoint,
            fresh_checkpoint: None,
            row_planes: None,
            parked: None,
            alignment: None,
            frames,
            excluded,
            selected,
            source_checkpoint: None,
            results_collapsed: false,
            frames_collapsed: false,
            frame_sort: None,
            meta,
            thumbnail,
            thumbnail_generation: 0,
            run: job::RunState::Idle,
            request: None,
            edit: None,
            origin: None,
            origin_sources: HashMap::new(),
            kept_sources: Vec::new(),
            result_previews: Vec::new(),
            preview_failed: Vec::new(),
            origin_failed: false,
            session_generation: 0,
            overlay_ops: Mutex::new(None),
            frames_cap: None,
            developed: None,
            kept_frames: None,
            failure: None,
        }
    }

    /// What closing this tab would lose besides a modified live: the
    /// in-memory checkpoints the list still shows, and the queued deletes of
    /// saved checkpoints.
    fn unsaved_parts(&self) -> (usize, usize) {
        let listed = (0..self.held.len())
            .filter(|&index| !self.pending_deletes.contains(&job::ParentRef::Entry(index)))
            .count();
        let deletes = self
            .pending_deletes
            .iter()
            .filter(|parent| matches!(parent, job::ParentRef::Saved(_)))
            .count();
        (listed, deletes)
    }

    /// Whether closing this tab loses something the user can see: a modified
    /// live, a listed in-memory checkpoint or a queued delete of a saved one.
    fn loses_on_close(&self) -> bool {
        let (listed, deletes) = self.unsaved_parts();
        self.live_modified() || listed > 0 || deletes > 0
    }

    /// Whether this tab holds work no `.ffp` contains: a never-saved
    /// project, or anything [`Self::loses_on_close`] names.
    fn unsaved(&self) -> bool {
        matches!(self.project, GuiProject::Unsaved(_)) || self.loses_on_close()
    }

    /// Whether quitting now would lose work of this tab: what
    /// [`Self::loses_on_close`] names, or a parked run still waiting for Keep
    /// or Discard.
    fn quit_loses_work(&self) -> bool {
        self.loses_on_close() || self.parked.is_some()
    }

    /// The frames a fuse of this tab would actually use -- `frames` with
    /// every excluded position left out, order otherwise unchanged.
    fn included_frames(&self) -> Vec<PathBuf> {
        self.frames
            .iter()
            .enumerate()
            .filter(|(i, _)| !self.excluded.get(*i).copied().unwrap_or(false))
            .map(|(_, path)| path.clone())
            .collect()
    }

    /// This tab's own checkpoint count: every visible checkpoint in the
    /// project's history (`History::visible`, branch-complete rather than one
    /// lineage) plus every checkpoint fused since the last save. `0` for an
    /// `Unsaved` tab with nothing fused yet.
    fn checkpoint_count(&self) -> usize {
        let saved = match &self.project {
            GuiProject::Opened(project) => project.history().visible().len(),
            GuiProject::Unsaved(_) => 0,
        };
        saved + self.held.len()
    }

    /// The number of rows the checkpoint list shows: visible saved
    /// checkpoints less the queued deletes of saved ones, plus the listed
    /// in-memory ones.
    fn listed_checkpoint_count(&self) -> usize {
        let saved = match &self.project {
            GuiProject::Opened(project) => project.history().visible().len(),
            GuiProject::Unsaved(_) => 0,
        };
        let (listed, deletes) = self.unsaved_parts();
        saved.saturating_sub(deletes) + listed
    }

    /// Whether this tab can enter editor mode: at least one checkpoint, its
    /// own run neither live nor waiting in the queue, and `frames` still
    /// naming the frame set the fused planes were built from -- the newest
    /// held checkpoint's own `sources`, or a reopened project's own manifest
    /// when nothing is held.
    fn can_edit(&self) -> bool {
        if self.checkpoint_count() == 0 {
            return false;
        }
        if job::is_live(&self.run) || matches!(self.run, job::RunState::Queued { .. }) {
            return false;
        }
        let Some((fused, _)) = self.fused() else {
            return false;
        };
        self.frames == fused
    }

    /// Reads the metadata of every frame `meta` does not hold yet.
    fn read_missing_meta(&mut self) {
        let missing: Vec<PathBuf> = self
            .frames
            .iter()
            .filter(|path| !self.meta.contains_key(*path))
            .cloned()
            .collect();
        if !missing.is_empty() {
            self.meta.extend(images::read_metadata(&missing));
        }
    }

    /// The sources and registration behind this tab's *selected* row --
    /// a held row's own `sources`/`registration`, or a saved checkpoint's
    /// own fuse state (`Project::fuse_state`), never the project head's
    /// when a different row is selected. `None` for an unsaved, never-fused
    /// tab, or when the selected row does not resolve.
    fn fused(&self) -> Option<(Vec<PathBuf>, job::Registration)> {
        let key = self.selected_checkpoint.as_deref()?;
        if checkpoints::held_index(key).is_none() {
            return self.saved_fused(key);
        }
        match self.resolve_row(key)? {
            RowBase::Held(base) => {
                let held = fused_of(self.held.get(base)?)?;
                Some((held.sources.clone(), held.registration.clone()))
            }
            RowBase::Saved(id) => self.saved_fused(&id),
        }
    }

    /// How many sources [`Self::fused`] would return, read without cloning
    /// them.
    fn fused_source_count(&self) -> Option<usize> {
        let saved_count = |id: &str| match &self.project {
            GuiProject::Opened(project) => Some(project.fuse_record(id).ok()?.sources.len()),
            _ => None,
        };
        let key = self.selected_checkpoint.as_deref()?;
        if checkpoints::held_index(key).is_none() {
            return saved_count(key);
        }
        match self.resolve_row(key)? {
            RowBase::Held(base) => Some(fused_of(self.held.get(base)?)?.sources.len()),
            RowBase::Saved(id) => saved_count(&id),
        }
    }

    /// [`Self::fused`] for saved checkpoint `id`: its fuse state's sources,
    /// resolved against the project's own location, and registration.
    fn saved_fused(&self, id: &str) -> Option<(Vec<PathBuf>, job::Registration)> {
        let GuiProject::Opened(project) = &self.project else {
            return None;
        };
        let record = project.fuse_state(id).ok()?;
        let sources = record
            .sources
            .iter()
            .map(|source| project.source_path(source))
            .collect();
        Some((sources, record.registration))
    }

    /// The nearest fused in-memory entry or saved checkpoint row `key`
    /// descends from, following parents; `None` when the chain does not
    /// resolve.
    fn resolve_row(&self, key: &str) -> Option<RowBase> {
        let Some(mut index) = checkpoints::held_index(key) else {
            return Some(RowBase::Saved(key.to_string()));
        };
        loop {
            let entry = self.held.get(index)?;
            if fused_of(entry).is_some() {
                return Some(RowBase::Held(index));
            }
            match entry.parent.as_ref()? {
                job::ParentRef::Entry(parent) => index = *parent,
                job::ParentRef::Saved(id) => return Some(RowBase::Saved(id.clone())),
            }
        }
    }

    /// The id list row `row` carries once a save wrote this tab's held
    /// entries as `ids`: a held row's saved id, a saved row's own. `None`
    /// for a held row the save did not write.
    fn saved_row_key(
        &self,
        row: &str,
        ids: &[String],
        keep: Option<&job::ParentRef>,
    ) -> Option<String> {
        let Some(entry) = checkpoints::held_index(row) else {
            return Some(row.to_string());
        };
        // `ids` holds one id per written entry.
        let kept = job::kept_entries(&self.held, &self.pending_deletes, keep);
        if !kept.get(entry).copied().unwrap_or(false) {
            return None;
        }
        ids.get(kept[..entry].iter().filter(|written| **written).count())
            .cloned()
    }

    /// The nearest checkpoint without ops at or above list row `key`: the
    /// fuse a retouch chain starts from.
    fn fused_origin(&self, key: &str) -> Option<String> {
        let saved_origin = |id: &str| {
            let GuiProject::Opened(project) = &self.project else {
                return None;
            };
            let chain = project.history().ancestors(id).ok()?;
            chain
                .into_iter()
                .find(|c| c.ops.is_empty())
                .map(|c| c.id.clone())
        };
        let Some(mut index) = checkpoints::held_index(key) else {
            return saved_origin(key);
        };
        loop {
            let entry = self.held.get(index)?;
            if fused_of(entry).is_some() {
                return Some(checkpoints::held_key(index));
            }
            match entry.parent.as_ref()? {
                job::ParentRef::Entry(parent) if *parent < index => index = *parent,
                job::ParentRef::Entry(_) => return None,
                job::ParentRef::Saved(id) => return saved_origin(id),
            }
        }
    }

    /// Whether the editor list shows checkpoint `key` as a Results row.
    fn lists_checkpoint(&self, key: &str) -> bool {
        self.image_groups().rows.iter().any(|row| row.key == key)
    }

    /// The colour of checkpoint `key`, a saved id or an unsaved entry's key:
    /// hidden checkpoints keep theirs. `None` for a key the tab does not hold.
    fn checkpoint_colour(&self, key: &str) -> Option<[u8; 3]> {
        let history = match &self.project {
            GuiProject::Opened(project) => Some(project.history()),
            GuiProject::Unsaved(_) => None,
        };
        let colour = match checkpoints::held_index(key) {
            Some(index) if index < self.held.len() => job::entry_colour_index(
                history.map_or(0, |history| history.next_colour_index()),
                index,
            ),
            Some(_) => return None,
            None => history?.colour_index(key).ok()?,
        };
        let sources = u32::try_from(self.frames.len().max(1)).unwrap_or(u32::MAX);
        Some(job::checkpoint_color(colour, sources))
    }

    /// The editor list's Results rows: every checkpoint the checkpoint list
    /// shows, in its order, whose pixel grid matches the edited row's; the
    /// rest are counted per reason.
    fn image_groups(&self) -> images::Groups {
        let _scope = measurement_scope("gui_image_groups");
        let (saved, history) = match &self.project {
            GuiProject::Opened(project) => (project.history().all(), Some(project.history())),
            GuiProject::Unsaved(_) => (Vec::new(), None),
        };
        let listed = checkpoints::build_model(
            &saved,
            &self.held,
            &self.pending_deletes,
            checkpoints::today(),
            None,
            0.0,
        );
        let base = self.selected_checkpoint.as_deref();
        let origin = base
            .and_then(|key| self.fused_origin(key))
            .filter(|origin| Some(origin.as_str()) != base);
        // Each saved checkpoint's nearest op-less ancestor, itself included:
        // the fuse it renders against. A checkpoint is walked once however
        // many rows descend from it; a chain without one is left out.
        let mut fused = HashMap::with_capacity(saved.len());
        if let Some(history) = history {
            let mut walked = Vec::new();
            for &checkpoint in &saved {
                walked.clear();
                let mut current = checkpoint;
                let found = loop {
                    if let Some(&known) = fused.get(current.id.as_str()) {
                        break Some(known);
                    }
                    walked.push(current.id.as_str());
                    if current.ops.is_empty() {
                        break Some(current);
                    }
                    match current.parent.as_deref().map(|parent| history.get(parent)) {
                        Some(Ok(parent)) => current = parent,
                        _ => break None,
                    }
                };
                if let Some(found) = found {
                    for id in walked.drain(..) {
                        fused.insert(id, found);
                    }
                }
            }
        }
        let saved_grid = |id: &str| {
            let GuiProject::Opened(project) = &self.project else {
                return None;
            };
            Some(project.pixel_grid(fused.get(id)?.fuse.as_ref()?))
        };
        let grid = |row: &RowBase| match row {
            RowBase::Held(index) => self
                .held
                .get(*index)
                .and_then(fused_of)
                .map(job::PixelGrid::held),
            RowBase::Saved(id) => saved_grid(id),
        };
        let base_grid = base
            .and_then(|key| self.resolve_row(key))
            .and_then(|row| grid(&row));
        // Saved rows on one fuse share its verdict.
        let mut verdicts: HashMap<&str, Option<job::GridMismatch>> = HashMap::new();
        let mut mismatch = |candidate: &RowBase| {
            let base_grid = base_grid.as_ref()?;
            match candidate {
                RowBase::Saved(id) => *verdicts
                    .entry(fused.get(id.as_str())?.id.as_str())
                    .or_insert_with(|| base_grid.mismatch(&saved_grid(id)?)),
                RowBase::Held(_) => base_grid.mismatch(&grid(candidate)?),
            }
        };
        let mut hidden = [0usize; images::MISMATCH_ORDER.len()];
        let mut rows = Vec::new();
        for key in listed.entries.into_iter().filter_map(|entry| entry.id) {
            if base != Some(key.as_str())
                && let Some(candidate) = self.resolve_row(&key)
                && let Some(reason) = mismatch(&candidate)
            {
                let slot = images::MISMATCH_ORDER
                    .iter()
                    .position(|r| *r == reason)
                    .expect("MISMATCH_ORDER names every reason");
                hidden[slot] += 1;
                continue;
            }
            let held_at = checkpoints::held_index(&key);
            let (algorithm, created_at, label, strokes) = match held_at {
                Some(index) => {
                    let Some(entry) = self.held.get(index) else {
                        continue;
                    };
                    let strokes = match &entry.kind {
                        job::InMemoryKind::Ops { ops, .. } => stroke_count(ops),
                        job::InMemoryKind::Fused(_) => 0,
                    };
                    (
                        checkpoints::held_algorithm(index, &self.held, &saved),
                        entry.created_at(),
                        None,
                        strokes,
                    )
                }
                None => {
                    let Some(history) = history else { continue };
                    let Ok(checkpoint) = history.get(&key) else {
                        continue;
                    };
                    (
                        checkpoint.algorithm.clone(),
                        checkpoint.created_at,
                        checkpoint.label.clone(),
                        stroke_count(&checkpoint.ops),
                    )
                }
            };
            let mut badges = Vec::new();
            if base == Some(key.as_str()) {
                badges.push("BASE");
            } else if origin.as_deref() == Some(key.as_str()) {
                badges.push("FUSION");
            }
            if held_at.is_some() {
                badges.push("UNSAVED");
            }
            rows.push(images::ResultRow {
                colour: self
                    .checkpoint_colour(&key)
                    .expect("a listed checkpoint has a colour"),
                label,
                method: checkpoints::algorithm_label(&algorithm),
                time: checkpoints::local_hhmmss(created_at),
                strokes,
                badges,
                key,
            });
        }
        let selected = self
            .source_checkpoint
            .clone()
            .filter(|key| rows.iter().any(|row| &row.key == key));
        images::Groups {
            rows,
            hidden: images::MISMATCH_ORDER.into_iter().zip(hidden).collect(),
            selected,
            results_collapsed: self.results_collapsed,
            frames_collapsed: self.frames_collapsed,
        }
    }

    /// What the thumbnail of `row` shows: the frame, or the checkpoint with a
    /// copy of the unsaved entries (`held` builds it, only when an unsaved row
    /// needs it). `None` for rows without a thumbnail and for a frame whose
    /// file is unresolved.
    fn preview_source(
        &self,
        row: &images::ImageRow,
        scratch_root: &Path,
        held: impl FnOnce() -> HeldSnapshot,
    ) -> Option<PreviewSource> {
        match row.kind {
            images::RowKind::Frame => {
                let unresolved = self.meta.get(&row.path).is_none_or(|meta| meta.unresolved);
                (row.frame.is_some() && !unresolved).then(|| PreviewSource::Frame(row.path.clone()))
            }
            images::RowKind::Checkpoint => {
                Some(self.checkpoint_preview_source(row.key.clone()?, scratch_root, held))
            }
            _ => None,
        }
    }

    /// What the preview of result `key` renders from.
    fn checkpoint_preview_source(
        &self,
        key: String,
        scratch_root: &Path,
        held: impl FnOnce() -> HeldSnapshot,
    ) -> PreviewSource {
        let (stamp, held) = match checkpoints::held_index(&key) {
            Some(index) => (held_stamp(&self.held, index), held()),
            None => (0, HeldSnapshot::default()),
        };
        let (project, planes) = match &self.project {
            GuiProject::Opened(project) => (
                Some(PreviewProject(project.snapshot())),
                PlaneCache(Some(scratch_root.to_path_buf())),
            ),
            GuiProject::Unsaved(_) => (None, PlaneCache::default()),
        };
        PreviewSource::Checkpoint {
            project,
            key,
            stamp,
            held,
            planes,
        }
    }

    /// The chosen checkpoint, while the Results group lists it.
    fn listed_source(&self) -> Option<String> {
        self.source_checkpoint.as_ref()?;
        self.image_groups().selected
    }

    /// Falls back to the frame at `selected` once the chosen checkpoint is
    /// no longer listed.
    fn prune_source_checkpoint(&mut self) {
        self.source_checkpoint = self.listed_source();
    }

    /// Where a checkpoint taken from the current row is recorded: under the
    /// row itself, a saved checkpoint or an in-memory entry. `None` with no
    /// current row.
    fn row_parent(&self) -> Option<job::ParentRef> {
        let key = self.selected_checkpoint.as_deref()?;
        Some(match checkpoints::held_index(key) {
            Some(index) => job::ParentRef::Entry(index),
            None => job::ParentRef::Saved(key.to_string()),
        })
    }

    /// The key the selected row's planes are rendered and cached under: an
    /// op-bearing in-memory row shows its nearest saved ancestor's planes,
    /// every other row its own.
    fn plane_key(&self) -> Option<String> {
        let key = self.selected_checkpoint.as_deref()?;
        let on_entry = checkpoints::held_index(key)
            .and_then(|index| self.held.get(index))
            .is_some_and(|entry| fused_of(entry).is_none());
        match self.resolve_row(key) {
            Some(RowBase::Saved(id)) if on_entry => Some(id),
            _ => Some(key.to_string()),
        }
    }

    /// The current row's composite file once it exists: a fused in-memory
    /// row's own, a saved row's once its planes are ready.
    fn row_composite(&self) -> Option<PathBuf> {
        let key = self.selected_checkpoint.as_deref()?;
        if let Some(held) = checkpoints::held_index(key)
            .and_then(|index| self.held.get(index))
            .and_then(fused_of)
        {
            return Some(held.composite.clone());
        }
        match &self.row_planes {
            Some(RowPlanes::Ready(composite, _)) => Some(composite.clone()),
            _ => None,
        }
    }

    /// The ops the row's planes already show: a saved checkpoint's render
    /// carries its own op chain; a fused in-memory row's planes carry none.
    fn base_ops(&self) -> Vec<job::Op> {
        let GuiProject::Opened(project) = &self.project else {
            return Vec::new();
        };
        let Some(key) = self
            .plane_key()
            .filter(|key| checkpoints::held_index(key).is_none())
        else {
            return Vec::new();
        };
        project
            .history()
            .op_chain(&key)
            .map(|ops| ops.into_iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Every stroke the overlay draws: the ones in the row's planes, the
    /// session's own and the stroke being dragged. With no session, the
    /// row's planes' strokes and its in-memory ones. Built again only when
    /// they change.
    fn overlay_ops(&self) -> OverlayOps {
        let live = self
            .edit
            .as_ref()
            .and_then(|edit| edit.stroke.as_ref())
            .map(|stroke| (stroke.id(), stroke.path_so_far().len()));
        let mut cache = self
            .overlay_ops
            .lock()
            .expect("no thread panics holding the overlay op cache");
        let mut landed = None;
        let base = match cache.as_ref() {
            Some(built) if built.inputs.is_current(self) => {
                if built.key.live == live {
                    return built.clone();
                }
                built.key.base
            }
            stale => {
                landed = stale.filter(|_| live.is_none()).and_then(|built| {
                    let (id, len) = built.inputs.landed_since(self)?;
                    let (dragged, _) = built.key.live?;
                    (dragged == id).then_some(LandedStroke {
                        from: built.key.base,
                        id,
                        len,
                    })
                });
                NEXT_OPS_BASE.fetch_add(1, Ordering::Relaxed)
            }
        };
        let ops: Arc<[job::Op]> = self.listed_ops().into();
        let checkpoint_colors = ops
            .iter()
            .filter_map(|op| match op {
                job::Op::BrushStroke {
                    source: job::StrokeSource::Checkpoint(id),
                    ..
                } => Some((id.clone(), self.checkpoint_colour(id)?)),
                _ => None,
            })
            .collect::<BTreeMap<_, _>>()
            .into();
        let built = OverlayOps {
            inputs: Arc::new(OpsInputs::of(self)),
            key: OpsKey { base, live, landed },
            ops,
            checkpoint_colors,
        };
        *cache = Some(built.clone());
        built
    }

    fn listed_ops(&self) -> Vec<job::Op> {
        let Some(edit) = &self.edit else {
            let held = self
                .selected_checkpoint
                .as_deref()
                .and_then(checkpoints::held_index)
                .and_then(|index| checkpoints::stroke_chain(&self.held, index))
                .unwrap_or_default();
            return self.base_ops().into_iter().chain(held).collect();
        };
        let mut ops = edit.drawn_ops();
        if let Some(stroke) = &edit.stroke {
            ops.push(job::Op::BrushStroke {
                source: stroke.source().clone(),
                path: stroke.path_so_far().to_vec(),
                radius: stroke.radius(),
                softness: stroke.softness(),
                mode: stroke.mode(),
                opacity: stroke.opacity(),
            });
        }
        ops
    }

    /// Drops the installed session, if any, and starts a new session
    /// generation so one still opening for the old state is dropped when it
    /// lands. The frame set of the dropped session or origin readers is kept
    /// for the next ones.
    /// Returns whether an installed session was dropped.
    fn drop_session(&mut self) -> bool {
        self.session_generation += 1;
        let origin = self.origin.take();
        self.origin_sources.clear();
        self.origin_failed = false;
        let edit = self.edit.take();
        let dropped = edit.is_some();
        let reader = match edit {
            Some(edit) => {
                if let Some(store) = edit.sources.developed_store() {
                    self.developed = Some(store);
                }
                Some(edit.sources)
            }
            None => origin.map(|origin| Arc::clone(origin.sources())),
        };
        if let Some(reader) = reader {
            let frames = (0..reader.len())
                .map(|index| reader.frame(index).path.clone())
                .collect();
            self.kept_frames = Some((frames, reader));
        }
        dropped
    }

    /// The checkpoints rendered for the left pane and the brush: with a
    /// session, the chosen one and every one a stroke of the session paints
    /// from, base ops included; with none, the chosen one and, once the
    /// origin readers are open, every one a stroke of the row's ops paints
    /// from.
    fn wanted_sources(&self) -> BTreeSet<String> {
        let mut wanted = self.stroke_sources();
        wanted.extend(self.listed_source());
        wanted
    }

    /// The checkpoints the strokes of the session, or of the row's ops once
    /// its origin readers are open, paint from.
    fn stroke_sources(&self) -> BTreeSet<String> {
        let Some(edit) = &self.edit else {
            let mut wanted = BTreeSet::new();
            if self.origin.is_some() {
                wanted.extend(self.overlay_ops().ops.iter().filter_map(|op| match op {
                    job::Op::BrushStroke {
                        source: job::StrokeSource::Checkpoint(id),
                        ..
                    } => Some(id.clone()),
                    _ => None,
                }));
            }
            return wanted;
        };
        edit.stroke_checkpoints()
    }

    /// What [`KeptSource::stamp`] is for `key` now; `None` for a saved id and
    /// for an in-memory row that is gone.
    fn kept_stamp(&self, key: &str) -> Option<u64> {
        let index = checkpoints::held_index(key)?;
        (index < self.held.len()).then(|| held_stamp(&self.held, index))
    }

    /// The kept picture of result `key`, while it is still the one the row
    /// shows.
    fn kept(&self, key: &str) -> Option<&Arc<job::CheckpointSource>> {
        let stamp = self.kept_stamp(key);
        self.kept_sources
            .iter()
            .find(|kept| kept.key == key && kept.stamp == stamp)
            .map(|kept| &kept.source)
    }

    /// Keeps `source` as the picture of `key`, last shown.
    fn keep(&mut self, key: &str, stamp: Option<u64>, source: Arc<job::CheckpointSource>) {
        self.kept_sources.retain(|kept| kept.key != key);
        self.kept_sources.push(KeptSource {
            key: key.to_string(),
            stamp,
            source,
        });
    }

    /// Marks the kept picture of `key`, if any, as the last shown.
    fn touch_kept(&mut self, key: &str) {
        if let Some(at) = self.kept_sources.iter().position(|kept| kept.key == key) {
            let kept = self.kept_sources.remove(at);
            self.kept_sources.push(kept);
        }
    }

    /// Drops the kept pictures of results no longer listed, of in-memory rows
    /// that changed, and of composites that were removed.
    fn prune_kept(&mut self) {
        if self.kept_sources.is_empty() {
            return;
        }
        let listed: BTreeSet<String> = self
            .image_groups()
            .rows
            .into_iter()
            .map(|row| row.key)
            .collect();
        let stamps: Vec<Option<u64>> = self
            .kept_sources
            .iter()
            .map(|kept| self.kept_stamp(&kept.key))
            .collect();
        let mut stamps = stamps.into_iter();
        self.kept_sources.retain(|kept| {
            stamps.next() == Some(kept.stamp)
                && listed.contains(&kept.key)
                && !kept.source.borrowed_file_gone()
        });
    }

    /// The preview of result `key`, while it is still the one the row shows.
    fn result_preview(&self, key: &str) -> Option<&Arc<PreviewPixels>> {
        let stamp = self.kept_stamp(key);
        self.result_previews
            .iter()
            .find(|preview| preview.key == key && preview.stamp == stamp)
            .map(|preview| &preview.pixels)
    }

    fn preview_bytes(&self) -> u64 {
        self.result_previews
            .iter()
            .map(|preview| preview.pixels.rgba.len() as u64)
            .sum()
    }

    /// The listed results' keys in order and the index of the current row:
    /// the chosen result, else the selected checkpoint, else the first.
    fn result_order(&self) -> (Vec<String>, usize) {
        let groups = self.image_groups();
        let keys: Vec<String> = groups.rows.into_iter().map(|row| row.key).collect();
        let current = groups
            .selected
            .or_else(|| self.selected_checkpoint.clone())
            .and_then(|current| keys.iter().position(|key| *key == current))
            .unwrap_or(0);
        (keys, current)
    }

    /// Drops the previews and failures of results no longer listed and of
    /// in-memory rows that changed.
    fn prune_previews(&mut self) {
        if self.result_previews.is_empty() && self.preview_failed.is_empty() {
            return;
        }
        let listed: BTreeSet<String> = self.result_order().0.into_iter().collect();
        let current = |key: &String, stamp: Option<u64>| {
            listed.contains(key) && self.kept_stamp(key) == stamp
        };
        let previews: Vec<bool> = self
            .result_previews
            .iter()
            .map(|preview| current(&preview.key, preview.stamp))
            .collect();
        let failed: Vec<bool> = self
            .preview_failed
            .iter()
            .map(|(key, stamp)| current(key, *stamp))
            .collect();
        let (mut previews, mut failed) = (previews.into_iter(), failed.into_iter());
        self.result_previews
            .retain(|_| previews.next() == Some(true));
        self.preview_failed.retain(|_| failed.next() == Some(true));
    }

    /// Drops the least recently shown picture owning a file that `keep` does
    /// not name; `false` when there is none.
    fn evict_kept(&mut self, keep: &BTreeSet<String>) -> bool {
        let Some(at) = self
            .kept_sources
            .iter()
            .position(|kept| kept.source.owned_bytes() > 0 && !keep.contains(&kept.key))
        else {
            return false;
        };
        self.kept_sources.remove(at);
        true
    }

    /// The composite of in-memory row `key` when it is a finished fuse.
    fn held_fusion(&self, key: &str) -> Option<PathBuf> {
        let entry = self.held.get(checkpoints::held_index(key)?)?;
        fused_of(entry).map(|held| held.composite.clone())
    }

    /// The checkpoint renders strokes are decided against: the session's, or
    /// the row's own with no session.
    fn checkpoint_sources(&self) -> &HashMap<String, Arc<job::CheckpointSource>> {
        self.edit
            .as_ref()
            .map_or(&self.origin_sources, job::EditState::checkpoint_sources)
    }

    /// Whether the selected row is an in-memory entry holding ops.
    fn on_ops_row(&self) -> bool {
        self.selected_checkpoint
            .as_deref()
            .and_then(checkpoints::held_index)
            .and_then(|index| self.held.get(index))
            .is_some_and(|entry| matches!(entry.kind, job::InMemoryKind::Ops { .. }))
    }

    /// Whether strokes are pending over the row's saved ops.
    fn live_modified(&self) -> bool {
        self.edit.as_ref().is_some_and(|edit| edit.op_count() > 0)
    }

    /// The in-memory entries plus, when the session holds strokes, one more
    /// entry for them under the current row: what a save would write.
    fn held_and_live(&self) -> Vec<job::InMemoryCheckpoint> {
        let mut entries = self.held.clone();
        if let Some(edit) = self.edit.as_ref().filter(|edit| edit.op_count() > 0) {
            entries.push(job::InMemoryCheckpoint {
                kind: job::InMemoryKind::Ops {
                    ops: edit.ops().cloned().collect(),
                    created_at: 0,
                },
                parent: self.row_parent(),
            });
        }
        entries
    }

    /// The strokes that paint from checkpoint `key` (a saved id or an unsaved
    /// entry's key): `(strokes, containers)` over the stored checkpoints and
    /// the op entries a save would write, and the strokes of the session.
    fn strokes_using(&self, key: &str) -> ((usize, usize), usize) {
        let entries = self.held_and_live();
        let kept = job::kept_entries(&entries, &self.pending_deletes, self.row_parent().as_ref());
        fn ops_of(entry: &job::InMemoryCheckpoint) -> Option<&[job::Op]> {
            match &entry.kind {
                job::InMemoryKind::Ops { ops, .. } => Some(ops.as_slice()),
                job::InMemoryKind::Fused(_) => None,
            }
        }
        let history = match &self.project {
            GuiProject::Opened(project) => Some(project.history()),
            GuiProject::Unsaved(_) => None,
        };
        let held = self
            .held
            .iter()
            .zip(&kept)
            .filter_map(|(entry, kept)| ops_of(entry).filter(|_| *kept));
        let queued = |id: &str| {
            self.pending_deletes
                .contains(&job::ParentRef::Saved(id.to_string()))
        };
        let stored = history
            .into_iter()
            .flat_map(|h| h.op_groups())
            .filter(|(id, _)| !queued(id))
            .map(|(_, ops)| ops);
        let groups = stored.chain(held);
        let live = entries
            .get(self.held.len())
            .and_then(ops_of)
            .map_or(0, |ops| job::strokes_using_in(key, [ops]).0);
        (job::strokes_using_in(key, groups), live)
    }

    /// Removes the files of every fused in-memory entry a project save would
    /// not write: deleted, not the current row and no written entry's parent.
    fn free_unneeded_held(&self) {
        let entries = self.held_and_live();
        let kept = job::kept_entries(&entries, &self.pending_deletes, self.row_parent().as_ref());
        for (entry, kept) in self.held.iter().zip(kept) {
            if let (false, job::InMemoryKind::Fused(held)) = (kept, &entry.kind) {
                remove_hold_dir_of(&held.composite);
            }
        }
    }

    /// Plane-cache directories kept per tab: the current row's and the last
    /// three viewed.
    const VIEWED_PLANES: usize = 4;

    /// Records that saved checkpoint `id`'s planes sit in the plane cache and
    /// removes the oldest viewed ones past [`Self::VIEWED_PLANES`].
    fn note_viewed(&mut self, scratch_root: &Path, id: &str) {
        self.viewed.retain(|viewed| viewed != id);
        self.viewed.push(id.to_string());
        while self.viewed.len() > Self::VIEWED_PLANES {
            let oldest = self.viewed.remove(0);
            self.remove_cached_planes(scratch_root, &oldest);
        }
    }

    /// Removes saved checkpoint `id`'s cached planes unless they are the
    /// current row's.
    fn remove_cached_planes(&mut self, scratch_root: &Path, id: &str) {
        if self.plane_key().as_deref() == Some(id) {
            return;
        }
        self.viewed.retain(|viewed| viewed != id);
        if let GuiProject::Opened(project) = &self.project {
            let _ = std::fs::remove_dir_all(job::checkpoint_plane_dir(
                scratch_root,
                project.path(),
                id,
            ));
        }
    }

    /// Whether a project save has anything to write: an in-memory
    /// checkpoint, a pending delete or a modified live.
    fn has_unsaved_write(&self) -> bool {
        !self.held.is_empty() || !self.pending_deletes.is_empty() || self.live_modified()
    }

    /// Permutes `frames` and `excluded` together by `order` (each entry the
    /// original index now at that position) -- what a manual drag and a sort
    /// both apply, so an exclusion stays attached to the frame it was set on
    /// rather than to a position. `selected` follows the same frame to its
    /// new position.
    fn reorder(&mut self, order: &[usize]) {
        let old_frames = std::mem::take(&mut self.frames);
        let old_excluded = std::mem::take(&mut self.excluded);
        self.frames = order.iter().map(|&i| old_frames[i].clone()).collect();
        self.kept_frames = None;
        self.excluded = order
            .iter()
            .map(|&i| old_excluded.get(i).copied().unwrap_or(false))
            .collect();
        self.selected = order
            .iter()
            .position(|&i| i == self.selected)
            .unwrap_or(self.selected);
    }

    /// The selected frame's path -- `None` only for an empty frame list.
    fn selected_frame(&self) -> Option<&PathBuf> {
        self.frames.get(self.selected)
    }
}

/// The tab strip's plain-Rust view of one tab -- the generated
/// `ProjectTabView` Slint struct's twin with no Slint type in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTabRow {
    pub title: String,
    pub unsaved: bool,
    pub selected: bool,
    /// `""` idle, `"play"` running/paused/cancelling, `"ellipsis"` waiting
    /// -- which strip icon, if any, draws over this tab's own row.
    pub run_mark_icon: String,
    /// Whether pressing `Fuse stack` on this tab right now would enqueue it
    /// rather than start it.
    pub would_queue: bool,
    /// `""` for a project tab, `"camera"` for the Live stack tab.
    pub leading_icon: String,
    /// The Live stack tab's `n / N`; empty without a run to count.
    pub badge: String,
    /// The run behind `badge` is running or paused.
    pub badge_live: bool,
}

/// The rail's plain-Rust view of one `Recent` row -- [`AppController::recent_rows`]'s
/// return type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentRow {
    pub name: String,
    pub folder: String,
    pub date_text: String,
}

/// What a chrome key press means -- [`AppController::chrome_key`]'s return
/// type. The picker and save variants need `crate::bridge`'s event-loop
/// thread, since a dialog cannot run inside the controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeKey {
    /// Not a chrome key press -- falls through to [`AppController::key`].
    None,
    /// Already performed; nothing left for the bridge to do.
    Consumed,
    /// An open refusal was closed; the bridge repaints and opens no picker.
    RefusalDismissed,
    NewProject,
    OpenProject,
    /// Save the active tab's held checkpoints.
    SaveProject,
}

/// The press a fuse question interrupted -- what its answers start again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FuseEntry {
    Fuse,
    Retry,
    RunAgain,
}

/// The close question's copy -- [`AppController::pending_close`]'s and
/// [`AppController::pending_quit_copy`]'s return type. A single-tab close
/// and a whole-window quit share one dialog, so the wording each proposes
/// -- including its title and footer labels -- travels with the copy
/// instead of living in `.slint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseGuardCopy {
    pub title: String,
    /// The line under the title naming the tab, or the window for a quit.
    pub context: String,
    pub body: String,
    /// Where the secondary answer writes.
    pub info: String,
    pub secondary_label: String,
    pub confirm_label: String,
}

/// What a count's worker has reached.
enum AnalyticsSnapshot {
    /// The counts after a finished tile.
    Partial(Vec<u32>),
    /// The finished count, or its error text.
    Done(Result<SharpAreas, String>),
}

/// Logs the end of a count's thread on every path out of it.
struct CountEnd(u64);

impl Drop for CountEnd {
    fn drop(&mut self) {
        tracing::debug!(generation = self.0, "sharp-areas count ended");
    }
}

/// The latest snapshot and the generation it belongs to, parked for settle;
/// a newer snapshot replaces an unsettled one.
type AnalyticsOutcome = Arc<Mutex<Option<(u64, AnalyticsSnapshot)>>>;

/// The Analytics overlay's open flag, rows and the count in flight.
#[derive(Default)]
struct AnalyticsState {
    open: bool,
    view: AnalyticsView,
    /// Bumped whenever a count starts or is abandoned; a parked result of an
    /// older generation is dropped.
    generation: u64,
    /// The tab being counted, and the frames it was counted over.
    tab: Option<u64>,
    frames: Vec<PathBuf>,
    /// Whether the count in flight reads through the tab's editor session
    /// instead of opening the frames itself.
    sharing: bool,
    control: Option<Arc<job::JobControl>>,
    outcome: AnalyticsOutcome,
    worker: Option<std::thread::JoinHandle<()>>,
    /// Cloned into every count's thread for as long as it runs, so the
    /// strong count says whether one still does.
    running: Arc<()>,
    /// An exact pane read is queued or running; the count waits for it.
    exact_read_pending: bool,
    /// Finished counts by tab id, with the frames they were counted over.
    cache: HashMap<u64, (Vec<PathBuf>, SharpAreas)>,
}

/// Which functions have a chip on the editor bar and the search over them.
#[derive(Debug, Clone, PartialEq)]
struct FunctionBarState {
    /// The pinned functions, in registry order.
    pinned: Vec<FunctionId>,
    /// The unpinned function opened from the search; not saved.
    temporary: Option<FunctionId>,
    search_open: bool,
    search_query: String,
    /// The position in the filtered list the keyboard selection is on; none
    /// until an arrow key moves it.
    search_highlight: Option<usize>,
    /// How many functions the bar holds before the search appears.
    capacity: usize,
}

impl Default for FunctionBarState {
    fn default() -> Self {
        Self {
            pinned: FunctionId::ALL.to_vec(),
            temporary: None,
            search_open: false,
            search_query: String::new(),
            search_highlight: None,
            capacity: function_bar::PIN_LIMIT,
        }
    }
}

/// The shell's state, carried `Send + Sync` so a worker thread inherits the
/// seam rather than re-cutting it.
#[derive(Default)]
struct ShellState {
    function_bar: FunctionBarState,
    mode: ShellMode,
    dock_tab: DockTab,
    checkpoints_scroll_y: f32,
    checkpoints_viewport_height: f32,
    checkpoints_scrollbar_drag: Option<f32>,
    maximized: bool,
    input: InputState,
    /// The editor toolbar's own brush state -- shared by every tab, so a
    /// stroke started in one editor session and finished after switching
    /// tabs is unreachable (`Paint`'s drag reads the active tab only).
    brush: BrushState,
    /// Every open project tab. Each tab owns its own image and viewport, so
    /// switching tabs keeps each tab's own zoom.
    projects: Vec<ProjectTab>,
    /// The selected tab; `None` means "+" is selected -- no project active,
    /// the empty state shown. Always `None` while `projects` is empty.
    active: Option<usize>,
    /// The Live stack tab, drawn after the last project tab.
    live_stack: Option<LiveStack>,
    /// Whether the Live stack tab is selected; `active` is `None` meanwhile.
    live_stack_selected: bool,
    /// Both panes' current geometry, pushed by `set_pane_geometry`
    /// (`crates/ui/ui/shell/canvas.slint`'s five `out` properties, read once by
    /// `src/main.rs` at startup and again on every `canvas-resized`).
    panes: Option<(PaneRect, PaneRect)>,
    /// Last valid rect for each side, including a side whose window is
    /// detached and therefore does not report main-window resize callbacks.
    frame_pane: Option<PaneRect>,
    composite_pane: Option<PaneRect>,
    /// The one pane outside the main window, if any.
    detached: Option<PaneSource>,
    /// A grouping question raised by [`AppController::open_paths`], and the
    /// [`Proposal`] behind it -- both cleared by
    /// [`AppController::answer_question`] or
    /// [`AppController::cancel_question`], which is what makes "asked once"
    /// a property of the state machine rather than of the dialog.
    pending: Option<(GroupingQuestion, Proposal)>,
    /// A fingerprint mismatch raised by [`AppController::open_paths`],
    /// blocking until [`AppController::open_anyway`] or
    /// [`AppController::cancel_mismatch`] -- no tab exists for it while
    /// this is `Some`.
    pending_mismatch: Option<PendingOpen>,
    /// The most recent refusal's already-rendered message, if any.
    last_refusal: Option<String>,
    /// The most recent refusal's title and the action its dialog offers.
    refusal: Option<Refusal>,
    /// Whether the refusal dialog is open -- raised by
    /// [`AppController::refuse_message`], cleared by
    /// [`AppController::dismiss_refusal`].
    refusal_open: bool,
    /// A missing-sources notice: which tab it's about, its counted sentence
    /// and file name -- set by [`AppController::accept`] when an opened
    /// project's sources are missing and no mismatch was just accepted.
    /// Cleared by [`AppController::close_sources_notice`].
    sources_notice: Option<SourcesNotice>,
    /// The tab strip's scroll offset in pixels, always within
    /// [`clamp_tab_scroll`]'s range for the current tabs and viewport.
    tab_scroll_x: f32,
    /// The tabs-region's width --
    /// [`AppController::set_tab_region_width`].
    tab_region_width: f32,
    /// The settings modal's visibility -- the only consumer of
    /// `--settings-section`. No `ShellEvent` variant needed:
    /// nothing else in the crate observes it, so `bridge.rs` reads the
    /// return value back directly rather than round-tripping the sink.
    settings_open: bool,
    /// The nav-rail section the modal shows, defaulting to the only one
    /// with content.
    settings_section: SettingsSection,
    diagnostics: DiagnosticsState,
    /// When the most recent close request was acted on --
    /// [`AppController::close_project_at`]'s debounce.
    last_close: Option<Instant>,
    /// The settings panel's scroll offset in pixels, always within
    /// [`settings_panel::clamp_panel_scroll`]'s range for the panel's
    /// current content and viewport.
    settings_scroll_y: f32,
    /// The settings panel's viewport height -- `FFSettingsPanel`'s own
    /// measured height, pushed on install and on every resize.
    settings_viewport_height: f32,
    /// Where a live scrollbar-thumb drag grabbed it, as an offset from the
    /// thumb's own top edge -- `None` when the pointer is up, or when it
    /// went down on the bare track (a jump, not a drag). Kept separate
    /// from `input_map`'s own `DragState`: this drag has no bindable
    /// action, no modifiers and no canvas gesture to route through.
    scrollbar_drag: Option<f32>,
    /// The `Images` panel's own scroll offset and viewport height --
    /// [`AppController::settings_scrollbar_thumb`]'s twin, kept separate
    /// since the two panels are never both the visible dock tab at once but
    /// each remembers its own scroll position across a tab switch.
    images_scroll_y: f32,
    images_viewport_height: f32,
    images_scrollbar_drag: Option<f32>,
    /// The grab offset within the thumb of a scrollbar whose scroll offset
    /// lives in the view's `Flickable`, which also takes the wheel: the
    /// Input map's or the Live stack Settings panel's.
    flickable_scrollbar_drag: Option<f32>,
    /// A frame-set-changing action waiting on its warning's `Cancel`/confirm
    /// -- raised only once the active tab already carries a checkpoint,
    /// cleared by [`AppController::confirm_frame_change`] or
    /// [`AppController::cancel_frame_change`].
    pending_frame_change: Option<PendingFrameChange>,
    /// Whether the `Images` panel's sort menu is open -- the same
    /// externally-driven convention `tab.menu_open` uses for a settings row.
    images_sort_menu_open: bool,
    /// A live filename/image drag, if any: which row it started on and the raw
    /// row-local `y` it reported at press time -- later `y` values
    /// minus this one, in whole [`images::ROW_HEIGHT`] steps, is how far
    /// the row has moved.
    drag_row: Option<DragRow>,
    /// Whether the projects overlay is open.
    overlay_open: bool,
    /// Whether the step calculator overlay is open.
    calculator_open: bool,
    calculator: Calculator,
    analytics: AnalyticsState,
    /// The overlay was opened while a load ran, so that load's arrival
    /// leaves it open. Cleared whenever the overlay closes.
    overlay_survives_load: bool,
    /// The tab, by id, whose close waits on the "save first?" answer --
    /// raised by [`AppController::request_close`] only when closing that tab
    /// loses something ([`ProjectTab::loses_on_close`]).
    pending_close: Option<u64>,
    /// Whether a window quit waits on the "quit without saving?" answer --
    /// raised by [`AppController::window_close`] only when some tab would
    /// lose work ([`ProjectTab::quit_loses_work`]). Mutually exclusive with
    /// `pending_close`: each is a no-op while the other question is open.
    pending_quit: bool,
    /// Whether a window quit waits on the answer to stop a moving rail; asked
    /// ahead of `pending_quit`.
    pending_rail_close: bool,
    /// Whether a running capture waits on the answer to stop it.
    pending_series_stop: bool,
    /// Whether closing the Live stack tab waits on the answer to stop its
    /// capture.
    pending_live_close: bool,
    /// Whether closing the running connection test waits on the answer to
    /// stop it.
    pending_test_close: bool,
    /// The tab, by id, and the press a fuse waits on while the "save your
    /// edits first?" answer is open -- raised only when that tab's live holds
    /// ops.
    pending_fuse: Option<(u64, FuseEntry)>,
    /// The tab, by id, and the row key a click on a checkpoint waits to
    /// restore while the "save this state first?" answer is open -- raised
    /// only when that tab's live holds ops.
    pending_restore: Option<(u64, String)>,
    /// The tab, by id, and the row key whose delete waits on the quiet
    /// "Delete this checkpoint?" answer.
    pending_checkpoint_delete: Option<(u64, String)>,
    /// Every `Not a project` card -- a path with no open project behind it
    /// at all, cleared the moment that same path opens successfully. A
    /// failed, cancelled or sources-missing run instead lives on its own
    /// tab ([`ProjectTab::failure`]), since it always has an open project
    /// behind it.
    failures: Vec<FailureCard>,
    /// The gallery's own scroll offset and viewport height --
    /// [`ShellState::images_scroll_y`]'s twin.
    gallery_scroll_y: f32,
    gallery_viewport_height: f32,
    /// The gallery's measured content width -- what [`overlay::columns`]
    /// lays the grid out against.
    gallery_width: f32,
    gallery_scrollbar_drag: Option<f32>,
    /// The `Recent` list, most recent first -- loaded once at startup
    /// ([`AppController::install_recent`]) and appended to by every
    /// successful open. `None` config dir (its own resolution failed) means
    /// entries are tracked in memory for the session but never persisted.
    recent: Vec<recent::RecentEntry>,
    /// The directory every table's save writes `settings.toml` into,
    /// installed once at startup for every table alongside `[recent]`.
    config_dir: Option<PathBuf>,
    /// The active tab's planes changed underneath the open renderer cell --
    /// a background run settling on it or a close renumbering the tabs --
    /// so the next [`AppController::canvas_feed`] reloads even though the
    /// owner index still compares equal.
    canvas_dirty: bool,
    /// The in-flight background load, if any.
    load: LoadSlot,
    render: RenderSlot,
    thumbnails: ThumbnailSlot,
    edits: EditSlot,
    sources: SourceSlot,
    origin: OriginSlot,
    /// The open export modal, if any -- [`AppController::checkpoint_export_requested`].
    export_dialog: Option<ExportDialog>,
    /// The last confirmed export format and settings, which the next modal
    /// opens on.
    export_choice: ExportChoice,
    /// The in-flight export write, if any.
    export: ExportSlot,
    /// The in-flight additive import scan, if any.
    import: ImportSlot,
    /// The in-flight `Find frames…` verification, if any.
    locate: LocateSlot,
    /// The running and queued saves, and what follows the last one.
    save: SaveSlot,
    /// Background compactions of projects whose tab closed, shared with the
    /// load worker that waits for them before it reads a project.
    compactions: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
    /// The `Composite` pane's rainbow overlay -- window-wide (see
    /// [`OverlayState`]).
    overlay: OverlayState,
}

/// The one save worker allowed at a time, the saves waiting behind it and
/// the step that follows the last of them.
#[derive(Default)]
struct SaveSlot {
    running: Option<RunningSave>,
    /// Tabs (by id) to save next, each with its target, in order.
    queue: VecDeque<(u64, PathBuf)>,
    then: AfterSave,
    /// The running worker's result, parked until
    /// [`AppController::settle_save`] applies it.
    outcome: Arc<Mutex<Option<SaveResult>>>,
}

/// A save worker's result: the written project, opened, with the id written
/// per kept entry -- or why it could not be written.
type SaveResult = Result<job::SavedProject, String>;

/// A save on its worker: the tab it belongs to, where it writes and the
/// current row the write keeps stored.
struct RunningSave {
    tab_id: u64,
    target: PathBuf,
    keep: Option<job::ParentRef>,
    worker: Option<std::thread::JoinHandle<()>>,
}

/// What happens once every queued save has written.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum AfterSave {
    #[default]
    Nothing,
    /// Close the tab with this id.
    CloseTab(u64),
    Quit,
}

/// How [`AppController::begin_save`] ended.
enum SaveStart {
    Started,
    /// The tab is gone or has nothing to write.
    Skipped,
    /// The tab's unsaved edits could not be kept; the failure is reported.
    Failed,
}

/// One load's worker result, parked here until
/// [`AppController::settle_open`] resolves it -- the way a completed fuse
/// run's own result is (`JobSlot`, below), minus the cancellation control a
/// fuse run needs: a load either finishes or fails.
#[derive(Default)]
struct LoadSlot {
    in_flight: bool,
    outcome: Arc<Mutex<Option<LoadResult>>>,
}

/// [`AppController::open_paths`]'s worker outcome, plus the thumbnail it
/// decoded for each opened project (in [`Opened::projects`] order, empty for
/// a [`OpenOutcome::Question`]/[`OpenOutcome::Refused`]) -- decoded on the
/// worker thread so [`AppController::settle_open`] never reads a frame's
/// pixels on the event-loop thread.
struct LoadResult {
    outcome: OpenOutcome,
    thumbnails: Vec<Preloaded>,
}

/// One project's thumbnail, frame metadata and first-frame geometry
/// (`entry::tab_geometry`), read on a load worker.
type Preloaded = (
    Option<Arc<overlay::Thumbnail>>,
    HashMap<PathBuf, images::FrameMeta>,
    Option<(u32, u32, u32)>,
);

/// Decodes one thumbnail and reads the frame metadata and first-frame
/// geometry per opened project, each project on its own thread, returned in
/// project order -- what [`AppController::open_paths`] and
/// [`AppController::answer_question`] both run on their own worker thread.
/// A capture time the open already read is not read again.
fn decode_thumbnails(opened: &mut Opened) -> Vec<Preloaded> {
    let times = &opened.capture_times;
    // ponytail: one thread per project; bound it by `available_parallelism`
    // if a folder of very many stacks makes that bite.
    std::thread::scope(|scope| {
        let workers: Vec<_> = opened
            .projects
            .iter_mut()
            .map(|project| {
                scope.spawn(move || {
                    let frames = entry::project_frames(project);
                    let thumbnail = overlay::render_thumbnail(project, &frames).map(Arc::new);
                    let meta = images::read_metadata_with_times(&frames, times);
                    (thumbnail, meta, entry::tab_geometry(project))
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("a project's preload did not panic"))
            .collect()
    })
}

/// Joins every pending compaction, holding the list while it waits so a
/// second caller waits behind the first.
fn join_compactions(compactions: &Mutex<Vec<std::thread::JoinHandle<()>>>) {
    let mut pending = compactions
        .lock()
        .expect("no thread panicked while holding the compactions");
    for handle in pending.drain(..) {
        let _ = handle.join();
    }
}

/// One additive import's worker result, parked here until
/// [`AppController::settle_import`] resolves it -- [`LoadSlot`]'s twin for
/// [`AppController::add_frames`] rather than a fresh open.
#[derive(Default)]
struct ImportSlot {
    in_flight: bool,
    outcome: Arc<Mutex<Option<ImportScan>>>,
}

/// [`AppController::add_frames`]'s worker outcome: the tab it scanned, that
/// tab's frame list as of the scan's start, the resolved import and the
/// metadata of every incoming frame.
struct ImportScan {
    tab_id: u64,
    frames: Vec<PathBuf>,
    add: Vec<PathBuf>,
    replace: Vec<(usize, PathBuf)>,
    meta: HashMap<PathBuf, images::FrameMeta>,
}

/// One `Find frames…` verification's own in-flight slot -- [`ImportSlot`]'s
/// twin for [`AppController::locate_frames`]: every content hash it runs
/// happens on this worker, never the event loop.
#[derive(Default)]
struct LocateSlot {
    in_flight: bool,
    outcome: Arc<Mutex<Option<LocateScan>>>,
}

/// [`AppController::locate_frames`]'s worker outcome: what it verified
/// against, the folder it verified, what `entry::verify_folder` found and,
/// for a tab's verified folder, the metadata of its frames.
struct LocateScan {
    target: entry::LocateTarget,
    folder: PathBuf,
    result: Result<Vec<PathBuf>, entry::LocateRefused>,
    meta: HashMap<PathBuf, images::FrameMeta>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct DragRow {
    from: usize,
    press_y: f32,
    /// The grip's own `mouse_y` as of the most recent `Move` -- `press_y`
    /// until the first one arrives.
    current_y: f32,
    /// Remains true after the first movement so capture survives an origin
    /// return until the gesture releases.
    capture_active: bool,
}

/// An import's resolved shape, staged for [`AppController::apply_add_frames`]:
/// `add` are new, non-conflicting frames to append; `replace` is each
/// conflicting existing frame's own position in the tab's frame list, paired
/// with its incoming replacement.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ImportPlan {
    add: Vec<PathBuf>,
    replace: Vec<(usize, PathBuf)>,
}

impl ImportPlan {
    fn is_empty(&self) -> bool {
        self.add.is_empty() && self.replace.is_empty()
    }

    /// Drops every `replace` entry whose incoming path is already the frame
    /// at that position -- re-accepting a replacement with the very file
    /// already there changes nothing.
    fn without_same_path_replacements(mut self, existing: &[PathBuf]) -> Self {
        self.replace
            .retain(|(position, path)| existing.get(*position) != Some(path));
        self
    }
}

/// [`ShellState::pending_frame_change`]'s payload: which action is waiting,
/// and what it still needs applied once confirmed.
#[derive(Debug, Clone, PartialEq)]
enum PendingFrameChange {
    Add(ImportPlan),
    /// An import whose scan found conflicts -- the duplicate question, shown
    /// regardless of the tab's own checkpoint count.
    Duplicates(ImportPlan),
    Move {
        from: usize,
        to: usize,
    },
    Sort(crate::images::FrameSort),
    Remove(usize),
}

impl PendingFrameChange {
    fn kind(&self) -> crate::images::FrameSetChangeKind {
        match self {
            PendingFrameChange::Add(_) | PendingFrameChange::Duplicates(_) => {
                crate::images::FrameSetChangeKind::Add
            }
            PendingFrameChange::Move { .. } => crate::images::FrameSetChangeKind::Move,
            PendingFrameChange::Sort(order) => crate::images::FrameSetChangeKind::Sort(*order),
            PendingFrameChange::Remove(_) => crate::images::FrameSetChangeKind::Remove,
        }
    }
}

impl ShellState {
    fn active(&self) -> Option<&ProjectTab> {
        self.active.and_then(|i| self.projects.get(i))
    }

    fn active_mut(&mut self) -> Option<&mut ProjectTab> {
        self.active.and_then(move |i| self.projects.get_mut(i))
    }
}

/// Whether `(x, y)` falls within `pane`'s rect.
/// A short, stable digest of a path -- what keeps two different tabs that
/// happen to propose the same group name from fighting over one staging
/// directory. Not cryptographic: only uniqueness across concurrent runs on
/// this machine matters here.
pub(crate) fn path_digest(path: &std::path::Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hasher);
    hasher.finish()
}

fn pane_contains(pane: PaneRect, x: f32, y: f32) -> bool {
    x >= pane.x && x <= pane.x + pane.width && y >= pane.y && y <= pane.y + pane.height
}

fn valid_pane(pane: PaneRect) -> bool {
    pane.x.is_finite()
        && pane.y.is_finite()
        && pane.width.is_finite()
        && pane.height.is_finite()
        && pane.width > 0.0
        && pane.height > 0.0
}

/// The extent of `tab`'s newest composite/Z-Map -- its newest held
/// checkpoint's, else its opened project's; `None` before any fuse.
fn fused_image_size(tab: &ProjectTab) -> Option<ImageSize> {
    match (tab.held.iter().rev().find_map(fused_of), &tab.project) {
        (Some(held), _) => Some(ImageSize {
            width: held.width,
            height: held.height,
        }),
        (None, GuiProject::Opened(project)) => Some(ImageSize {
            width: project.manifest().composite.width,
            height: project.manifest().composite.height,
        }),
        (None, GuiProject::Unsaved(_)) => None,
    }
}

/// `tab`'s own image size for every viewport computation: the newest
/// composite's extent once it has one ([`fused_image_size`]), else the raw
/// frame's -- so both panes and every zoom/pan/fit computation share one
/// size once a tab is fused.
fn display_image(tab: &ProjectTab) -> Option<ImageSize> {
    fused_image_size(tab).or(tab.image)
}

/// The folders under the scratch root that hold per-process stores.
const SCRATCH_STORES: [&str; 3] = ["developed", "views", "live"];

/// The extent of a live preview's planes.
fn preview_image(planes: &LivePlanes) -> ImageSize {
    ImageSize {
        width: planes.width,
        height: planes.height,
    }
}

/// The device budget as this session has learned it. Reads settled state
/// only: it never opens an adapter.
fn device_state() -> DeviceState {
    match focusforge_gpu::harness::settled_backend() {
        None => DeviceState::NotProbed,
        Some(Ok(backend)) => DeviceState::Ready(backend.probed_budget().bytes()),
        Some(Err(_)) => DeviceState::NoAdapter,
    }
}

/// A one-sided margin so a scrolled cursor never sits flush against the
/// field's own edge, capped at half the visible width for a very narrow
/// field.
fn field_scroll_margin(viewport_width: f32) -> f32 {
    4.0_f32.min(viewport_width / 2.0).max(0.0)
}

/// The horizontal scroll offset that keeps a cursor at `cursor_x` (measured
/// from the field's unscrolled left edge) inside `[0, viewport_width]`,
/// shifting `current_offset` by the least amount needed. The offset is never
/// positive: the text does not move right of its origin.
fn clamp_field_scroll(cursor_x: f32, current_offset: f32, viewport_width: f32) -> f32 {
    let margin = field_scroll_margin(viewport_width);
    if cursor_x + current_offset < margin {
        (margin - cursor_x).min(0.0)
    } else if cursor_x + current_offset > viewport_width - margin {
        viewport_width - margin - cursor_x
    } else {
        current_offset
    }
}

/// The scroll offset that draws a scrollbar thumb's top at `thumb_top`,
/// clamped to `[0, content_height - viewport_height]`.
fn flickable_scroll_offset(thumb_top: f32, content_height: f32, viewport_height: f32) -> f32 {
    let viewport_height = viewport_height.max(1.0);
    (thumb_top * content_height / viewport_height)
        .clamp(0.0, (content_height - viewport_height).max(0.0))
}

/// Opens a URL in the system browser.
type UrlOpener = Arc<dyn Fn(&str) + Send + Sync>;

/// Opens a folder in the system file manager.
type FolderOpener = Arc<dyn Fn(&Path) + Send + Sync>;

/// Builds the release source for one Check now request.
pub type ReleaseSourceFactory = Arc<dyn Fn() -> Box<dyn job::ReleaseSource + Send> + Send + Sync>;

/// What the last Check now request found.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Newer {
        version: String,
        url: String,
    },
    Failed(String),
}

/// A sink that may be installed after the workers holding it started.
type SharedSink = Arc<Mutex<Option<Arc<dyn Fn(ShellEvent) + Send + Sync>>>>;

/// What a worker runs once it has parked its result: sends `event` on the
/// sink installed by the time it runs, which may be set after the worker
/// started.
fn completion_wake(shared: &SharedSink, event: ShellEvent) -> impl Fn() + Send + 'static {
    let shared = Arc::clone(shared);
    move || {
        let sink = shared
            .lock()
            .expect("no thread panicked while holding the wake sink")
            .clone();
        if let Some(sink) = sink {
            sink(event.clone());
        }
    }
}

/// The settings panel's placed rows and their content height.
type SettingsRows = Arc<(Vec<settings_panel::SettingsRow>, f32)>;

/// A rail motion the no-travel warning can hold back.
#[derive(Debug, Clone, Copy)]
enum HeldMove {
    /// A jog or go-to of the jog bar.
    Bar(JogMotion),
    /// A sweep for the capture range.
    Search {
        from_nm: i64,
        to_nm: i64,
        step_nm: i64,
    },
    /// Start capture.
    Capture,
    /// Resume of a paused, stopped or failed capture.
    Resume,
}

/// The plain-Rust controller every Slint callback in the crate forwards to.
/// No method signature here names a Slint type.
#[derive(Default)]
pub struct AppController {
    state: ShellState,
    /// The Live stack tab's rig over the configuration folder the
    /// controller was built with.
    rig: RigSession,
    /// The last capture sent to the rig.
    capture_request: Option<CaptureRequest>,
    /// The unfinished run the next held Resume continues.
    resume_run: Option<UnfinishedRun>,
    /// Resume found several unfinished runs and asks which one.
    resume_list_open: bool,
    /// The run the list has picked; the newest while `None`.
    resume_list_pick: Option<PathBuf>,
    /// The Live stack tab's panes changed and the window has not shown it.
    live_preview_changed: bool,
    /// The one notice this run's refused drop-folder files share.
    rejection_notice: RejectionNotice,
    rig_menu_open: bool,
    /// The jog bar's Set | Go to list is open.
    jog_mode_menu_open: bool,
    /// The move held while the no-travel warning waits for an answer.
    pending_move: Option<HeldMove>,
    /// The no-travel warning is switched off for this session; never saved.
    move_warning_off: bool,
    /// The Rig settings overlay's open menu: `backend`, `profile`, `trigger`
    /// or `frames`.
    rig_settings_menu: Option<String>,
    /// Whether Delete in the Rig settings overlay waits for confirmation.
    rig_delete_asked: bool,
    /// An `Arc`, not a `Box`, so [`Self::start_bundle_write`]'s thread can
    /// hold its own clone and call it once the write is done.
    sink: Option<Arc<dyn Fn(ShellEvent) + Send + Sync>>,
    /// The sink as workers see it: shared with every wake closure, so a
    /// worker spawned before [`Self::set_sink`] still wakes the sink set later.
    wake_sink: SharedSink,
    /// Starts the native window move. Called synchronously from the pointer
    /// press, never through the sink: macOS reads the current event, which is
    /// the mouse-down only while the press is still being dispatched.
    native_drag: Option<Arc<dyn Fn(WindowTarget) + Send + Sync>>,
    url_opener: Option<UrlOpener>,
    folder_opener: Option<FolderOpener>,
    /// The scroll-independent part of the last settings panel build: its
    /// placed rows and their content height. Cleared by every event whose
    /// push rebuilds those rows.
    settings_rows: Mutex<Option<SettingsRows>>,
    release_source: Option<ReleaseSourceFactory>,
    updates: UpdateSettings,
    updates_save_error: Option<String>,
    update_status: UpdateStatus,
    job: JobSlot,
    /// Test-only override for the window's scratch root: unset, a run's
    /// ledger, staging, held checkpoints and plane cache live under the
    /// per-user data directory ([`AppController::scratch_root`]); set, they
    /// live under whatever directory the test handed in, so a test run never
    /// depends on -- or collides with -- a shared directory.
    scratch_root_for_test: Option<PathBuf>,
    /// Test-only answer to the free-space query that precedes a developed-frame
    /// store; unset, the operating system answers.
    free_space_probe_for_test: Option<job::FreeSpaceProbe>,
    /// Test-only override for the resident display tiles' edge, applied to
    /// every edit session opened afterwards.
    resident_tile_size_for_test: Option<u32>,
    /// Every user-facing event since the window opened, with the toast queue
    /// and read state.
    notifications: Notifications,
    /// The last id handed to a [`ProjectTab`] -- incremented before each
    /// use, so ids start at 1 and no two tabs ever share one.
    next_tab_id: u64,
    /// The generation of the newest checkpoint creation on a tab in view.
    checkpoint_generation: u64,
    /// The newest generation [`Self::take_checkpoint_flash`] handed out.
    checkpoint_flash_played: u64,
    /// The run (counted from 1 over this controller's lifetime) held in its
    /// fuse stage for the given running time.
    slow_run: Option<(usize, Duration)>,
    /// Runs started so far, counted after the budget refusal.
    runs_started: usize,
    /// Test-only hold the next runs wait at while aligning.
    align_hold_for_test: Option<Arc<job::AlignHold>>,
    /// Test-only count of fuse units after which a run holds.
    fuse_hold_for_test: Option<usize>,
    /// The colours the stage view paints sharpness with.
    heat_ramp: job::HeatRamp,
    /// What the last run left in the pane until its composite is drawn.
    landing: Option<Landing>,
    /// A literal toolbar/bottom-bar view that [`AppController::job_view`]
    /// returns in place of the active run's, until the next run starts.
    toolbar_preview: Option<JobView>,
    /// What [`AppController::job_view_if_changed`] last built a view from.
    job_view_key: Option<JobViewKey>,
    /// How long every folder or project load waits before it reads anything.
    open_hold: Duration,
    /// How long every Analytics count waits before it reads anything.
    analytics_hold: Duration,
    /// The tile size of every Analytics count; the default when `None`.
    analytics_tile_size: Option<u32>,
    /// How long every Analytics count waits after each finished tile.
    analytics_tile_pause: Duration,
    /// Whether a loaded stack's count starts in the background.
    analytics_background: bool,
    /// The Performance tab's settings, read by every run this controller
    /// starts. A controller from [`AppController::new`] has GPU processing
    /// off, so a headless test never probes an adapter; the window installs
    /// the loaded value ([`Self::install_performance`]).
    performance: PerformanceSettings,
    appearance: AppearanceSettings,
    appearance_save_error: Option<String>,
    /// Owns the persistent source decoder. It is created with the controller
    /// and never runs on the window thread.
    previews: Option<PreviewWorker>,
    preview_requests: Vec<PreviewRequest>,
    /// The visible rows then the prefetched rows, cached or not, as of the
    /// last refresh.
    preview_window: Vec<PreviewRequest>,
    /// How many leading entries of `preview_window` are visible rows.
    preview_visible: usize,
    /// The work a settled open still owes the window; see
    /// [`Self::opening_pending`].
    opening: Option<Opening>,
    /// When each cached or requested thumbnail was last in the window, in
    /// refreshes; the least recent is evicted first.
    preview_shown: HashMap<PreviewRequest, u64>,
    preview_refreshes: u64,
    preview_budget_bytes: u64,
    preview_cache: HashMap<PreviewRequest, Arc<PreviewPixels>>,
    preview_cache_bytes: u64,
    preview_failures: HashMap<PreviewRequest, String>,
    /// Makes the listed results' previews, one at a time; present once the
    /// screen's long edge is known.
    result_worker: Option<PreviewWorker>,
    screen_long_edge: Option<u32>,
    /// The preview the worker was asked for and the stamp it is made for.
    result_preview_next: Option<(PreviewRequest, Option<u64>)>,
    /// Tab, listed keys, current row and memory limit as of the last
    /// refusal for want of memory; the queue stays stopped until one changes.
    result_preview_bound: Option<(u64, Vec<String>, usize, Option<u64>)>,
    result_hold_for_test: bool,
    published_preview_bytes: AtomicU64,
    peak_published_preview_bytes: AtomicU64,
    /// What each Performance cap row shows beyond the stored cap: refused
    /// text, the limit line, a unit picked with no number. The cap in
    /// `performance` stays as it was.
    host_notes: CapNotes,
    vram_notes: CapNotes,
    /// A cap row's unit list is open; at most one is.
    host_unit_open: bool,
    vram_unit_open: bool,
    /// The VRAM cap was edited after this session's device budget settled,
    /// so the edit applies from the next launch.
    vram_pending: bool,
    /// [`Self::fusion_backend`]'s line from the newest run that settled.
    last_backend_line: Option<String>,
    /// How far each Performance cap field's entry is scrolled, kept by
    /// [`Self::host_memory_cap_cursor_moved`] and [`Self::vram_cap_cursor_moved`].
    host_cap_scroll_x: f32,
    vram_cap_scroll_x: f32,
    /// Cap number typed since the last commit; see [`Self::commit_cap_drafts`].
    host_cap_draft: Option<String>,
    vram_cap_draft: Option<String>,
    /// The Storage tab's newest clear result: its status line and tone.
    storage_result: Option<(String, StorageTone)>,
    /// The blend kernel on the display device, handed to every edit session
    /// while the device is attached.
    blender: Option<Blender>,
}

/// The opened tab and what it showed nothing of yet when its open settled.
struct Opening {
    tab: u64,
    /// No exact pane read has been reported idle since the settle.
    frame: bool,
    /// The visible rows' previews that were still to render.
    previews: Vec<PreviewRequest>,
}

/// Bounded source-preview state for diagnostics and deterministic tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourcePreviewSnapshot {
    pub configured_cap: u64,
    pub admission_bytes: u64,
    pub scheduled: usize,
    pub active_workers: u64,
    pub peak_workers: u64,
    pub cache_entries: usize,
    pub cache_bytes: u64,
    pub resident_bytes: u64,
    pub conversion_bytes: u64,
    pub native_bytes: u64,
    pub peak_native_bytes: u64,
    pub host_remaining: u64,
    pub outcome_bytes: u64,
    pub peak_outcome_bytes: u64,
    pub owned_bytes: u64,
    /// Thumbnail renders the worker began since it was created.
    pub renders_started: u64,
    /// Thumbnail renders that returned pixels.
    pub renders_finished: u64,
    /// Rendered thumbnails discarded before they reached the cache.
    pub outcomes_dropped: u64,
}

/// The complete mosaic of a run that landed on `tab_id`: shown until the
/// landed composite is drawn in the pane, with its sharpness inset until
/// `until`.
struct Landing {
    tab_id: u64,
    image: job::StageImage,
    until: Instant,
    /// When the pane first showed the composite.
    drawn: Option<Instant>,
}

impl Landing {
    /// What `run_tab_id`'s run leaves in the pane: its mosaic when it fused
    /// and showed a composite preview, nothing after a cancel or failure.
    fn after(
        run_tab_id: Option<u64>,
        state: &job::RunState,
        observer: &job::GuiObserver,
        now: Instant,
    ) -> Option<Self> {
        let (Some(tab_id), job::RunState::Fused { .. }) = (run_tab_id, state) else {
            return None;
        };
        observer.final_stage(now).map(|(image, ended)| Landing {
            tab_id,
            image,
            until: ended + job::INSET_AFTER_FUSION,
            drawn: None,
        })
    }

    /// The mosaic until the composite is drawn and then fading out over it,
    /// the inset until `until` and then fading out; `None` once both are gone.
    fn view(&self, now: Instant) -> Option<job::StageView> {
        let inset = self
            .image
            .inset
            .clone()
            .filter(|_| now < self.until + job::LANDING_FADE);
        let inset_fading = now >= self.until;
        let mosaic_gone = self
            .drawn
            .is_some_and(|drawn| now >= drawn + job::LANDING_FADE);
        if mosaic_gone {
            return inset.map(|pixels| job::StageView::Inset {
                pixels,
                fading: inset_fading,
            });
        }
        Some(job::StageView::Picture(job::StageImage {
            inset,
            fading: self.drawn.is_some(),
            inset_fading,
            ..self.image.clone()
        }))
    }

    /// Whether the mosaic and the inset have both faded out, or the pane's
    /// tab was left (`on_tab` false) after the inset's fade.
    fn finished(&self, now: Instant, on_tab: bool) -> bool {
        let faded = self
            .drawn
            .is_some_and(|drawn| now >= drawn + job::LANDING_FADE);
        now >= self.until + job::LANDING_FADE && (faded || !on_tab)
    }
}

/// The single live worker, if any: the control/observer pair a background
/// thread was handed, the tab it runs against, and the join handle
/// [`AppController::settle_job`] polls, plus the tabs waiting their turn. A
/// project's own run state and request live on its [`ProjectTab`] instead.
#[derive(Default)]
struct JobSlot {
    control: Option<Arc<job::JobControl>>,
    observer: Option<Arc<job::GuiObserver>>,
    /// The live run's request frames, the list a frame notice's index points
    /// into.
    frames: Vec<PathBuf>,
    tab_id: Option<u64>,
    handle: Option<std::thread::JoinHandle<Result<job::FuseOutcome, job::PipelineError>>>,
    /// Tab ids waiting for the live run to settle, in press order. The live
    /// run itself is position 1; the head of this queue is position 2.
    queue: VecDeque<u64>,
    /// When the canvas last acted; the interactive admission cap lifts only
    /// [`job::INTERACTION_QUIET`] after it.
    last_canvas_action: Option<Instant>,
}

/// The toolbar/bottom-bar surfaces' plain-Rust view of the active run --
/// [`AppController::job_view`]'s return value.
#[derive(Debug, Clone, PartialEq)]
pub struct JobView {
    pub state: job::RunState,
    pub toolbar_run_state: String,
    pub stage_word: String,
    pub step_text: String,
    pub bar_tone: String,
    pub fraction: f32,
    pub fuse_enabled: bool,
    /// Why the Live stack tab's last capture start was refused.
    pub capture_error: String,
    /// Why Resume of an ended capture is greyed; empty while it takes input.
    pub resume_reason: String,
}

/// Everything one [`JobView`] is built from.
#[derive(Debug, PartialEq)]
struct JobViewKey {
    run: Option<job::RunState>,
    progress: Option<job::JobProgress>,
    fuse_enabled: bool,
    preview: Option<JobView>,
    /// The Live stack tab's view while it is selected.
    live: Option<JobView>,
}

impl AppController {
    /// `tab_region_width` starts at its `ShellGeometry.base-width` value,
    /// not zero: a `changed` handler fires only for a *later* change, never
    /// for the width's initial value, so a zero default would read a
    /// freshly opened project's tab row as overflowing a strip nobody had
    /// measured yet. The real width still overwrites this the moment the
    /// window is ever resized.
    pub fn new() -> Self {
        let mut controller = Self::default();
        controller.performance.gpu = false;
        controller.previews = Some(PreviewWorker::new());
        controller.state.tab_region_width = Self::BASE_TAB_REGION_WIDTH;
        controller
    }

    /// A controller whose rig reads profiles and confirmed drivers under
    /// `config_dir`; [`Self::new`] has none.
    pub fn with_capture_config_dir(config_dir: Option<PathBuf>) -> Self {
        let mut controller = Self::new();
        controller.rig = RigSession::new(config_dir);
        controller
    }

    /// Test-only: a controller already in `mode` with no tab open, bypassing
    /// [`Self::set_mode`]'s check for a fused active tab -- for tests of
    /// editor-mode input dispatch that need no planes or edit session.
    pub fn new_with_mode_for_test(mode: ShellMode) -> Self {
        let mut controller = Self::new();
        controller.state.mode = mode;
        controller
    }

    /// Test-only: sets `mode` without [`Self::set_mode`]'s check that the
    /// active tab can edit, so editor-mode input reaches a tab that cannot.
    pub fn set_mode_for_test(&mut self, mode: ShellMode) {
        self.state.mode = mode;
    }

    /// Test-only: redirects the window's scratch root, so a test's ledger,
    /// staging and held checkpoints never depend on a directory other tests
    /// -- or a live window -- also write to.
    pub fn set_scratch_root_for_test(&mut self, root: PathBuf) {
        self.scratch_root_for_test = Some(root);
    }

    /// Test-only: answers the free-space query before a developed-frame store
    /// is written with `probe` instead of the operating system.
    pub fn set_free_space_probe_for_test(&mut self, probe: job::FreeSpaceProbe) {
        self.free_space_probe_for_test = Some(probe);
    }

    /// Tells the controller the screen's long edge in physical pixels;
    /// listed results get previews of half of it.
    pub fn set_screen_long_edge(&mut self, edge: u32) {
        if self.screen_long_edge == Some(edge) {
            return;
        }
        self.screen_long_edge = Some(edge);
        let worker = PreviewWorker::for_results((edge / 2).max(1));
        worker.set_held(self.result_hold_for_test);
        worker.set_wake(Arc::new(completion_wake(
            &self.wake_sink,
            ShellEvent::SourcePreviewsReady,
        )));
        self.result_worker = Some(worker);
        self.result_preview_next = None;
        self.refresh_result_previews();
    }

    /// The active tab's kept preview of listed result `key`.
    pub fn result_preview(&self, key: &str) -> Option<Arc<PreviewPixels>> {
        self.state.active()?.result_preview(key).cloned()
    }

    /// The result whose preview is being made, if any.
    pub fn result_preview_rendering(&self) -> Option<String> {
        match &self.result_preview_next.as_ref()?.0.source {
            PreviewSource::Checkpoint { key, .. } => Some(key.clone()),
            PreviewSource::Frame(_) => None,
        }
    }

    /// Test-only: makes the result preview worker wait before it renders
    /// while `held` is set.
    pub fn hold_result_previews_for_test(&mut self, held: bool) {
        self.result_hold_for_test = held;
        if let Some(worker) = &self.result_worker {
            worker.set_held(held);
        }
    }

    /// Whether work the user started runs: a fuse, an export, a stacking
    /// render, a choice's full render or brush work.
    fn user_work_running(&self) -> bool {
        self.any_job_running()
            || self.state.export.in_flight.is_some()
            || self.state.render.in_flight.is_some()
            || self.state.sources.choice.is_some()
            || self
                .state
                .active()
                .and_then(|tab| tab.edit.as_ref())
                .is_some_and(|edit| !edit.is_settled())
    }

    /// The preview to make next, nearest the current row first, with its
    /// stamp and the memory left for it; `None` while user work runs, with
    /// no screen edge, when every result has one or when the next does not
    /// fit.
    fn next_result_preview(&mut self) -> Option<(PreviewRequest, Option<u64>, job::HostBudget)> {
        self.screen_long_edge?;
        if self.user_work_running() {
            return None;
        }
        let scratch_root = self.scratch_root();
        let limit = self.performance.max_host_memory_bytes();
        let budget = self
            .frame_set_budget()
            .reduced_by(self.result_preview_bytes());
        let tab = self.state.active_mut()?;
        tab.prune_previews();
        let (keys, current) = tab.result_order();
        if self.result_preview_bound == Some((tab.id, keys.clone(), current, limit)) {
            return None;
        }
        let mut order: Vec<usize> = (0..keys.len()).collect();
        order.sort_by_key(|&at| (at.abs_diff(current), std::cmp::Reverse(at)));
        let key = order.into_iter().map(|at| &keys[at]).find(|key| {
            let stamp = tab.kept_stamp(key);
            tab.kept(key).is_none()
                && tab.result_preview(key).is_none()
                && !tab
                    .preview_failed
                    .iter()
                    .any(|(failed, at)| failed == *key && *at == stamp)
        })?;
        let stamp = tab.kept_stamp(key);
        let source = tab.checkpoint_preview_source(key.clone(), &scratch_root, || {
            HeldSnapshot(tab.held.clone().into())
        });
        let request = PreviewRequest {
            tab_id: tab.id,
            source,
        };
        Some((request, stamp, budget))
    }

    /// Hands the worker the next preview to make, or none while user work
    /// runs, which cancels the one it is making.
    fn refresh_result_previews(&mut self) {
        if self.result_worker.is_none() {
            return;
        }
        let next = self.next_result_preview();
        let worker = self.result_worker.as_ref().expect("checked above");
        match &next {
            Some((request, _, budget)) => worker.set_visible(vec![request.clone()], *budget),
            None => worker.set_visible(Vec::new(), job::HostBudget::explicit(0)),
        }
        self.result_preview_next = next.map(|(request, stamp, _)| (request, stamp));
    }

    /// Bytes the kept result previews of every tab take.
    fn result_preview_bytes(&self) -> u64 {
        self.state
            .projects
            .iter()
            .map(ProjectTab::preview_bytes)
            .sum()
    }

    /// Takes in the previews the worker finished: a render that still is the
    /// one asked for is kept, one refused for memory first frees a preview
    /// farther from the current row, a failed one is recorded.
    fn settle_result_previews(&mut self) -> bool {
        let outcomes = self
            .result_worker
            .as_ref()
            .map(PreviewWorker::drain)
            .unwrap_or_default();
        let limit = self.performance.max_host_memory_bytes();
        let mut settled = false;
        for outcome in outcomes {
            let Some((_, stamp)) = self
                .result_preview_next
                .take_if(|(next, _)| *next == outcome.request)
            else {
                continue;
            };
            settled = true;
            let PreviewSource::Checkpoint { key, .. } = outcome.request.source else {
                continue;
            };
            let Some(tab) = self
                .state
                .projects
                .iter_mut()
                .find(|tab| tab.id == outcome.request.tab_id)
            else {
                continue;
            };
            match outcome.result {
                Ok(pixels) if tab.kept_stamp(&key) == stamp => {
                    tab.result_previews
                        .push(ResultPreview { key, stamp, pixels });
                }
                Ok(_) | Err(PreviewError::Cancelled) => {}
                Err(PreviewError::OverBudget) => {
                    let (keys, current) = tab.result_order();
                    let distance = |key: &str| {
                        keys.iter()
                            .position(|listed| listed == key)
                            .map_or(usize::MAX, |at| at.abs_diff(current))
                    };
                    let this = distance(&key);
                    let farthest = (0..tab.result_previews.len())
                        .max_by_key(|&at| distance(&tab.result_previews[at].key))
                        .filter(|&at| distance(&tab.result_previews[at].key) > this);
                    match farthest {
                        Some(at) => {
                            tab.result_previews.remove(at);
                        }
                        None => {
                            self.result_preview_bound = Some((tab.id, keys, current, limit));
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, result = %key, "a result preview could not be made");
                    tab.preview_failed.push((key, stamp));
                }
            }
        }
        if settled {
            self.refresh_result_previews();
        }
        settled
    }

    /// Test-only: makes every checkpoint render worker wait before it
    /// renders while `held` is set, so a render stays running.
    pub fn hold_checkpoint_renders_for_test(&mut self, held: bool) {
        self.state.sources.hold.store(held, Ordering::Release);
    }

    /// Test-only: grids every edit session opened afterwards at `size` px
    /// instead of the default, so a small image's strokes cross tile edges.
    pub fn set_resident_tile_size_for_test(&mut self, size: u32) {
        self.resident_tile_size_for_test = Some(size);
    }

    /// Test-only: starts the thumbnail decode of tab `index` with `render`,
    /// which a test can hold back until it has set up what the decode's
    /// completion must meet.
    pub fn request_thumbnail_for_test(
        &mut self,
        index: usize,
        render: impl FnOnce() -> Option<overlay::Thumbnail> + Send + 'static,
    ) {
        self.request_thumbnail(index, render);
    }

    /// Blends live strokes on `blender`'s device from here on, in every
    /// open editor session and in each opened later; a stroke the kernel
    /// refuses still renders on the CPU.
    pub fn attach_blender(&mut self, blender: Blender) {
        self.set_blender(Some(blender));
    }

    /// Returns every editor session to blending on the CPU.
    pub fn detach_blender(&mut self) {
        self.set_blender(None);
    }

    fn set_blender(&mut self, blender: Option<Blender>) {
        for tab in &mut self.state.projects {
            if let Some(edit) = tab.edit.as_mut() {
                edit.set_blender(blender.clone());
            }
        }
        self.blender = blender;
    }

    /// Installs the regions region-render workers have parked, on the tab each
    /// was queued for -- active or not. Returns `true` once no tab has a
    /// region render left to install.
    pub fn settle_region_renders(&mut self) -> bool {
        let wake = self.region_render_wake();
        let mut idle = true;
        for tab in &mut self.state.projects {
            if let Some(edit) = tab.edit.as_mut() {
                idle &= edit.settle_region_renders(&wake);
            }
        }
        if idle {
            self.refresh_result_previews();
        }
        idle
    }

    /// Waits up to `bound` for the active tab's worker to park what is
    /// queued, then installs every parked region as
    /// [`Self::settle_region_renders`] does. Returns `true` once no tab has a
    /// region render left to install. A worker slower than `bound` lands its
    /// batch through its wake.
    pub fn settle_live_tick(&mut self, bound: Duration) -> bool {
        if let Some(edit) = self.state.active_mut().and_then(|tab| tab.edit.as_mut()) {
            edit.wait_for_parks(bound);
        }
        let _settle = measurement_scope("gui_region_render_settle");
        self.settle_region_renders()
    }

    /// Installs every parked region without waiting. Returns whether any
    /// tab had a batch parked: the wake of a batch an earlier settle took
    /// finds none.
    pub fn install_parked_region_renders(&mut self) -> bool {
        let mut found = false;
        for tab in &mut self.state.projects {
            if let Some(edit) = tab.edit.as_mut() {
                found |= edit.install_parked();
            }
        }
        found
    }

    /// What a region-render worker runs once it has parked a batch: the
    /// [`ShellEvent::RegionRenderReady`] on this controller's sink.
    fn region_render_wake(&self) -> job::RegionRenderWake {
        let sink = self.sink.clone();
        Arc::new(move || {
            if let Some(sink) = &sink {
                sink(ShellEvent::RegionRenderReady);
            }
        })
    }

    /// Drains the active tab's log of every region installed into its
    /// resident display tiles since the last call -- a queued region is
    /// logged once [`Self::settle_region_renders`] installs it; empty with no
    /// edit session.
    pub fn take_rendered_regions(&mut self) -> Vec<job::Rect> {
        self.state
            .active_mut()
            .and_then(|tab| tab.edit.as_mut())
            .map(|edit| edit.tiles.take_rendered_regions())
            .unwrap_or_default()
    }

    /// Where runs stage, held checkpoints wait for a save and opened
    /// projects' planes are cached: `<data dir>/scratch`, or the OS temp
    /// directory when no data directory resolves. Never beside the frames.
    fn scratch_root(&self) -> PathBuf {
        self.scratch_root_for_test.clone().unwrap_or_else(|| {
            focusforge_diagnostics::data_dir_from_env()
                .map(|dir| dir.join("scratch"))
                .unwrap_or_else(|| std::env::temp_dir().join("focusforge-scratch"))
        })
    }

    /// Removes the developed-frame stores, viewed-result renders and live
    /// previews that processes since ended left under the scratch root;
    /// returns how many directories went.
    pub fn remove_orphaned_stores(&self) -> usize {
        let root = self.scratch_root();
        SCRATCH_STORES
            .iter()
            .map(|dir| job::remove_orphaned_developed_dirs(&root.join(dir)))
            .sum()
    }

    /// Removes the developed-frame stores, viewed-result renders and live
    /// previews this process wrote under the scratch root, as the app ends;
    /// returns how many directories went.
    pub fn remove_own_stores(&self) -> usize {
        let (root, pid) = (self.scratch_root(), std::process::id());
        SCRATCH_STORES
            .iter()
            .map(|dir| job::remove_developed_dirs_of(&root.join(dir), pid))
            .sum()
    }

    /// The active tab's whole-stack reader, once its editor session is open.
    pub fn shared_frames(&self) -> Option<crate::canvas::SharedFrames> {
        let edit = self.state.active()?.edit.as_ref()?;
        Some(Arc::clone(&edit.sources))
    }

    /// Makes tab `index`'s session reader read the developed frames the tab
    /// kept, and fills the store with the frames it still lacks on a thread of
    /// its own, nearest the selected frame first. Nothing is written, and a
    /// warning says so, when the scratch volume cannot hold them.
    fn attach_developed_store(&mut self, index: usize) {
        let Some(tab) = self.state.projects.get_mut(index) else {
            return;
        };
        let Some(reader) = tab.edit.as_ref().map(|edit| Arc::clone(&edit.sources)) else {
            return;
        };
        if !tab
            .developed
            .as_ref()
            .is_some_and(|store| reader.adopt_developed_store(store))
        {
            tab.developed = None;
        }
        // Only RAW frames are kept developed; other readers serve the editor
        // from their own cache.
        if !crate::canvas::is_raw_frame(&reader.frame(0).path) {
            return;
        }
        let bytes = job::developed_fill_bytes(&*reader);
        if bytes == 0 {
            return;
        }
        let selected = tab.selected;
        let root = self.scratch_root().join("developed");
        match job::check_free_space(self.free_space_probe_for_test.as_ref(), &[(&root, bytes)]) {
            Ok(()) => {
                let mut order: Vec<usize> = (0..reader.len()).collect();
                order.sort_by_key(|&frame| frame.abs_diff(selected));
                job::spawn_developed_fill(&reader, root, order);
            }
            Err(job::PipelineError::DiskSpace(short)) => {
                let Some(short) = short.first() else {
                    return;
                };
                let text = format!(
                    "{} has {:.1} GB free, {:.1} GB needed. Switching frames will be slower.",
                    short.path.display(),
                    short.free as f64 / 1e9,
                    short.needed as f64 / 1e9
                );
                let mut record =
                    Notification::new(Kind::Warning, Source::Run, "Low disk space", text);
                self.fill_project(&mut record, Some(index));
                self.publish_notification(record);
            }
            Err(error) => {
                tracing::warn!(%error, "the free space for the developed frames is unknown");
            }
        }
    }

    /// Installs the observer sink. `src/bridge.rs` is the only caller
    /// outside tests; the controller tests install their own sink directly,
    /// since `i_slint_backend_testing::init_no_event_loop()` disables
    /// `slint::invoke_from_event_loop` and the bridge is never exercised by
    /// them.
    pub fn set_sink(&mut self, sink: Arc<dyn Fn(ShellEvent) + Send + Sync>) {
        *self
            .wake_sink
            .lock()
            .expect("no thread panicked while holding the wake sink") = Some(Arc::clone(&sink));
        self.sink = Some(sink);
        if let Some(worker) = &self.result_worker {
            worker.set_wake(Arc::new(completion_wake(
                &self.wake_sink,
                ShellEvent::SourcePreviewsReady,
            )));
        }
        if let Some(previews) = &self.previews {
            previews.set_wake(Arc::new(completion_wake(
                &self.wake_sink,
                ShellEvent::SourcePreviewsReady,
            )));
        }
    }

    /// Installs the hook that starts a native window move for `target`.
    pub fn set_native_drag(&mut self, drag: Arc<dyn Fn(WindowTarget) + Send + Sync>) {
        self.native_drag = Some(drag);
    }

    /// Installs the hook that opens a URL in the system browser.
    pub fn set_url_opener(&mut self, opener: UrlOpener) {
        self.url_opener = Some(opener);
    }

    /// Installs the hook that opens a folder in the system file manager.
    pub fn set_folder_opener(&mut self, opener: FolderOpener) {
        self.folder_opener = Some(opener);
    }

    /// Installs the factory that builds the release source for each Check
    /// now request; without one the button starts nothing.
    pub fn set_release_source(&mut self, factory: ReleaseSourceFactory) {
        self.release_source = Some(factory);
    }

    fn emit(&self, event: ShellEvent) {
        if matches!(
            event,
            ShellEvent::SettingsChanged | ShellEvent::ProjectsChanged | ShellEvent::JobChanged
        ) {
            self.forget_settings_rows();
        }
        if let Some(sink) = &self.sink {
            sink(event);
        }
    }

    pub fn mode(&self) -> ShellMode {
        self.state.mode
    }

    /// Returns `false` and emits nothing for [`ShellMode::Editor`] unless
    /// [`Self::editor_enabled`] is `true` and the active tab's Z-Map has
    /// planes to open over. Entering editor mode switches at once and starts
    /// opening the session on a worker when the tab has none, as after a
    /// restore dropped it: strokes do nothing until
    /// [`Self::settle_edit_session`] installs it, and a session that fails to
    /// open drops the window back to stacking with one more `ModeChanged`.
    pub fn set_mode(&mut self, mode: ShellMode) -> bool {
        if mode == ShellMode::Editor
            && !(self.editor_enabled() && self.ensure_edit_session() != SessionOpen::Unavailable)
        {
            return false;
        }
        if mode != ShellMode::Editor {
            self.discard_live_stroke();
            self.state.brush.open_flyout = None;
            self.state.function_bar.search_open = false;
        }
        if self.state.mode != mode {
            self.cancel_frame_drag();
        }
        self.state.mode = mode;
        self.refresh_source_previews();
        self.emit(ShellEvent::ModeChanged(mode));
        true
    }

    /// The memory budget a tab's frame sets are opened with: the host-derived
    /// budget, lowered to the Performance memory limit when one is set.
    fn frame_set_budget(&self) -> job::HostBudget {
        job::host_budget().capped_to(self.performance.max_host_memory_bytes())
    }

    /// Opens the active tab's edit session over its row's Z-Map and its own
    /// frames on a worker unless the tab already holds or is opening one,
    /// replaying an op-bearing row's stroke chain there. `Opening` also
    /// while the row's planes still render, in which case the render's
    /// settle asks again; `Unavailable` with no active tab, no fused row or
    /// no planes to open over.
    fn ensure_edit_session(&mut self) -> SessionOpen {
        let Some(tab) = self.state.active() else {
            return SessionOpen::Unavailable;
        };
        if tab.edit.is_some() {
            return SessionOpen::Open;
        }
        if self.state.edits.opening(tab.id, tab.session_generation)
            || self.state.edits.reopening(tab.id, tab.session_generation)
            || self.state.origin.opening(tab.id, tab.session_generation)
        {
            return SessionOpen::Opening;
        }
        let (composite, zmap) = match self.active_tab_planes() {
            TabPlanes::Ready(composite, zmap) => (composite, zmap),
            TabPlanes::Pending => return SessionOpen::Opening,
            TabPlanes::None => return SessionOpen::Unavailable,
        };
        let Some(tab) = self.state.active() else {
            return SessionOpen::Unavailable;
        };
        // `can_edit` guarantees `tab.frames` equals the fused sources, in
        // the same order, by the time editor mode is entered -- so indexing
        // `registration`'s per-frame transforms by position here matches.
        let Some((fused_frames, registration)) = tab.fused() else {
            return SessionOpen::Unavailable;
        };
        let memory_cap = self.performance.max_host_memory_bytes();
        let source = match (&tab.origin, &tab.kept_frames) {
            (Some(origin), _) if fused_frames == tab.frames => {
                job::FrameSource::Reader(Arc::clone(origin.sources()))
            }
            (None, Some((frames, reader)))
                if *frames == tab.frames && tab.frames_cap == memory_cap =>
            {
                job::FrameSource::Reader(Arc::clone(reader))
            }
            _ => job::FrameSource::Open {
                frames: tab.frames.clone(),
                budget: self.frame_set_budget(),
                precision: tab.raw_precision(),
            },
        };
        let base_ops = tab.base_ops();
        let chain = tab
            .selected_checkpoint
            .as_deref()
            .and_then(checkpoints::held_index)
            .and_then(|index| checkpoints::stroke_chain(&tab.held, index))
            .unwrap_or_default();
        let (tab_id, generation) = (tab.id, tab.session_generation);
        // The checkpoints the chain's strokes paint from are rendered before
        // the chain is replayed.
        let chain_sources: BTreeSet<String> = chain
            .iter()
            .filter_map(|op| match op {
                job::Op::BrushStroke {
                    source: job::StrokeSource::Checkpoint(id),
                    ..
                } => Some(id.clone()),
                _ => None,
            })
            .collect();
        let held = if chain_sources.is_empty() {
            Vec::new()
        } else {
            tab.held.clone()
        };
        let project = match &tab.project {
            GuiProject::Opened(project) => Some(project.snapshot()),
            _ => None,
        };
        let source_dir = self.scratch_root().join("sources");
        let develop_root = self.scratch_root().join("developed");
        let tile_size = self
            .resident_tile_size_for_test
            .unwrap_or(job::RESIDENT_TILE_SIZE);
        let tab = self
            .state
            .active_mut()
            .expect("the active tab was just read");
        tab.kept_frames = None;
        if matches!(source, job::FrameSource::Open { .. }) {
            tab.frames_cap = memory_cap;
        }
        let slot = &mut self.state.edits;
        slot.in_flight.push((tab_id, generation));
        slot.started = true;
        let parked = Arc::clone(&slot.parked);
        let first_render = self.state.sources.renders;
        self.state.sources.renders += chain_sources.len() as u64;
        let wanted: Vec<(String, PathBuf)> = chain_sources
            .into_iter()
            .zip(first_render + 1..)
            .map(|(id, n)| {
                (
                    id,
                    source_dir.join(format!("{}-{n}.tif", std::process::id())),
                )
            })
            .collect();
        let wake = completion_wake(&self.wake_sink, ShellEvent::EditSessionReady);
        let _action = measurement_scope_with_fields(
            "gui_action_session_open",
            0,
            0,
            chain.len() as u64,
            0,
            false,
            0,
        );
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let checkpoints = job::render_checkpoint_sources(
                    &composite,
                    project.as_ref(),
                    &held,
                    wanted,
                    memory_cap,
                    &develop_root,
                );
                job::open_edit_session(
                    zmap.as_deref(),
                    &composite,
                    source,
                    registration,
                    tile_size,
                    base_ops,
                    chain,
                    checkpoints,
                )
            }))
            .map_err(|_| "the session worker panicked".to_string())
            .and_then(|opened| opened.map_err(|err| err.to_string()));
            {
                let _park = measurement_scope("gui_session_park");
                parked
                    .lock()
                    .expect("no thread panicked while holding the parked sessions")
                    .push((tab_id, generation, result));
            }
            wake();
        });
        SessionOpen::Opening
    }

    /// Installs the parked sessions without waiting on a worker. A session
    /// lands, with `EditorChanged`, only on a tab that still exists at the
    /// generation it was started for; a failed open is logged and, in the
    /// active tab in editor mode, drops the window to stacking. Returns
    /// `true` once no session is being opened.
    pub fn settle_edit_session(&mut self) -> bool {
        self.settle_reopened_frame_sets();
        let parked = std::mem::take(
            &mut *self
                .state
                .edits
                .parked
                .lock()
                .expect("no thread panicked while holding the parked sessions"),
        );
        let mut installed = Vec::new();
        let retained_budget = self.frame_set_budget().bytes() / 8;
        for (tab_id, generation, result) in parked {
            let started = (tab_id, generation);
            self.state.edits.in_flight.retain(|open| *open != started);
            let Some(index) = self.tab_index(tab_id) else {
                continue;
            };
            let tab = &mut self.state.projects[index];
            if tab.session_generation != generation {
                continue;
            }
            self.state.canvas_dirty = true;
            match result {
                Ok(mut edit) => {
                    edit.set_blender(self.blender.clone());
                    edit.set_retained_budget(retained_budget);
                    edit.adopt_checkpoint_sources(std::mem::take(&mut tab.origin_sources));
                    tab.edit = Some(edit);
                    installed.push(index);
                    self.emit(ShellEvent::EditorChanged);
                }
                Err(reason) => {
                    tracing::error!(error = %reason, "the editor session could not be opened");
                    if self.state.active == Some(index) && self.state.mode == ShellMode::Editor {
                        self.drop_to_stacking();
                    }
                }
            }
        }
        for &index in &installed {
            self.attach_developed_store(index);
            self.ensure_checkpoint_sources(index);
        }
        if !installed.is_empty() {
            self.sync_analytics_to_active_tab();
        }
        self.settle_checkpoint_sources();
        self.reopen_frame_sets();
        self.state.edits.in_flight.is_empty()
            && self.state.edits.reopening.is_empty()
            && self.state.sources.in_flight.is_empty()
    }

    /// Keeps the checkpoint renders of tab `index` equal to the ones wanted
    /// (see [`ProjectTab::wanted_sources`]), in the session or, with none, in
    /// the row's own map. The tab's kept pictures stay. For each wanted one
    /// that is neither rendered, kept, running nor failed it opens the
    /// composite of a finished fuse as it is, or starts a worker; one choice
    /// of a result renders at a time, and the newest waits for it. Every
    /// change of the current row or the wanted renders also steers the
    /// result previews.
    fn ensure_checkpoint_sources(&mut self, index: usize) {
        self.start_checkpoint_sources(index);
        self.refresh_result_previews();
    }

    /// [`Self::ensure_checkpoint_sources`] without the preview refresh.
    fn start_checkpoint_sources(&mut self, index: usize) {
        let dir = self.scratch_root().join("sources");
        let develop_root = self.scratch_root().join("developed");
        let memory_cap = self.performance.max_host_memory_bytes();
        let Some(tab) = self.state.projects.get_mut(index) else {
            return;
        };
        tab.prune_kept();
        let wanted = tab.wanted_sources();
        let strokes = tab.stroke_sources();
        let listed = tab.listed_source();
        if let Some(key) = &listed {
            tab.touch_kept(key);
        }
        let (tab_id, generation) = (tab.id, tab.session_generation);
        let project = match &tab.project {
            GuiProject::Opened(project) => Some(project.snapshot()),
            _ => None,
        };
        let base = match (&tab.edit, &tab.origin) {
            (Some(edit), _) => Ok(Arc::clone(&edit.base)),
            (None, Some(origin)) => Ok(Arc::clone(origin.ancestor())),
            (None, None) => match tab.row_composite() {
                Some(composite) => Err(composite),
                None => return,
            },
        };
        match tab.edit.as_mut() {
            Some(edit) => edit.retain_checkpoint_sources(&wanted),
            None => tab.origin_sources.retain(|id, _| wanted.contains(id)),
        }
        for key in wanted {
            let slot = &mut self.state.sources;
            if tab.checkpoint_sources().contains_key(&key) || slot.knows(tab_id, generation, &key) {
                continue;
            }
            let stamp = tab.kept_stamp(&key);
            let kept = tab.kept(&key).cloned().or_else(|| {
                let source = Arc::new(job::open_held_composite(&tab.held_fusion(&key)?).ok()?);
                tab.keep(&key, stamp, Arc::clone(&source));
                Some(source)
            });
            if let Some(source) = kept {
                if let Ok(base) = &base {
                    if source.fits(base) {
                        match tab.edit.as_mut() {
                            Some(edit) => edit.share_checkpoint_source(key, source),
                            None => {
                                tab.origin_sources.insert(key, source);
                            }
                        }
                    } else {
                        slot.failed.push((tab_id, generation, key));
                    }
                }
                continue;
            }
            if listed.as_deref() == Some(key.as_str()) && !strokes.contains(&key) {
                if slot.choice.is_some() {
                    slot.waiting = Some(tab_id);
                    continue;
                }
                slot.choice = Some((tab_id, generation, key.clone()));
            }
            slot.renders += 1;
            slot.in_flight.push((tab_id, generation, key.clone()));
            self.state.edits.started |= tab.edit.is_some() || tab.origin.is_some();
            let path = dir.join(format!("{}-{}.tif", std::process::id(), slot.renders));
            let (held, base) = (tab.held.clone(), base.clone());
            let (project, parked) = (project.clone(), Arc::clone(&slot.parked));
            let (develop_root, hold) = (develop_root.clone(), Arc::clone(&slot.hold));
            let wake = completion_wake(&self.wake_sink, ShellEvent::EditSessionReady);
            std::thread::spawn(move || {
                while hold.load(Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _render = measurement_scope("gui_checkpoint_source_render");
                    let base = match base {
                        Ok(base) => base,
                        Err(composite) => job::open_checkpoint_base(&composite)?,
                    };
                    job::render_checkpoint_source(
                        project.as_ref(),
                        &held,
                        &key,
                        &path,
                        memory_cap,
                        &develop_root,
                        &base,
                    )
                }))
                .map_err(|_| "the checkpoint render worker panicked".to_string())
                .and_then(|rendered| rendered.map_err(|err| err.to_string()));
                {
                    let _park = measurement_scope("gui_session_park");
                    parked
                        .lock()
                        .expect("no thread panicked while holding the parked checkpoint renders")
                        .push((tab_id, generation, key, stamp, result));
                }
                wake();
            });
        }
    }

    /// Installs the parked checkpoint renders into the sessions that still
    /// want them and keeps the picture of each that a choice of a result
    /// asked for; a failed one is logged and remembered so the press refuses
    /// it. Then starts the choice that waited for the render slot.
    fn settle_checkpoint_sources(&mut self) {
        let parked = std::mem::take(
            &mut *self
                .state
                .sources
                .parked
                .lock()
                .expect("no thread panicked while holding the parked checkpoint renders"),
        );
        let mut kept = Vec::new();
        for (tab_id, generation, key, stamp, result) in parked {
            let slot = &mut self.state.sources;
            slot.in_flight
                .retain(|(tab, started, k)| (*tab, *started, k) != (tab_id, generation, &key));
            let chosen = slot
                .choice
                .take_if(|(tab, started, k)| {
                    (*tab, *started, k.as_str()) == (tab_id, generation, key.as_str())
                })
                .is_some();
            let Some(index) = self.tab_index(tab_id) else {
                continue;
            };
            let tab = &mut self.state.projects[index];
            let current = tab.session_generation == generation;
            match result {
                Ok(source) => {
                    let source = Arc::new(source);
                    if chosen || tab.listed_source().as_deref() == Some(key.as_str()) {
                        tab.keep(&key, stamp, Arc::clone(&source));
                        kept.push(index);
                    }
                    if current && tab.wanted_sources().contains(&key) {
                        match tab.edit.as_mut() {
                            Some(edit) => edit.share_checkpoint_source(key, source),
                            None => {
                                tab.origin_sources.insert(key, source);
                            }
                        }
                    }
                }
                Err(reason) if current => {
                    tracing::error!(
                        error = %reason, checkpoint = %key,
                        "the checkpoint could not be rendered as a brush source"
                    );
                    self.state.sources.failed.push((tab_id, generation, key));
                }
                Err(_) => {}
            }
        }
        for index in kept {
            self.limit_kept_sources(index);
        }
        self.refresh_result_previews();
        if let Some(index) = self
            .state
            .sources
            .waiting
            .take()
            .and_then(|tab_id| self.tab_index(tab_id))
        {
            self.ensure_checkpoint_sources(index);
        }
    }

    /// Drops the least recently shown kept pictures of tab `index`, never one
    /// still wanted, until the kept files take at most half of the free space
    /// of the volume they sit on. When the free space is unknown, only the
    /// wanted ones stay.
    fn limit_kept_sources(&mut self, index: usize) {
        let dir = self.scratch_root().join("sources");
        let probe = self.free_space_probe_for_test.clone();
        let Some(tab) = self.state.projects.get_mut(index) else {
            return;
        };
        let wanted = tab.wanted_sources();
        loop {
            let total: u64 = tab
                .kept_sources
                .iter()
                .map(|kept| kept.source.owned_bytes())
                .sum();
            match job::check_free_space(probe.as_ref(), &[(&dir, total.saturating_mul(2))]) {
                Ok(()) => return,
                Err(job::PipelineError::DiskSpace(_)) => {
                    if !tab.evict_kept(&wanted) {
                        return;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "the free space for the kept results is unknown");
                    while tab.evict_kept(&wanted) {}
                    return;
                }
            }
        }
    }

    /// Re-opens the frame set of every tab holding a session or origin
    /// readers that was opened under a memory limit other than the one in
    /// force, on a worker each. A tab that is opening a session or readers,
    /// or already re-opening, waits for the settle that follows.
    fn reopen_frame_sets(&mut self) {
        let cap = self.performance.max_host_memory_bytes();
        let budget = self.frame_set_budget();
        let slot = &mut self.state.edits;
        for tab in &mut self.state.projects {
            let (id, generation) = (tab.id, tab.session_generation);
            if tab.frames_cap != cap {
                tab.kept_frames = None;
            }
            if (tab.edit.is_none() && tab.origin.is_none())
                || tab.frames_cap == cap
                || slot.opening(id, generation)
                || slot.reopening(id, generation)
                || self.state.origin.opening(id, generation)
            {
                continue;
            }
            let frames = if tab.edit.is_some() {
                tab.frames.clone()
            } else if let Some((frames, _)) = tab.fused() {
                frames
            } else {
                continue;
            };
            tab.frames_cap = cap;
            let precision = tab.raw_precision();
            slot.reopening.push((id, generation, cap));
            slot.started = true;
            let parked = Arc::clone(&slot.parked_reopens);
            let wake = completion_wake(&self.wake_sink, ShellEvent::EditSessionReady);
            std::thread::spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    job::FrameSource::Open {
                        frames,
                        budget,
                        precision,
                    }
                    .into_reader()
                    .map_err(|err| err.to_string())
                }))
                .map_err(|_| "the re-open worker panicked".to_string())
                .and_then(|opened| opened);
                {
                    let _park = measurement_scope("gui_session_park");
                    parked
                        .lock()
                        .expect("no thread panicked while holding the parked re-opens")
                        .push((id, generation, cap, result));
                }
                wake();
            });
        }
    }

    /// Installs the re-opened frame sets into the session and origin readers
    /// of the tabs they were opened for. A result for a tab that is gone, at
    /// another generation or opened under a limit no longer in force is
    /// dropped; a refused one leaves the tab on its frames and warns.
    fn settle_reopened_frame_sets(&mut self) {
        let parked = std::mem::take(
            &mut *self
                .state
                .edits
                .parked_reopens
                .lock()
                .expect("no thread panicked while holding the parked re-opens"),
        );
        let landed = !parked.is_empty();
        let cap = self.performance.max_host_memory_bytes();
        let mut swapped = Vec::new();
        for (tab_id, generation, opened_cap, result) in parked {
            let reopening = &mut self.state.edits.reopening;
            if let Some(at) = reopening
                .iter()
                .position(|&key| key == (tab_id, generation, opened_cap))
            {
                reopening.remove(at);
            }
            let Some(index) = self.tab_index(tab_id) else {
                continue;
            };
            let tab = &mut self.state.projects[index];
            if tab.session_generation != generation || opened_cap != cap {
                continue;
            }
            match result {
                Ok(reader) => {
                    if let Some(origin) = &tab.origin {
                        tab.origin = Some(Arc::new(origin.with_sources(Arc::clone(&reader))));
                    }
                    if let Some(edit) = &mut tab.edit {
                        if let Some(store) = edit.sources.developed_store() {
                            tab.developed = Some(store);
                        }
                        edit.sources = reader;
                        swapped.push(index);
                    }
                }
                Err(reason) => {
                    tracing::warn!(error = %reason, "the frame set could not be re-opened");
                    let (title, text) = match self.performance.max_host_memory.as_ref() {
                        Some(cap) => (
                            "Memory limit too small",
                            format!(
                                "The memory limit ({}) is too small for this project. Raise it in \
                                 Settings \u{203a} Performance.",
                                cap.text
                            ),
                        ),
                        None => (
                            "Frames not reopened",
                            format!("The frames couldn't be reopened: {reason}."),
                        ),
                    };
                    let mut record = Notification::new(Kind::Warning, Source::Run, title, text);
                    self.fill_project(&mut record, Some(index));
                    self.publish_notification(record);
                }
            }
        }
        for index in swapped {
            self.attach_developed_store(index);
        }
        let wants_session = self.state.mode == ShellMode::Editor
            || self.state.active().is_some_and(ProjectTab::on_ops_row);
        if landed && wants_session && self.state.active().is_some_and(|tab| tab.edit.is_none()) {
            self.ensure_edit_session();
        }
    }

    /// Whether an editor session started opening since the last call.
    pub fn take_session_started(&mut self) -> bool {
        std::mem::take(&mut self.state.edits.started)
    }

    /// Opens the active tab's origin readers on a worker when the overlay is
    /// on and a Lighten or Darken stroke is among its strokes, unless they are
    /// open, opening or failed for the current row and frames. A saved
    /// op-bearing row's fused ancestor is rendered into the plane cache first
    /// when it is not there.
    pub fn ensure_origin_readers(&mut self) {
        self.start_origin_readers(false);
    }

    /// [`Self::ensure_origin_readers`]; `picking` asks for the readers for an
    /// eyedropper read, which needs a session, with the overlay off too.
    fn start_origin_readers(&mut self, picking: bool) {
        let Some(tab) = self.state.active() else {
            return;
        };
        let wanted = if picking {
            tab.edit.is_some()
        } else {
            self.state.overlay.on
        };
        if !wanted
            || tab.origin.is_some()
            || tab.origin_failed
            || self.state.origin.opening(tab.id, tab.session_generation)
            || self.state.edits.opening(tab.id, tab.session_generation)
            || self.state.edits.reopening(tab.id, tab.session_generation)
            || !tab.overlay_ops().ops.iter().any(|op| {
                matches!(
                    op,
                    job::Op::BrushStroke {
                        mode: job::BrushMode::Lighten | job::BrushMode::Darken,
                        ..
                    }
                )
            })
        {
            return;
        }
        let Some((frames, registration)) = tab.fused() else {
            return;
        };
        let memory_cap = self.performance.max_host_memory_bytes();
        let source = match &tab.edit {
            Some(edit) if frames == tab.frames => {
                job::FrameSource::Reader(Arc::clone(&edit.sources))
            }
            Some(_) => {
                tracing::error!("the origin readers' frames differ from the edit session's");
                self.state
                    .active_mut()
                    .expect("the active tab was just read")
                    .origin_failed = true;
                return;
            }
            None => match &tab.kept_frames {
                Some((kept, reader)) if *kept == frames && tab.frames_cap == memory_cap => {
                    job::FrameSource::Reader(Arc::clone(reader))
                }
                _ => job::FrameSource::Open {
                    frames,
                    budget: self.frame_set_budget(),
                    precision: tab.raw_precision(),
                },
            },
        };
        let (tab_id, generation) = (tab.id, tab.session_generation);
        let Some(composite) = self.origin_composite() else {
            return;
        };
        let rendering = match &composite {
            OriginComposite::Render { id, .. } => Some(id.clone()),
            OriginComposite::Cached(_) => None,
        };
        let tab = self
            .state
            .active_mut()
            .expect("the active tab was just read");
        tab.kept_frames = None;
        if matches!(source, job::FrameSource::Open { .. }) {
            tab.frames_cap = memory_cap;
        }
        let slot = &mut self.state.origin;
        slot.in_flight.push((tab_id, generation, rendering));
        slot.started = true;
        let parked = Arc::clone(&slot.parked);
        let wake = completion_wake(&self.wake_sink, ShellEvent::OriginReadersReady);
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let composite = match composite {
                    OriginComposite::Cached(path) => path,
                    OriginComposite::Render {
                        project,
                        scratch_root,
                        id,
                    } => {
                        job::render_checkpoint_planes(&project, &scratch_root, &id, memory_cap)
                            .map_err(|err| err.to_string())?
                            .0
                    }
                };
                job::OriginReaders::open(&composite, source, registration)
                    .map_err(|err| err.to_string())
            }))
            .map_err(|_| "the origin worker panicked".to_string())
            .and_then(|opened| opened)
            .map(Arc::new);
            {
                let _park = measurement_scope("gui_origin_park");
                parked
                    .lock()
                    .expect("no thread panicked while holding the parked origin readers")
                    .push((tab_id, generation, result));
            }
            wake();
        });
    }

    /// The composite the active tab's strokes were drawn over: its row's
    /// planes when they carry no strokes, else the fused ancestor's, cached or
    /// to be rendered. `None` while the planes are not ready, or while a
    /// render of the ancestor already writes the cache.
    fn origin_composite(&mut self) -> Option<OriginComposite> {
        let scratch_root = self.scratch_root();
        let tab = self.state.active()?;
        if tab.base_ops().is_empty() {
            return match self.active_tab_planes() {
                TabPlanes::Ready(composite, _) => Some(OriginComposite::Cached(composite)),
                TabPlanes::Pending | TabPlanes::None => None,
            };
        }
        let GuiProject::Opened(project) = &tab.project else {
            return None;
        };
        let ancestor = project
            .history()
            .ancestors(&tab.plane_key()?)
            .ok()?
            .into_iter()
            .find(|checkpoint| checkpoint.ops.is_empty())?
            .id
            .clone();
        match job::cached_checkpoint_planes(project, &scratch_root, &ancestor) {
            Ok(job::CheckpointPlanes::Ready(composite, _)) => {
                Some(OriginComposite::Cached(composite))
            }
            Ok(job::CheckpointPlanes::NeedsRender) => {
                // Two writers of one checkpoint's planes share a partial file.
                let rendered_elsewhere = self
                    .state
                    .render
                    .in_flight
                    .as_ref()
                    .is_some_and(|(_, id)| *id == ancestor)
                    || self.state.origin.rendering().contains(&ancestor);
                (!rendered_elsewhere).then(|| OriginComposite::Render {
                    project: project.snapshot(),
                    scratch_root,
                    id: ancestor,
                })
            }
            Err(error) => {
                tracing::warn!(%error, "the origin readers' composite could not be located");
                None
            }
        }
    }

    /// Installs the parked origin readers without waiting on a worker. They
    /// land only on a tab that still exists at the generation they were
    /// started for; a failed open is logged once and not retried until the
    /// row or frames change. Returns `true` once none is being opened.
    pub fn settle_origin_readers(&mut self) -> bool {
        let parked = std::mem::take(
            &mut *self
                .state
                .origin
                .parked
                .lock()
                .expect("no thread panicked while holding the parked origin readers"),
        );
        let scratch_root = self.scratch_root();
        for (tab_id, generation, result) in parked {
            let mut rendered = None;
            self.state.origin.in_flight.retain(|(tab, started, id)| {
                let ours = (*tab, *started) == (tab_id, generation);
                if ours {
                    rendered.clone_from(id);
                }
                !ours
            });
            let Some(index) = self.tab_index(tab_id) else {
                continue;
            };
            let tab = &mut self.state.projects[index];
            if tab.session_generation != generation {
                continue;
            }
            match result {
                Ok(readers) => {
                    if let Some(id) = &rendered {
                        tab.note_viewed(&scratch_root, id);
                    }
                    tab.origin = Some(readers);
                    self.ensure_checkpoint_sources(index);
                }
                Err(reason) => {
                    tracing::warn!(error = %reason, "the origin readers could not be opened");
                    tab.origin_failed = true;
                }
            }
        }
        let wants_session = self.state.mode == ShellMode::Editor
            || self.state.active().is_some_and(ProjectTab::on_ops_row);
        if wants_session && self.state.active().is_some_and(|tab| tab.edit.is_none()) {
            self.ensure_edit_session();
        }
        self.reopen_frame_sets();
        self.state.origin.in_flight.is_empty()
    }

    /// Whether origin readers started opening since the last call.
    pub fn take_origin_started(&mut self) -> bool {
        std::mem::take(&mut self.state.origin.started)
    }

    /// Discards the active tab's own in-progress stroke, if any: puts the
    /// pre-stroke samples back over every resident tile its ticks touched,
    /// blending nothing, so leaving the editor or switching tab mid-drag never
    /// leaves a half stroke on a tab nobody is drawing on anymore.
    fn discard_live_stroke(&mut self) {
        let wake = self.region_render_wake();
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let Some(edit) = tab.edit.as_mut() else {
            return;
        };
        if let Some(stroke) = edit.stroke.take() {
            let tiles = edit.tiles.tile_rects(&stroke.tick_rects);
            edit.end_drag(&tiles, Vec::new(), stroke.id(), false, &wake);
        }
    }

    /// Whether the active tab can enter editor mode -- pure and I/O-free,
    /// safe to push after any event that might change it (a tab switch, a
    /// run settling, a project opening, a frame-set change).
    pub fn editor_enabled(&self) -> bool {
        self.state.active().is_some_and(ProjectTab::can_edit)
    }

    /// The snapshot every editor function's availability is computed from.
    pub fn editor_state(&self) -> crate::function_registry::EditorState {
        crate::function_registry::EditorState {
            can_edit: self.editor_enabled(),
        }
    }

    /// The active tab's live edit state, once its worker has opened and
    /// [`Self::settle_edit_session`] installed it.
    pub fn edit_session(&self) -> Option<&job::EditState> {
        self.state.active()?.edit.as_ref()
    }

    /// Mutable twin of [`Self::edit_session`] -- the seam an editor op
    /// pends through.
    pub fn edit_session_mut(&mut self) -> Option<&mut job::EditState> {
        self.state.active_mut()?.edit.as_mut()
    }

    /// The frame reader the active tab keeps for its next session or origin
    /// readers while neither is open.
    pub fn kept_frame_reader(&self) -> Option<&job::SharedFrames> {
        Some(&self.state.active()?.kept_frames.as_ref()?.1)
    }

    /// The active tab's edited view for the renderer's overlay -- `None`
    /// before an edit session has opened.
    pub fn edited_view(&self) -> Option<crate::canvas::EditedView<'_>> {
        let edit = self.state.active()?.edit.as_ref()?;
        Some(crate::canvas::EditedView { tiles: &edit.tiles })
    }

    /// The bottom bar's overlay controls.
    pub fn overlay_view(&self) -> OverlayView {
        OverlayView {
            on: self.state.overlay.on,
            opacity: self.state.overlay.opacity,
        }
    }

    /// Whether the overlay can be drawn: on the Live stack tab, the preview
    /// has written; else the active tab's selected row resolves to a fuse
    /// whose Z-Map did not fail to read. The bottom bar greys the controls
    /// otherwise.
    pub fn overlay_available(&self) -> bool {
        if self.state.live_stack_selected {
            return self.live_planes().is_some();
        }
        self.state
            .active()
            .is_some_and(|tab| Self::overlay_sources(tab).is_some())
    }

    /// The source count of `tab`'s selected fuse, `None` when the overlay
    /// cannot be drawn for it (see [`Self::overlay_available`]).
    fn overlay_sources(tab: &ProjectTab) -> Option<usize> {
        if matches!(tab.row_planes, Some(RowPlanes::Ready(_, None))) {
            return None;
        }
        tab.fused_source_count()
    }

    /// Turns the `Composite` pane's rainbow overlay on or off.
    pub fn set_overlay_on(&mut self, on: bool) {
        self.state.overlay.on = on;
        self.emit(ShellEvent::EditorChanged);
    }

    /// Sets the overlay's opacity, `0.0..=1.0`, clamped.
    pub fn set_overlay_opacity_fraction(&mut self, fraction: f32) {
        self.state.overlay.opacity = fraction.clamp(0.0, 1.0);
        self.emit(ShellEvent::EditorChanged);
    }

    /// The `Composite` pane's overlay draw parameters -- `None` with the
    /// overlay off or when the active tab's selected row has no fuse. The
    /// table spans that fuse's sources; the ops are the strokes the image
    /// shows, the one being dragged included. On the Live stack tab the table
    /// spans the preview's frames, with no ops.
    pub fn overlay_draw(&self) -> Option<OverlayDraw> {
        if !self.state.overlay.on {
            return None;
        }
        if self.state.live_stack_selected {
            let frames = self.live_planes()?.frames as u32;
            return Some(OverlayDraw::for_opacity(frames, self.state.overlay.opacity));
        }
        let tab = self.state.active()?;
        let sources = Self::overlay_sources(tab)?;
        let mut draw = OverlayDraw::for_opacity(sources as u32, self.state.overlay.opacity);
        let shared = tab.overlay_ops();
        draw.ops = shared.ops;
        draw.checkpoint_colors = shared.checkpoint_colors;
        draw.ops_key = shared.key;
        draw.origin = tab.origin.clone().map(SharedOrigin);
        draw.checkpoint_sources = SharedCheckpointSources(tab.checkpoint_sources().clone());
        Some(draw)
    }

    /// In editor mode, gives a newly active editable tab its own edit
    /// session; drops the window back to stacking, with exactly one
    /// `ModeChanged(Stacking)`, when the active tab no longer satisfies
    /// [`Self::editor_enabled`] or has no planes its session could open over
    /// -- a switch away from a fused tab, that tab's own run starting or
    /// being promoted, a confirmed frame-set change or a refused render. A
    /// tab whose current row still renders keeps editor mode; its session
    /// opens once the render settles.
    fn leave_editor_if_unfit(&mut self) {
        if self.state.mode == ShellMode::Editor
            && !(self.editor_enabled() && self.ensure_edit_session() != SessionOpen::Unavailable)
        {
            self.drop_to_stacking();
        }
    }

    /// Leaves editor mode for stacking with one `ModeChanged(Stacking)`.
    fn drop_to_stacking(&mut self) {
        self.discard_live_stroke();
        self.state.mode = ShellMode::Stacking;
        self.emit(ShellEvent::ModeChanged(ShellMode::Stacking));
    }

    /// The brush's source index: the active tab's `selected` position, or
    /// `None` with no active tab or a position past `u16::MAX`. Computed on
    /// every call from `selected`; no field holds a copy.
    pub fn brush_source(&self) -> Option<u16> {
        u16::try_from(self.state.active()?.selected).ok()
    }

    /// What the next stroke paints from: the chosen checkpoint once the
    /// session holds its render, else the selected frame. `None` while the
    /// chosen checkpoint renders or could not be rendered.
    pub fn stroke_source(&self) -> Option<job::StrokeSource> {
        match self.source_checkpoint() {
            Some(key) => self
                .state
                .active()?
                .edit
                .as_ref()?
                .has_checkpoint_source(&key)
                .then_some(job::StrokeSource::Checkpoint(key)),
            None => self.brush_source().map(job::StrokeSource::Frame),
        }
    }

    pub fn select_dock_tab(&mut self, tab: DockTab) {
        self.state.dock_tab = tab;
        self.emit(ShellEvent::DockTabSelected(tab));
    }

    /// Builds the whole `Checkpoints` panel for the active tab -- empty with
    /// no tab active.
    pub fn checkpoints_panel(&self) -> checkpoints::CheckpointsModel {
        let today = checkpoints::today();
        let viewport_height = self.state.checkpoints_viewport_height;
        let Some(tab) = self.state.active() else {
            return checkpoints::build_model(&[], &[], &[], today, None, 0.0);
        };
        let saved = match &tab.project {
            GuiProject::Opened(project) => project.history().all(),
            GuiProject::Unsaved(_) => Vec::new(),
        };
        let selected = tab.selected_checkpoint.as_deref();
        let pending = &tab.pending_deletes;
        let mut model = checkpoints::build_model(&saved, &tab.held, pending, today, selected, 0.0);
        model.scroll_y = settings_panel::clamp_panel_scroll(
            self.state.checkpoints_scroll_y,
            model.content_height,
            viewport_height,
        );
        if let Some((key, generation)) = &tab.fresh_checkpoint {
            for entry in &mut model.entries {
                if entry.id.as_ref() == Some(key) {
                    entry.fresh = Some(*generation);
                }
            }
        }
        model
    }

    /// Restores flat entry `index` of [`Self::checkpoints_panel`]: it becomes
    /// the current row and live a copy of it. Ends stacking's view of a
    /// Results row. While live holds ops the restore waits on
    /// [`Self::pending_restore_copy`]'s answer, the current row included. A
    /// no-op on a separator, past the end and while a dialog is open; on the
    /// current row with no ops in live (unless its planes were refused) it
    /// only ends the view.
    pub fn select_checkpoint_row(&mut self, index: usize) {
        if self.modal_open() || self.active_history_frozen() {
            return;
        }
        let Some(id) = self
            .checkpoints_panel()
            .entries
            .get(index)
            .and_then(|entry| entry.id.clone())
        else {
            return;
        };
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        if checkpoints::held_index(&id).is_some_and(|index| {
            !matches!(
                tab.held.get(index).map(|entry| &entry.kind),
                Some(job::InMemoryKind::Fused(_) | job::InMemoryKind::Ops { .. })
            )
        }) {
            return;
        }
        if tab.live_modified() {
            self.state.pending_restore = Some((tab.id, id));
            self.emit(ShellEvent::ProjectsChanged);
            return;
        }
        if tab.selected_checkpoint.as_deref() == Some(id.as_str())
            && !matches!(tab.row_planes, Some(RowPlanes::Refused(_)))
        {
            return;
        }
        let _action = measurement_scope("gui_action_row_switch");
        self.restore_row(id);
    }

    /// Makes row `key` of the active tab the current row, drops its session
    /// and, in editor mode or on an op-bearing row, opens it over the row's
    /// planes. The planes already known are kept when the row is unchanged.
    fn restore_row(&mut self, key: String) {
        let editing = self.state.mode == ShellMode::Editor;
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let unchanged = tab.selected_checkpoint.as_deref() == Some(key.as_str());
        let dropped_session = tab.drop_session();
        tab.selected_checkpoint = Some(key);
        tab.free_unneeded_held();
        tab.prune_source_checkpoint();
        let on_ops_row = tab.on_ops_row();
        if !unchanged || matches!(tab.row_planes, Some(RowPlanes::Refused(_))) {
            tab.row_planes = None;
        }
        self.state.canvas_dirty = true;
        if editing || on_ops_row {
            self.ensure_edit_session();
        }
        if let Some(index) = self.state.active {
            self.ensure_checkpoint_sources(index);
        }
        self.emit(ShellEvent::CheckpointsChanged);
        if dropped_session {
            self.emit(ShellEvent::EditorChanged);
        }
    }

    /// Whether nothing runs in the background that a picture waits for: no
    /// job, load, save, export, checkpoint render, session open, source
    /// render, origin read or thumbnail decode. Applies nothing.
    pub fn background_idle(&self) -> bool {
        self.job.control.is_none()
            && self.state.render.in_flight.is_none()
            && self.state.edits.in_flight.is_empty()
            && self.state.edits.reopening.is_empty()
            && self.state.sources.in_flight.is_empty()
            && self.state.origin.in_flight.is_empty()
            && self.state.thumbnails.in_flight == 0
            && self.state.export.in_flight.is_none()
            && !self.state.load.in_flight
            && self.state.save.running.is_none()
            && self.result_preview_next.is_none()
    }

    /// How many checkpoint renders run for edit sessions and left-pane
    /// results.
    pub fn checkpoint_renders_running(&self) -> usize {
        self.state.sources.in_flight.len()
    }

    /// Picks up a settled background checkpoint render: the current row's
    /// planes or its refusal, dropped when its row changed while it ran.
    /// Returns `false` while the render is still running.
    pub fn settle_checkpoint_render(&mut self) -> bool {
        let Some(outcome) = self
            .state
            .render
            .outcome
            .lock()
            .expect("no thread panicked while holding the render outcome")
            .take()
        else {
            return self.state.render.in_flight.is_none();
        };
        let Some((tab_id, key)) = self.state.render.in_flight.take() else {
            return true;
        };
        let scratch_root = self.scratch_root();
        if let Some(tab) = self.state.projects.iter_mut().find(|tab| tab.id == tab_id)
            && tab.plane_key().as_deref() == Some(key.as_str())
            && matches!(tab.row_planes, Some(RowPlanes::Pending))
        {
            tab.row_planes = Some(match outcome {
                Ok((composite, zmap)) => {
                    tab.note_viewed(&scratch_root, &key);
                    RowPlanes::Ready(composite, zmap)
                }
                Err(lines) => RowPlanes::Refused(lines),
            });
        }
        self.state.canvas_dirty = true;
        self.refresh_result_previews();
        if self.state.mode == ShellMode::Editor {
            self.leave_editor_if_unfit();
        } else if self.state.active().is_some_and(ProjectTab::on_ops_row) {
            self.ensure_edit_session();
        }
        if let Some(index) = self.tab_index(tab_id) {
            self.ensure_checkpoint_sources(index);
        }
        true
    }

    /// Decodes the picture of tab `index` with `render` on a spawned worker,
    /// parking the result for [`Self::settle_thumbnails`]. A decode requested
    /// later for the same tab supersedes this one.
    fn request_thumbnail(
        &mut self,
        index: usize,
        render: impl FnOnce() -> Option<overlay::Thumbnail> + Send + 'static,
    ) {
        let tab = &mut self.state.projects[index];
        tab.thumbnail_generation += 1;
        let (tab_id, generation) = (tab.id, tab.thumbnail_generation);
        let slot = &mut self.state.thumbnails;
        slot.in_flight += 1;
        slot.started = true;
        let parked = Arc::clone(&slot.parked);
        let wake = completion_wake(&self.wake_sink, ShellEvent::ThumbnailsReady);
        std::thread::spawn(move || {
            let picture =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(render)).unwrap_or(None);
            {
                let _park = measurement_scope("gui_thumbnail_park");
                parked
                    .lock()
                    .expect("no thread panicked while holding the parked pictures")
                    .push((tab_id, generation, picture));
            }
            wake();
        });
    }

    /// Requests the picture of tab `index` from its own project: the stored
    /// composite of an opened one, the first frame of an unsaved one.
    fn request_tab_thumbnail(&mut self, index: usize) {
        let tab = &self.state.projects[index];
        match &tab.project {
            GuiProject::Opened(project) => {
                let path = project.path().to_path_buf();
                self.request_thumbnail(index, move || overlay::render_thumbnail_from_file(&path));
            }
            GuiProject::Unsaved(_) => {
                let first = tab.frames.first().cloned();
                self.request_thumbnail(index, move || {
                    overlay::render_thumbnail_from_frame(&first?, None)
                });
            }
        }
    }

    /// Applies the decoded pictures workers have parked: a picture lands only
    /// on a tab that still exists and whose newest request it answers; a
    /// failed decode keeps the previous picture and is not retried. Returns
    /// `true` once no decode is in flight. Never waits on a worker.
    pub fn settle_thumbnails(&mut self) -> bool {
        let parked = std::mem::take(
            &mut *self
                .state
                .thumbnails
                .parked
                .lock()
                .expect("no thread panicked while holding the parked pictures"),
        );
        self.state.thumbnails.in_flight -= parked.len();
        let mut stored = false;
        for (tab_id, generation, picture) in parked {
            if let Some(tab) = self.state.projects.iter_mut().find(|tab| tab.id == tab_id)
                && tab.thumbnail_generation == generation
                && let Some(picture) = picture
            {
                tab.thumbnail = Some(Arc::new(picture));
                stored = true;
            }
        }
        if stored {
            self.emit(ShellEvent::OverlayChanged);
        }
        self.state.thumbnails.in_flight == 0
    }

    /// Whether a picture decode started since the last call.
    pub fn take_thumbnails_started(&mut self) -> bool {
        std::mem::take(&mut self.state.thumbnails.started)
    }

    /// Whether a checkpoint render started since the last call.
    pub fn take_render_started(&mut self) -> bool {
        std::mem::take(&mut self.state.render.started)
    }

    /// The right pane's refusal text for the active tab's current row, one
    /// entry per line; empty while it shows, or is rendering, an image.
    pub fn composite_message_lines(&self) -> Vec<String> {
        match self.state.active().and_then(|tab| tab.row_planes.as_ref()) {
            Some(RowPlanes::Refused(lines)) => lines.clone(),
            _ => Vec::new(),
        }
    }

    /// Whether the active tab has a current position to export: a saved
    /// row, a held row (including in a never-saved tab), or a tab with
    /// unsealed edits over one -- exactly when its own `ProjectTab::fused`
    /// resolves.
    pub fn export_enabled(&self) -> bool {
        self.state.active().is_some_and(|tab| tab.fused().is_some())
    }

    /// A pointer event on a window's drag region. Only a left-button press
    /// starts the native move, and it starts it before this returns.
    pub fn window_drag_pointer(&self, target: WindowTarget, button: Button, down: bool) {
        if button == Button::Left
            && down
            && let Some(drag) = &self.native_drag
        {
            drag(target);
        }
    }

    pub fn window_minimize(&self) {
        self.emit(ShellEvent::WindowMinimizeRequested);
    }

    /// Sends native chrome to its owning window. Main-window calls retain
    /// their existing stateful events; the detached window is always native.
    pub fn window_chrome(&mut self, target: WindowTarget, intent: WindowChromeIntent) {
        match target {
            WindowTarget::Main => match intent {
                WindowChromeIntent::Minimize => self.window_minimize(),
                WindowChromeIntent::ToggleMaximize => self.window_maximize_toggle(),
            },
            WindowTarget::Comparison => self.emit(ShellEvent::WindowChrome { target, intent }),
        }
    }

    /// The window controls' maximize glyph reads this back
    /// (`AppWindow::window-maximized`, wired in `src/bridge.rs`), so it
    /// looks different maximized than not.
    pub fn maximized(&self) -> bool {
        self.state.maximized
    }

    pub fn window_maximize_toggle(&mut self) {
        self.state.maximized = !self.state.maximized;
        self.emit(ShellEvent::WindowMaximizeToggled(self.state.maximized));
    }

    /// Quits the window. A moving rail raises [`Self::rail_close_open`] first,
    /// over a tab close, fuse, restore or checkpoint delete question too, and
    /// in place of the series stop question. At
    /// rest those, the Live stack tab's close question included, ignore the close, and a tab that would lose work raises
    /// [`Self::pending_quit_copy`]. A no-op while the quit or rail question is
    /// open or `Save all and quit` writes; a running export holds the close.
    pub fn window_close(&mut self) {
        if self.state.export.quit_waiting {
            return;
        }
        if self.state.export.in_flight.is_some() {
            self.state.export.quit_waiting = true;
            self.emit(ShellEvent::ProjectsChanged);
            return;
        }
        if self.state.pending_quit
            || self.state.pending_rail_close
            || self.state.save.then == AfterSave::Quit
        {
            return;
        }
        if self.rig.rail_moving() {
            // The rail question replaces the series question, which paints
            // above it.
            self.state.pending_series_stop = false;
            self.state.pending_rail_close = true;
            self.emit(ShellEvent::ProjectsChanged);
            return;
        }
        if self.state.pending_close.is_some()
            || self.state.pending_fuse.is_some()
            || self.state.pending_restore.is_some()
            || self.state.pending_checkpoint_delete.is_some()
            || self.state.pending_live_close
        {
            return;
        }
        self.close_or_ask_quit();
    }

    /// Closes the window, or asks first when a tab would lose work.
    fn close_or_ask_quit(&mut self) {
        if !self.state.projects.iter().any(ProjectTab::quit_loses_work) {
            self.request_window_close();
        } else {
            self.state.pending_quit = true;
            self.emit(ShellEvent::ProjectsChanged);
        }
    }

    /// Whether a window close waits on the question to stop the moving rail.
    /// A move that ends meanwhile leaves the question open.
    pub fn rail_close_open(&self) -> bool {
        self.state.pending_rail_close
    }

    /// The rail question's Cancel and ×: the window stays open and the rail
    /// keeps moving.
    pub fn rail_close_cancelled(&mut self) {
        self.state.pending_rail_close = false;
        self.emit(ShellEvent::ProjectsChanged);
    }

    /// `Stop rail and quit`: stops a running capture, move, sweep or
    /// connection test, leaving the rig open, drops a tab close, fuse,
    /// restore, checkpoint delete or test-running question unanswered, then
    /// closes or raises the quit question. A no-op while the rail question is
    /// closed.
    pub fn rail_close_confirmed(&mut self) {
        if !std::mem::take(&mut self.state.pending_rail_close) {
            return;
        }
        self.stop_jog();
        // The quit question covers every tab and shares the other questions'
        // dialog and answers, so none of them stays under it.
        self.state.pending_close = None;
        self.state.pending_fuse = None;
        self.state.pending_restore = None;
        self.state.pending_checkpoint_delete = None;
        self.state.pending_test_close = false;
        self.state.pending_live_close = false;
        self.emit(ShellEvent::ProjectsChanged);
        self.close_or_ask_quit();
    }

    /// Opens the export modal for the active tab's current position:
    /// `tab.edit` with unsealed ops, else its selected held row, else its
    /// selected saved row -- the same precedence row-selection locking
    /// already relies on (`ProjectTab::edit` is cleared on any row
    /// change). A no-op with nothing to export.
    pub fn checkpoint_export_requested(&mut self) {
        let Some(tab) = self.state.active() else {
            return;
        };
        let Some(dialog) = export_dialog_for(tab, &self.state.export_choice) else {
            return;
        };
        self.state.export_dialog = Some(dialog);
        self.emit(ShellEvent::CheckpointExportRequested);
    }

    /// Closes the export modal without writing anything -- its own Cancel.
    pub fn cancel_export(&mut self) {
        if self.state.export_dialog.take().is_some() {
            self.emit(ShellEvent::CheckpointExportRequested);
        }
    }

    /// Confirms the open export modal: asks `pick` for a destination (the
    /// OS save dialog, `picker::pick_save_image`'s own pattern, mirroring
    /// [`Self::save_active_project`]), then starts the write on a worker.
    /// A no-op with no dialog open; the dialog stays exactly as it was when
    /// `pick` returns `None` (the user cancelled the save dialog).
    pub fn export_confirmed(&mut self, pick: impl FnOnce(&Path) -> Option<PathBuf>) {
        if let Some((tab_id, format, proposed)) = self.export_destination_request()
            && let Some(path) = pick(&proposed)
        {
            self.export_destination_chosen(tab_id, format, path);
        }
    }

    /// The first half of [`Self::export_confirmed`]: the exporting tab, the
    /// format and the destination to propose. `None` with no dialog open, and
    /// for a dialog past `Ready` or whose tab or source is gone -- these
    /// close or cancel the modal.
    pub fn export_destination_request(&mut self) -> Option<(u64, ExportFormat, PathBuf)> {
        let dialog = self.state.export_dialog.as_ref()?;
        if !matches!(dialog.stage, ExportStage::Ready) {
            // Reached only for the writing state: its confirm button is
            // dimmed but still clickable, so this closes the modal rather
            // than starting a second write. The refused state's confirm is
            // routed to `export_locate_frames` before this method is ever
            // called.
            self.cancel_export();
            return None;
        }
        let tab_id = dialog.tab_id;
        let format = dialog.choice.format;
        let proposed = self
            .state
            .projects
            .iter()
            .find(|t| t.id == tab_id)
            .filter(|tab| export_source_for(tab).is_some())
            .map(|tab| export_proposed_path(tab, format));
        if proposed.is_none() {
            self.state.export_dialog = None;
        }
        Some((tab_id, format, proposed?))
    }

    /// The second half of [`Self::export_confirmed`]: starts the write to
    /// `path`. Does nothing unless the modal is still the one that asked --
    /// open on `tab_id`, `Ready` and on `format` -- since the chooser stays
    /// live while the save dialog is up.
    pub fn export_destination_chosen(&mut self, tab_id: u64, format: ExportFormat, path: PathBuf) {
        let Some(dialog) = self.state.export_dialog.as_ref() else {
            return;
        };
        if dialog.tab_id != tab_id
            || !matches!(dialog.stage, ExportStage::Ready)
            || dialog.choice.format != format
        {
            return;
        }
        let choice = dialog.choice.clone();
        let Some(source) = self
            .state
            .projects
            .iter()
            .find(|t| t.id == tab_id)
            .and_then(export_source_for)
        else {
            self.state.export_dialog = None;
            return;
        };
        if let Some(dialog) = self.state.export_dialog.as_mut() {
            dialog.stage = ExportStage::Writing;
            dialog.destination = Some(path.clone());
        }
        self.start_export(tab_id, source, path, &choice);
        self.emit(ShellEvent::CheckpointExportRequested);
    }

    /// The refused export modal's own `Find frames…`: verifies `folder`
    /// against the exporting tab's recorded sources the same way the
    /// missing-sources notice does ([`Self::locate_sources_notice`]), so
    /// [`Self::settle_locate`] can re-attempt the export once they resolve.
    /// `None` with no refused export dialog open, or while a previous
    /// verification is still running.
    pub fn export_locate_frames(&mut self, folder: PathBuf) -> Option<std::thread::JoinHandle<()>> {
        let dialog = self.state.export_dialog.as_ref()?;
        if !matches!(dialog.stage, ExportStage::Refused { locate: true, .. }) {
            return None;
        }
        let tab_id = dialog.tab_id;
        self.locate_frames(entry::LocateTarget::Tab(tab_id), folder)
    }

    /// Re-attempts a refused export at the same destination path once
    /// `Find frames…` ([`Self::export_locate_frames`]) has resolved
    /// `tab_id`'s sources. Closes the modal instead if the tab, its current
    /// position or the destination it started from is gone by the time this
    /// runs.
    fn retry_export(&mut self, tab_id: u64) {
        let Some((destination, choice)) = self
            .state
            .export_dialog
            .as_ref()
            .and_then(|dialog| Some((dialog.destination.clone()?, dialog.choice.clone())))
        else {
            return;
        };
        let Some(tab) = self.state.projects.iter().find(|t| t.id == tab_id) else {
            self.state.export_dialog = None;
            return;
        };
        let Some(source) = export_source_for(tab) else {
            self.state.export_dialog = None;
            return;
        };
        if let Some(dialog) = self.state.export_dialog.as_mut() {
            dialog.stage = ExportStage::Writing;
        }
        self.start_export(tab_id, source, destination, &choice);
        self.emit(ShellEvent::CheckpointExportRequested);
    }

    /// Starts `source`'s export to `path` on a spawned worker, parking the
    /// result for [`Self::settle_export`]. Always starts a fresh outcome
    /// slot: a worker left running past its own dialog's Cancel keeps
    /// writing, but a later export's `settle_export` reads only the slot its
    /// own worker was handed, never a still-running one's stale result.
    fn start_export(
        &mut self,
        tab_id: u64,
        source: job::ExportSource,
        path: PathBuf,
        choice: &ExportChoice,
    ) {
        let (options, metadata) = (choice.options(), choice.metadata_options());
        self.state.export.in_flight = Some(tab_id);
        self.apply_analytics_priority();
        self.refresh_result_previews();
        self.state.export.started = true;
        self.state.export.outcome = Arc::new(Mutex::new(None));
        let outcome = Arc::clone(&self.state.export.outcome);
        let develop_root = self.scratch_root().join("developed");
        let wake = completion_wake(&self.wake_sink, ShellEvent::ExportReady);
        std::thread::spawn(move || {
            let result = job::export_outcome(std::panic::catch_unwind(|| {
                job::export_position(source, &path, &options, &metadata, &develop_root)
            }));
            {
                let _park = measurement_scope("gui_export_park");
                *outcome
                    .lock()
                    .expect("no thread panicked while holding the export outcome") = Some(result);
            }
            wake();
        });
    }

    /// Picks up a settled export worker: closes the modal on success, or
    /// moves it into its refused state with the cause. `false` while still
    /// writing.
    pub fn settle_export(&mut self) -> bool {
        let Some(outcome) = self
            .state
            .export
            .outcome
            .lock()
            .expect("no thread panicked while holding the export outcome")
            .take()
        else {
            return self.state.export.in_flight.is_none();
        };
        self.state.export.in_flight = None;
        let quit_waiting = std::mem::take(&mut self.state.export.quit_waiting);
        self.apply_analytics_priority();
        self.refresh_result_previews();
        let written = outcome.is_ok();
        match outcome {
            Ok(()) => {
                if let Some(dialog) = self.state.export_dialog.take() {
                    self.remember_export_choice(dialog.choice);
                }
            }
            Err(job::ExportRefusal { lines, locate }) => {
                if let Some(dialog) = self.state.export_dialog.as_mut() {
                    dialog.stage = ExportStage::Refused { lines, locate };
                }
            }
        }
        self.emit(ShellEvent::CheckpointExportRequested);
        if quit_waiting && written {
            self.window_close();
        }
        true
    }

    /// Whether an export write started since the last call.
    pub fn take_export_started(&mut self) -> bool {
        std::mem::take(&mut self.state.export.started)
    }

    /// Whether a refused export modal offers `Find frames…`.
    pub fn export_can_locate(&self) -> bool {
        matches!(
            self.state.export_dialog.as_ref().map(|d| &d.stage),
            Some(ExportStage::Refused { locate: true, .. })
        )
    }

    /// The open modal's format, TIFF while it is closed.
    pub fn export_format(&self) -> ExportFormat {
        self.state
            .export_dialog
            .as_ref()
            .map_or_else(|| ExportChoice::default().format, |d| d.choice.format)
    }

    /// The open modal's settings section; `None` when it is closed.
    pub fn export_view(&self) -> Option<ExportView> {
        let dialog = self.state.export_dialog.as_ref()?;
        Some(dialog.choice.view(dialog.open_menu.as_deref()))
    }

    /// Switches the ready modal to the format `label` names.
    pub fn export_select_format(&mut self, label: &str) {
        if let Some(dialog) = self.ready_export_dialog()
            && let Some(format) = export_settings::FORMATS
                .into_iter()
                .find(|f| f.id().eq_ignore_ascii_case(label))
        {
            dialog.choice.format = format;
            dialog.open_menu = None;
        }
    }

    /// Opens the list of descriptor `id`, or closes it when already open.
    pub fn export_toggle_menu(&mut self, id: &str) {
        if let Some(dialog) = self.ready_export_dialog() {
            let already = dialog.open_menu.as_deref() == Some(id);
            dialog.open_menu = (!already).then(|| id.to_string());
        }
    }

    /// Sets the enum descriptor `id` to its variant `variant_id`.
    pub fn export_choose(&mut self, id: &str, variant_id: &str) {
        self.set_export_value(id, ParamValue::Enum(variant_id.to_string()));
    }

    /// [`Self::export_choose`] for a control that names its variant by
    /// label.
    pub fn export_choose_label(&mut self, id: &str, label: &str) {
        let variant = self.export_view().and_then(|view| {
            let row = view.rows.into_iter().find(|r| r.id == id)?;
            let at = row.choices.iter().position(|c| c == label)?;
            row.choice_ids.get(at).cloned()
        });
        if let Some(variant) = variant {
            self.export_choose(id, &variant);
        }
    }

    /// Moves the JPEG quality slider to `fraction` of its range.
    pub fn export_set_quality_fraction(&mut self, fraction: f32) {
        let Some(desc) = params_for(ExportFormat::Jpeg)
            .iter()
            .find(|d| d.id == "jpeg-quality")
        else {
            return;
        };
        self.set_export_value("jpeg-quality", slider_value(fraction, &desc.kind));
    }

    /// Flips the `Metadata` switch.
    pub fn export_toggle_metadata(&mut self) {
        if let Some(dialog) = self.ready_export_dialog() {
            dialog.choice.metadata = !dialog.choice.metadata;
        }
    }

    fn ready_export_dialog(&mut self) -> Option<&mut ExportDialog> {
        self.state
            .export_dialog
            .as_mut()
            .filter(|d| matches!(d.stage, ExportStage::Ready))
    }

    /// Writes one descriptor value into the selected format's options
    /// through core's validation; a value core refuses changes nothing.
    fn set_export_value(&mut self, id: &str, value: ParamValue) {
        let Some(dialog) = self.ready_export_dialog() else {
            return;
        };
        let mut values = dialog.choice.options().values();
        values.insert(id.to_string(), value);
        if let Ok(options) = ExportOptions::from_values(dialog.choice.format, &values) {
            dialog.choice.set_options(options);
        }
        dialog.open_menu = None;
    }

    /// Keeps `choice` for the next modal and saves it when a config
    /// directory is installed; a failed save is logged, never an error.
    fn remember_export_choice(&mut self, choice: ExportChoice) {
        if let Some(dir) = &self.state.config_dir
            && let Err(e) = export_settings::save(dir, &choice)
        {
            tracing::warn!(error = %e, "the export choice could not be saved");
        }
        self.state.export_choice = choice;
    }

    /// Installs the export choice loaded at startup.
    pub fn install_export_choice(&mut self, choice: ExportChoice) {
        self.state.export_choice = choice;
    }

    /// Whether the export modal is open.
    pub fn export_open(&self) -> bool {
        self.state.export_dialog.is_some()
    }

    /// The open export modal's own context line, already composed for its
    /// row -- `None` when it is closed.
    pub fn export_copy(&self) -> Option<&str> {
        Some(self.state.export_dialog.as_ref()?.context.as_str())
    }

    /// The open export modal's own stage: `"ready"` / `"writing"` /
    /// `"refused"` -- `"ready"` (the harmless default) when it is closed.
    pub fn export_stage(&self) -> &'static str {
        match self.state.export_dialog.as_ref().map(|d| &d.stage) {
            Some(ExportStage::Ready) | None => "ready",
            Some(ExportStage::Writing) => "writing",
            Some(ExportStage::Refused { .. }) => "refused",
        }
    }

    /// The export modal's refusal text, one entry per line; empty unless
    /// its last write refused.
    pub fn export_refusal_lines(&self) -> &[String] {
        match self.state.export_dialog.as_ref().map(|d| &d.stage) {
            Some(ExportStage::Refused { lines, .. }) => lines,
            _ => &[],
        }
    }

    /// Whether a close is held back until the export in flight has settled.
    pub fn close_waits_for_export(&self) -> bool {
        self.state.export.quit_waiting
    }

    /// A pane can leave the main window only while both panes are docked.
    pub fn undock_enabled(&self, _pane: PaneSource) -> bool {
        self.state.detached.is_none()
    }

    /// The pane currently outside the main window, if any.
    pub fn detached_pane(&self) -> Option<PaneSource> {
        self.state.detached
    }

    /// The active tab's frame count, once a project is open -- the
    /// index-scale uniform (`crate::gpu_canvas`'s render path) is derived
    /// from this. `None` while "+" is selected.
    pub fn frame_count(&self) -> Option<u32> {
        self.state
            .active()
            .map(|tab| entry::tab_frame_count(&tab.project))
    }

    /// Sends a pane out once. A second request would leave no pane in the
    /// main window, so it is ignored.
    pub fn undock_requested(&mut self, pane: PaneSource) {
        if self.state.detached.is_some() {
            return;
        }
        self.state.detached = Some(pane);
        self.emit(ShellEvent::PaneUndockRequested(pane));
    }

    /// Docks `pane` back when its detached window closes. Repeated close
    /// signals are harmless.
    pub fn undocked_window_closed(&mut self, pane: PaneSource) {
        if self.state.detached == Some(pane) {
            self.state.detached = None;
            self.emit(ShellEvent::PaneDocked(pane));
        }
    }

    /// Installs the input table `input_config::load` resolved -- called
    /// once at startup, before any gesture is dispatched.
    pub fn install_input_table(&mut self, table: InputTable) {
        self.state.input.table = table;
    }

    /// Installs the provenance line and one line per problem that
    /// `input_config::load` (or the defaults write) reported.
    pub fn install_input_source(
        &mut self,
        provenance: &crate::input_config::Provenance,
        problems: &[crate::input_config::ConfigError],
    ) {
        let line = match provenance {
            crate::input_config::Provenance::Defaults => BUILT_IN_BINDINGS_LINE.to_string(),
            crate::input_config::Provenance::File { overridden, .. } => match overridden {
                0 => String::new(),
                1 => "1 shortcut changed.".to_string(),
                n => format!("{n} shortcuts changed."),
            },
        };
        let problems = problems.iter().map(ToString::to_string).collect();
        self.state.input.source = Some((line, problems));
    }

    /// Applies `event` ([`Self::apply_action`]) and raises
    /// [`ShellEvent::Input`].
    fn emit_action(&mut self, event: ActionEvent) {
        let acted = Instant::now();
        self.job.last_canvas_action = Some(acted);
        if let Some(previews) = &self.previews {
            previews.hold_until(acted + job::INTERACTION_QUIET);
        }
        self.apply_analytics_priority();
        if let Some(control) = &self.job.control {
            control.set_admission_cap(Some(job::interactive_cap()));
        }
        self.apply_action(&event);
        self.emit(ShellEvent::Input(event));
    }

    /// The viewport half of dispatch: `ZoomAtCursor`
    /// spends the wheel's accumulated delta into ladder steps about the
    /// cursor; `PanHorizontal` and the drag-driven `Pan` both read straight
    /// into [`crate::viewport::Viewport::pan_by`]. The editor half: the two
    /// brush wheels, undo/redo, the pipette's click and the paint drag.
    fn apply_action(&mut self, event: &ActionEvent) {
        match *event {
            ActionEvent::Fired {
                action: Action::ZoomAtCursor,
                steps,
            } => {
                let _scope = measurement_scope("gui_action_zoom");
                self.zoom_wheel(steps);
            }
            ActionEvent::Fired {
                action: Action::PanHorizontal,
                steps,
            } => {
                let _scope = measurement_scope("gui_action_pan");
                self.pan_viewport(steps, 0.0);
            }
            ActionEvent::Update {
                action: Action::Pan,
                dx,
                dy,
            } => {
                let _scope = measurement_scope("gui_action_pan");
                self.pan_viewport(dx, dy);
            }
            ActionEvent::Fired {
                action: Action::StepSourceFrame,
                steps,
            } => {
                let _scope = measurement_scope("gui_action_source_step");
                self.step_source_rows(steps);
            }
            ActionEvent::Fired {
                action: Action::BrushSize,
                steps,
            } => self.adjust_brush_size(steps),
            ActionEvent::Fired {
                action: Action::BrushSoftness,
                steps,
            } => self.adjust_brush_softness(steps),
            ActionEvent::Fired {
                action: Action::Undo,
                ..
            } => self.undo(),
            ActionEvent::Fired {
                action: Action::Redo,
                ..
            } => self.redo(),
            ActionEvent::Fired {
                action: Action::PickSourceUnderPointer,
                ..
            } => self.pick_source_under_pointer(),
            ActionEvent::Fired {
                action: Action::ToggleBrushPreview,
                ..
            } => self.toggle_brush_preview(),
            ActionEvent::Fired {
                action: Action::OpenFunctionSearch,
                ..
            } if !(self.calculator_open()
                || self.analytics_open()
                || self.function_search_open()) =>
            {
                self.open_function_search()
            }
            ActionEvent::Fired {
                action: Action::JogBack,
                ..
            } => self.jog_key(-1, false),
            ActionEvent::Fired {
                action: Action::JogForward,
                ..
            } => self.jog_key(1, false),
            ActionEvent::Fired {
                action: Action::JogBackFine,
                ..
            } => self.jog_key(-1, true),
            ActionEvent::Fired {
                action: Action::JogForwardFine,
                ..
            } => self.jog_key(1, true),
            ActionEvent::Fired {
                action: Action::BrushModeNormal,
                ..
            } => self.set_brush_mode(job::BrushMode::Normal),
            ActionEvent::Fired {
                action: Action::BrushModeLighten,
                ..
            } => self.set_brush_mode(job::BrushMode::Lighten),
            ActionEvent::Fired {
                action: Action::BrushModeDarken,
                ..
            } => self.set_brush_mode(job::BrushMode::Darken),
            ActionEvent::Fired {
                action: Action::BrushModeDetail,
                ..
            } => self.set_brush_mode(job::BrushMode::Detail),
            ActionEvent::Start {
                action: Action::Paint,
                x,
                y,
            } => self.paint_start(x, y),
            ActionEvent::Update {
                action: Action::Paint,
                dx,
                dy,
            } => self.paint_update(dx, dy),
            ActionEvent::End {
                action: Action::Paint,
            } => self.paint_end(),
            _ => {}
        }
    }

    /// Spends `steps` of `action`'s own wheel gesture into whole 60 px
    /// detents, anchored at the last known cursor position. The accumulator
    /// resets on a sign change and whenever `action` differs from the
    /// previous call's, so reversing direction, or switching from one
    /// wheel-bound action to another, never burns a leftover.
    fn wheel_detents(&mut self, action: Action, steps: f32) -> i32 {
        const DETENT: f32 = 60.0;
        if self.state.input.last_wheel_action != Some(action) {
            self.state.input.wheel_accum = 0.0;
            self.state.input.last_wheel_action = Some(action);
        }
        let accum = &mut self.state.input.wheel_accum;
        if *accum != 0.0 && accum.signum() != steps.signum() {
            *accum = 0.0;
        }
        *accum += steps;
        let mut detents = 0;
        while accum.abs() >= DETENT {
            let dir = if *accum > 0.0 { 1 } else { -1 };
            *accum -= DETENT * dir as f32;
            detents += dir;
        }
        detents
    }

    /// One ladder step per accumulated 60 px, about the last known cursor
    /// position.
    fn zoom_wheel(&mut self, steps: f32) {
        let Some((left, right)) = self.state.panes else {
            return;
        };
        let (pane, anchor) = self.anchor_pane();
        let gesture_pane = match pane {
            PaneSource::Frame => left,
            PaneSource::Composite => right,
        };
        let other_pane = match pane {
            PaneSource::Frame => right,
            PaneSource::Composite => left,
        };
        let detents = self.wheel_detents(Action::ZoomAtCursor, steps);
        let dir = detents.signum();
        let Some((image, Some(viewport))) = self.viewed_mut() else {
            return;
        };
        for _ in 0..detents.unsigned_abs() {
            viewport.zoom_steps_in(dir, anchor, image, gesture_pane, other_pane);
        }
    }

    /// `Ctrl + Wheel` over the canvas: steps the brush source through the
    /// selectable rows of the `Images` list, as the arrow keys and the list
    /// wheel do (see [`Self::select_adjacent_image_row`]), clamped at the
    /// list's ends. A no-op with no row on screen.
    fn step_source_rows(&mut self, steps: f32) {
        let panel = self.images_panel();
        let Some(from) = self.current_image_row(&panel) else {
            return;
        };
        // Negated: scrolling toward the user (positive `steps`) steps to an
        // earlier row, matching how the `Images` list itself scrolls.
        let detents = self.wheel_detents(Action::StepSourceFrame, -steps);
        if detents != 0 {
            self.step_image_rows(&panel, from, detents);
        }
    }

    /// A plain wheel over row `row` of the `Images` list: steps the source
    /// through the selectable rows in list order (see
    /// [`Self::select_adjacent_image_row`]) and returns `true`. Returns
    /// `false` and leaves the wheel to the list's own scrolling when the row
    /// is a heading or the hidden line, or no selectable row lies in the
    /// wheel's direction.
    pub fn images_list_wheel(&mut self, row: usize, steps: f32) -> bool {
        if steps == 0.0 {
            return false;
        }
        let panel = self.images_panel();
        let over_source = panel.rows.get(row).is_some_and(|row| {
            matches!(
                row.kind,
                images::RowKind::Frame | images::RowKind::Checkpoint
            )
        });
        // Positive `steps` steps to an earlier row (see `step_source_rows`).
        let step = if steps > 0.0 { -1 } else { 1 };
        let Some(from) = self.current_image_row(&panel) else {
            return false;
        };
        if !over_source || panel.next_selectable(from, step).is_none() {
            return false;
        }
        let detents = self.wheel_detents(Action::StepSourceFrame, -steps);
        self.step_image_rows(&panel, from, detents);
        true
    }

    /// The row of `panel` holding the brush source: the selected checkpoint
    /// or frame, else the selected frame's row; `None` while a collapsed
    /// group hides it.
    fn current_image_row(&self, panel: &images::ImagesModel) -> Option<usize> {
        panel
            .rows
            .iter()
            .position(|row| row.selected)
            .or_else(|| panel.row_of_frame(self.state.active()?.selected))
    }

    /// Moves the brush source `detents` selectable rows from row `from`
    /// (negative up), stopping at the list's end, and scrolls the landed row
    /// into view. A landed checkpoint row is chosen as a click does.
    fn step_image_rows(&mut self, panel: &images::ImagesModel, from: usize, detents: i32) {
        let step = detents.signum() as isize;
        let mut at = from;
        for _ in 0..detents.unsigned_abs() {
            match panel.next_selectable(at, step) {
                Some(next) => at = next,
                None => break,
            }
        }
        let row = panel.rows[at].clone();
        let (top, height) = (row.top, row.height);
        if at != from {
            self.select_row(row);
        }
        // Choosing a frame or checkpoint row moves only `selected` flags, so
        // `panel`'s geometry and preview rows still hold.
        self.scroll_rows_into_view(panel, top, height);
    }

    /// The active tab's fused image's shorter side -- `Size`'s ceiling.
    /// `1` with no active tab or nothing fused yet, so the log-scale slider
    /// formulas never divide by zero.
    fn brush_size_ceiling(&self) -> u32 {
        self.state
            .active()
            .and_then(fused_image_size)
            .map(|image| image.width.min(image.height))
            .unwrap_or(1)
    }

    /// `Shift + Wheel` in editor mode: one detent multiplies or divides
    /// `Size` by `2^(1/4)`, clamped to `1..=ceiling`.
    fn adjust_brush_size(&mut self, steps: f32) {
        if !self.function_available(FunctionId::BRUSH) {
            return;
        }
        let detents = self.wheel_detents(Action::BrushSize, steps);
        if detents == 0 {
            return;
        }
        let ceiling = self.brush_size_ceiling();
        let factor = 2f32.powf(0.25 * detents as f32);
        self.state.brush.size = (self.state.brush.size * factor).clamp(1.0, ceiling as f32);
        self.save_editor();
        self.emit(ShellEvent::EditorChanged);
    }

    /// The `BrushSoftness` wheel action: one detent moves `Soft` by 5 points,
    /// clamped to `0..=100`.
    fn adjust_brush_softness(&mut self, steps: f32) {
        if !self.function_available(FunctionId::BRUSH) {
            return;
        }
        let detents = self.wheel_detents(Action::BrushSoftness, steps);
        if detents == 0 {
            return;
        }
        self.state.brush.soft = (self.state.brush.soft + 5.0 * detents as f32).clamp(0.0, 100.0);
        self.save_editor();
        self.emit(ShellEvent::EditorChanged);
    }

    /// The editor toolbar's brush readout.
    pub fn brush_toolbar_view(&self) -> BrushToolbarView {
        let ceiling = self.brush_size_ceiling();
        let size = self.state.brush.size.clamp(1.0, ceiling as f32);
        BrushToolbarView {
            size,
            size_ceiling: ceiling,
            size_fraction: fraction_from_size(size, ceiling),
            soft: self.state.brush.soft,
            soft_fraction: self.state.brush.soft / 100.0,
            mode: self.state.brush.mode,
            opacity: self.state.brush.opacity,
            opacity_fraction: self.state.brush.opacity / 100.0,
            preview: self.state.brush.preview,
            picking: self.state.brush.picking,
            can_undo: self.edit_session().is_some_and(job::EditState::can_undo),
            can_redo: self.edit_session().is_some_and(job::EditState::can_redo),
            can_save_checkpoint: self.edit_session().is_some_and(|s| s.op_count() > 0),
        }
    }

    /// The brush cursor overlay's own view: extent and path commands built from the current brush
    /// size/softness scaled to on-screen px by the active tab's own viewport, the pipette's own
    /// preview colour -- the frame the overlay shows under the pointer while armed or while `Alt`
    /// is held, the selected source otherwise -- and projects that source point into both panes.
    /// `None` with no active tab, viewport or pane geometry, or while
    /// [`Self::canvas_blocked`] holds.
    pub fn brush_cursor_view(&self) -> Option<BrushCursorView> {
        if self.canvas_blocked() {
            return None;
        }
        let tab = self.state.active()?;
        let viewport = tab.viewport.as_ref()?;
        let (left, right) = self.state.panes?;
        let (radius, softness) = self.brush_radius_softness();
        let scale = viewport.scale() as f32;
        let paths = brush::cursor_paths(radius * scale, softness);
        let sources = tab.frames.len().max(1) as u32;
        let picking = self.state.brush.picking || self.state.input.alt_held;
        let hovered = picking
            .then(|| {
                let (pane, local) = self.anchor_pane();
                self.source_index_at(pane, local).ok().flatten()
            })
            .flatten();
        let chosen = || {
            self.source_checkpoint()
                .and_then(|key| tab.checkpoint_colour(&key))
                .unwrap_or_else(|| {
                    job::source_color(u16::try_from(tab.selected).unwrap_or(u16::MAX), sources)
                })
        };
        let pick_color = match hovered {
            Some(job::StrokeSource::Frame(n)) if n != job::NO_SOURCE => {
                job::source_color(n, sources)
            }
            Some(job::StrokeSource::Checkpoint(key)) if tab.lists_checkpoint(&key) => {
                tab.checkpoint_colour(&key).unwrap_or_else(chosen)
            }
            _ => chosen(),
        };
        let (active_pane, local) = self.anchor_pane();
        let source_point = viewport.to_source_in(local, self.pane_rect(active_pane)?);
        Some(BrushCursorView {
            extent: paths.extent,
            ring_commands: paths.ring,
            core_commands: paths.core,
            picking,
            pick_color,
            frame_position: viewport.from_source_in(source_point, left),
            composite_position: viewport.from_source_in(source_point, right),
            mode_tag: if picking {
                ""
            } else {
                match self.state.brush.mode {
                    job::BrushMode::Normal => "N",
                    job::BrushMode::Lighten => "L",
                    job::BrushMode::Darken => "D",
                    job::BrushMode::Detail => "T",
                }
            },
            tag_origin: paths.tag_origin,
            checkpoint_colour: self
                .source_checkpoint()
                .and_then(|key| tab.checkpoint_colour(&key)),
        })
    }

    /// The brush the preview layer would draw: the one-point stroke a press
    /// at the cursor's anchor would record. `None` with the preview off,
    /// outside the editor, while [`Self::brush_cursor_view`] is `None` or
    /// picking (the pipette armed or `Alt` held), and while the anchor's
    /// source point is off the image. During a live stroke it is the press's
    /// own spec, held from the press until the stroke's first painted region
    /// shows on the Composite and `None` from then until the release.
    pub fn brush_preview_spec(&self) -> Option<brush::BrushPreviewSpec> {
        if !self.state.brush.preview || self.mode() != ShellMode::Editor {
            return None;
        }
        if self.brush_cursor_view()?.picking {
            return None;
        }
        let tab = self.state.active()?;
        let edit = tab.edit.as_ref()?;
        if let Some(stroke) = &edit.stroke {
            return stroke.held_preview();
        }
        let (pane, local) = self.anchor_pane();
        let point = tab
            .viewport
            .as_ref()?
            .to_source_in(local, self.pane_rect(pane)?);
        let (radius, softness) = self.brush_radius_softness();
        let (mode, opacity) = self.brush_mode_opacity();
        let info = edit.info();
        press_preview(
            (info.width(), info.height()),
            point,
            radius,
            softness,
            mode,
            opacity,
        )
    }

    /// The Composite now shows the resident tiles as of `generation`: a live
    /// stroke's held preview ends once this reaches the generation its first
    /// painted region was installed at.
    pub fn composite_published(&mut self, generation: u64) {
        if let Some(stroke) = self
            .state
            .active_mut()
            .and_then(|tab| tab.edit.as_mut())
            .and_then(|edit| edit.stroke.as_mut())
        {
            stroke.composite_published(generation);
        }
    }

    /// The slider's own callback: `fraction` is `0.0..=1.0` along the
    /// logarithmic track.
    pub fn set_brush_size_fraction(&mut self, fraction: f32) {
        if !self.function_available(FunctionId::BRUSH) {
            return;
        }
        let ceiling = self.brush_size_ceiling();
        self.state.brush.size = size_from_fraction(fraction, ceiling);
        self.emit(ShellEvent::EditorChanged);
    }

    /// The slider's own callback: `fraction` is `0.0..=1.0` along the linear
    /// track.
    pub fn set_brush_softness_fraction(&mut self, fraction: f32) {
        if !self.function_available(FunctionId::BRUSH) {
            return;
        }
        self.state.brush.soft = fraction.clamp(0.0, 1.0) * 100.0;
        self.emit(ShellEvent::EditorChanged);
    }

    /// The opacity slider's own callback: `fraction` is `0.0..=1.0` along
    /// the track and lands on a whole percentage of at least 1, so the
    /// stroke it freezes is never fully transparent.
    pub fn set_brush_opacity_fraction(&mut self, fraction: f32) {
        if !self.function_available(FunctionId::BRUSH) {
            return;
        }
        self.state.brush.opacity = (fraction * 100.0).round().clamp(1.0, 100.0);
        self.emit(ShellEvent::EditorChanged);
    }

    /// Picks the brush's blend mode.
    pub fn set_brush_mode(&mut self, mode: job::BrushMode) {
        if !self.function_available(FunctionId::BRUSH) {
            return;
        }
        self.state.brush.mode = mode;
        self.save_editor();
        self.emit(ShellEvent::EditorChanged);
    }

    /// Saves the brush settings. The sliders call it when a drag ends, so a
    /// drag writes the file once rather than once per frame.
    pub fn commit_brush_settings(&mut self) {
        if !self.function_available(FunctionId::BRUSH) {
            return;
        }
        self.save_editor();
    }

    /// Opens `id`'s flyout, closes it when it is the one open, or switches
    /// from another function's. A muted function's flyout opens too, to show
    /// its reason.
    pub fn toggle_function_flyout(&mut self, id: FunctionId) {
        let open = &mut self.state.brush.open_flyout;
        *open = (*open != Some(id)).then_some(id);
        self.emit(ShellEvent::EditorChanged);
    }

    /// Closes the open flyout; nothing else changes.
    pub fn close_function_flyout(&mut self) {
        if self.state.brush.open_flyout.take().is_some() {
            self.emit(ShellEvent::EditorChanged);
        }
    }

    /// Whether the brush circle previews the stroke's result.
    pub fn brush_preview(&self) -> bool {
        self.state.brush.preview
    }

    /// Flips the brush preview for every tab and saves it.
    pub fn toggle_brush_preview(&mut self) {
        if !self.function_available(FunctionId::BRUSH) {
            return;
        }
        self.state.brush.preview = !self.state.brush.preview;
        self.save_editor();
        self.emit(ShellEvent::EditorChanged);
    }

    /// Toggles the pipette's armed state.
    pub fn toggle_pipette(&mut self) {
        if !self.function_available(FunctionId::Pipette) {
            return;
        }
        self.state.brush.picking = !self.state.brush.picking;
        self.emit(ShellEvent::EditorChanged);
    }

    /// A click on `id`'s chip body. On the tool in use it toggles that
    /// function's flyout; on another function it makes it the tool (Brush
    /// disarms the pipette, Pipette arms it) and leaves the open flyout as
    /// it is. Refused for an unavailable function.
    pub fn select_function(&mut self, id: FunctionId) {
        if !self.function_available(id) {
            return;
        }
        if id == self.selected_function() {
            self.toggle_function_flyout(id);
            return;
        }
        self.state.brush.picking = id == FunctionId::Pipette;
        self.emit(ShellEvent::EditorChanged);
    }

    /// The tool in use.
    fn selected_function(&self) -> FunctionId {
        if self.state.brush.picking {
            FunctionId::Pipette
        } else {
            FunctionId::BRUSH
        }
    }

    /// Whether `id` can be selected and its settings edited now.
    fn function_available(&self, id: FunctionId) -> bool {
        id.entry().availability(&self.editor_state()) == Availability::Available
    }

    /// The saved values of `id`'s settings, keyed by setting id; empty for a
    /// function without settings.
    fn function_values(&self, id: FunctionId) -> ParamValues {
        match id {
            FunctionId::BRUSH => {
                let brush = &self.state.brush;
                ParamValues::from([
                    ("size".to_string(), ParamValue::Float(f64::from(brush.size))),
                    (
                        "softness".to_string(),
                        ParamValue::Float(f64::from(brush.soft)),
                    ),
                    (
                        "opacity".to_string(),
                        ParamValue::Float(f64::from(brush.opacity)),
                    ),
                    (
                        "mode".to_string(),
                        ParamValue::Enum(brush_mode_id(brush.mode).to_string()),
                    ),
                    ("preview".to_string(), ParamValue::Bool(brush.preview)),
                ])
            }
            FunctionId::Pipette => ParamValues::new(),
        }
    }

    /// `id`'s settings as the flyout draws them: Brush's Size runs over 1 to
    /// the fused image's shorter side, as the toolbar slider does, and shows
    /// the size the toolbar shows. With nothing fused the declared range
    /// stays.
    fn function_view(&self, id: FunctionId) -> (Vec<settings_panel::ParamDesc>, ParamValues) {
        let mut descs = id.entry().settings();
        let mut values = self.function_values(id);
        let ceiling = self.brush_size_ceiling();
        if id == FunctionId::BRUSH && ceiling > 1 {
            for desc in descs.iter_mut().filter(|d| d.id == "size") {
                if let settings_panel::ParamKind::Float { max, .. } = &mut desc.kind {
                    *max = f64::from(ceiling);
                }
            }
            if let Some(ParamValue::Float(size)) = values.get_mut("size") {
                *size = size.clamp(1.0, f64::from(ceiling));
            }
        }
        (descs, values)
    }

    /// `id`'s chip; `open` is whether its flyout is showing.
    pub fn function_chip(&self, id: FunctionId, open: bool) -> ChipModel {
        let entry = id.entry();
        function_bar::chip_model(
            entry,
            entry.availability(&self.editor_state()),
            &self.function_view(id).1,
            self.selected_function(),
            open,
        )
    }

    /// The pinned functions' chips in registry order, then the temporary
    /// one; `open` follows the open flyout. While the search is unavailable
    /// every function has a chip. A temporary chip beside a full set of pins
    /// drops every chip's value text.
    pub fn function_chips(&self) -> Vec<ChipModel> {
        let bar = &self.state.function_bar;
        let (pinned, temporary) = if self.function_search_available() {
            (&bar.pinned[..], bar.temporary)
        } else {
            (&FunctionId::ALL[..], None)
        };
        let full = function_bar::full_bar(pinned.len(), temporary.is_some());
        pinned
            .iter()
            .map(|&id| (id, false))
            .chain(temporary.map(|id| (id, true)))
            .map(|(id, temporary)| {
                let chip = self.function_chip(id, self.state.brush.open_flyout == Some(id));
                ChipModel {
                    temporary,
                    value_text: if full { None } else { chip.value_text },
                    ..chip
                }
            })
            .collect()
    }

    /// Whether more functions are registered than the bar holds, so the
    /// search, its field and the pin controls are shown.
    pub fn function_search_available(&self) -> bool {
        FunctionId::ALL.len() > self.state.function_bar.capacity
    }

    /// Sets how many functions the bar holds before the search appears;
    /// the pin limit is unchanged.
    pub fn set_function_bar_capacity(&mut self, capacity: usize) {
        self.state.function_bar.capacity = capacity;
        self.emit(ShellEvent::EditorChanged);
    }

    /// Pins exactly `ids` (kept in registry order). A temporary function
    /// that becomes pinned stops being temporary.
    pub fn set_pinned_functions(&mut self, ids: &[FunctionId]) {
        self.apply_pins(ids);
        self.emit(ShellEvent::EditorChanged);
    }

    fn apply_pins(&mut self, ids: &[FunctionId]) {
        let bar = &mut self.state.function_bar;
        bar.pinned = FunctionId::ALL
            .into_iter()
            .filter(|id| ids.contains(id))
            .collect();
        if bar.temporary.is_some_and(|id| bar.pinned.contains(&id)) {
            bar.temporary = None;
        }
    }

    /// Pins `id` when unpinned and the bar has room, unpins it when pinned,
    /// and saves the pins. Unpinning the tool in use leaves its chip as the
    /// temporary one. The search stays open.
    pub fn toggle_function_pin(&mut self, id: FunctionId) {
        let bar = &self.state.function_bar;
        let Some(pins) = function_bar::toggle_pin(&bar.pinned, id) else {
            return;
        };
        let unpinned_in_use = bar.pinned.contains(&id) && id == self.selected_function();
        self.apply_pins(&pins);
        if unpinned_in_use {
            self.state.function_bar.temporary = Some(id);
        }
        self.save_function_pins();
        self.emit(ShellEvent::EditorChanged);
    }

    /// The search list's footer text.
    pub fn function_search_footer(&self) -> String {
        function_bar::pin_footer(self.state.function_bar.pinned.len())
    }

    /// Whether the function search is open.
    pub fn function_search_open(&self) -> bool {
        self.state.function_bar.search_open
    }

    /// Opens the function search with an empty query, closing the open
    /// flyout, the calculator and Analytics. Does nothing outside the editor
    /// or while the search is unavailable.
    pub fn open_function_search(&mut self) {
        if self.state.mode != ShellMode::Editor || !self.function_search_available() {
            return;
        }
        self.state.brush.open_flyout = None;
        self.close_calculator();
        self.close_analytics();
        let bar = &mut self.state.function_bar;
        bar.search_open = true;
        bar.search_query.clear();
        bar.search_highlight = None;
        self.emit(ShellEvent::EditorChanged);
    }

    /// Closes the function search; a no-op while closed.
    pub fn close_function_search(&mut self) {
        if std::mem::take(&mut self.state.function_bar.search_open) {
            self.emit(ShellEvent::EditorChanged);
        }
    }

    /// The text typed into the function search.
    pub fn function_search_query(&self) -> &str {
        &self.state.function_bar.search_query
    }

    /// The search query became `query`.
    pub fn function_search_edited(&mut self, query: &str) {
        let bar = &mut self.state.function_bar;
        bar.search_query = query.to_string();
        bar.search_highlight = None;
        self.emit(ShellEvent::EditorChanged);
    }

    /// Moves the keyboard selection `delta` rows through the filtered list,
    /// stopping at its ends; the first move from no selection lands on the
    /// first row. Does nothing while the search is closed or matches nothing.
    pub fn function_search_move_highlight(&mut self, delta: i32) {
        if !self.state.function_bar.search_open {
            return;
        }
        let Some(last) = self.function_search_ids().len().checked_sub(1) else {
            return;
        };
        let bar = &mut self.state.function_bar;
        let next = bar
            .search_highlight
            .map_or(0, |at| at.saturating_add_signed(delta as isize).min(last));
        if bar.search_highlight.replace(next) != Some(next) {
            self.emit(ShellEvent::EditorChanged);
        }
    }

    /// Opens the selected row of the open search as a click on it does, or
    /// the first match with no row selected. Does nothing while the search is
    /// closed or matches nothing.
    pub fn function_search_accept(&mut self) {
        if !self.state.function_bar.search_open {
            return;
        }
        let at = self.state.function_bar.search_highlight.unwrap_or(0);
        if let Some(&id) = self.function_search_ids().get(at) {
            self.function_search_chosen(id);
        }
    }

    /// The caps of the trigger that opens the search, empty while unbound.
    pub fn function_search_key_caps(&self) -> Vec<String> {
        self.state
            .input
            .table
            .editor_trigger(Action::OpenFunctionSearch)
            .map(|trigger| crate::input_map::key_caps(&trigger))
            .unwrap_or_default()
    }

    /// The ids of the rows matching the query, in list order.
    fn function_search_ids(&self) -> Vec<FunctionId> {
        self.function_search_groups()
            .into_iter()
            .flat_map(|group| group.rows)
            .map(|row| row.id)
            .collect()
    }

    /// The registered functions matching the search query, grouped.
    pub fn function_search_groups(&self) -> Vec<SearchGroup> {
        let state = self.editor_state();
        let pins = &self.state.function_bar.pinned;
        let rows = FunctionId::ALL
            .into_iter()
            .map(|id| {
                let entry = id.entry();
                let chip = self.function_chip(id, false);
                let reason = match entry.availability(&state) {
                    Availability::Available => None,
                    Availability::Unavailable { reason, .. } => Some(reason),
                };
                let key_caps = entry
                    .key(&self.state.input.table)
                    .map(|trigger| crate::input_map::key_caps(&trigger))
                    .unwrap_or_default();
                let row = SearchRow {
                    id,
                    label: chip.label,
                    icon: chip.icon,
                    dot_diameter: chip.dot_diameter,
                    key_caps,
                    reason,
                    muted: chip.muted,
                    pinned: pins.contains(&id),
                    pin_enabled: function_bar::pin_enabled(pins, id),
                    highlighted: false,
                };
                (entry.group, row)
            })
            .collect();
        let mut groups = function_bar::search_groups(rows, &self.state.function_bar.search_query);
        if let Some(at) = self.state.function_bar.search_highlight
            && let Some(row) = groups.iter_mut().flat_map(|g| g.rows.iter_mut()).nth(at)
        {
            row.highlighted = true;
        }
        groups
    }

    /// The search chose `id`: the search closes and `id`'s flyout opens,
    /// under its pinned chip or under a temporary chip that replaces any
    /// other. The tool in use stays; a muted function's flyout shows its
    /// reason.
    pub fn function_search_chosen(&mut self, id: FunctionId) {
        let bar = &mut self.state.function_bar;
        bar.search_open = false;
        if !bar.pinned.contains(&id) {
            bar.temporary = Some(id);
        }
        self.state.brush.open_flyout = Some(id);
        self.emit(ShellEvent::EditorChanged);
    }

    /// The open flyout, if any.
    pub fn open_flyout(&self) -> Option<FlyoutModel> {
        self.state
            .brush
            .open_flyout
            .map(|id| self.function_flyout(id))
    }

    /// The open flyout's function and descriptor of `setting`, or `None`
    /// with no flyout open, the function unavailable or no such setting.
    fn open_flyout_setting(
        &self,
        setting: &str,
    ) -> Option<(FunctionId, settings_panel::ParamDesc)> {
        let id = self.state.brush.open_flyout?;
        if !self.function_available(id) {
            return None;
        }
        let desc = self
            .function_view(id)
            .0
            .into_iter()
            .find(|d| d.id == setting)?;
        Some((id, desc))
    }

    /// A slider of the open flyout moved to `fraction` along its track.
    pub fn flyout_fraction_changed(&mut self, setting: &str, fraction: f32) {
        let Some((id, desc)) = self.open_flyout_setting(setting) else {
            return;
        };
        if !matches!(
            desc.kind,
            settings_panel::ParamKind::Float { .. } | settings_panel::ParamKind::Int { .. }
        ) {
            return;
        }
        let value = settings_panel::slider_value(fraction, &desc.kind);
        self.set_function_value(id, setting, &value);
        self.emit(ShellEvent::EditorChanged);
    }

    /// A slider of the open flyout was released: saves the function's
    /// settings once rather than once per drag frame.
    pub fn flyout_committed(&mut self, setting: &str) {
        if self.open_flyout_setting(setting).is_some() {
            self.save_editor();
        }
    }

    /// A button group of the open flyout chose the variant labelled `label`.
    pub fn flyout_choice_selected(&mut self, setting: &str, label: &str) {
        let Some((id, desc)) = self.open_flyout_setting(setting) else {
            return;
        };
        let settings_panel::ParamKind::Enum { variants } = &desc.kind else {
            return;
        };
        let Some(variant) = variants.iter().find(|v| v.label == label) else {
            return;
        };
        self.set_function_value(id, setting, &ParamValue::Enum(variant.id.clone()));
        self.save_editor();
        self.emit(ShellEvent::EditorChanged);
    }

    /// A switch of the open flyout was flipped.
    pub fn flyout_toggled(&mut self, setting: &str) {
        let Some((id, desc)) = self.open_flyout_setting(setting) else {
            return;
        };
        if desc.kind != settings_panel::ParamKind::Bool {
            return;
        }
        let on = self
            .function_values(id)
            .get(setting)
            .and_then(ParamValue::as_bool)
            .unwrap_or_default();
        self.set_function_value(id, setting, &ParamValue::Bool(!on));
        self.save_editor();
        self.emit(ShellEvent::EditorChanged);
    }

    /// Writes one saved value of `id`'s settings into the state the keys and
    /// the wheel write; a value of the wrong shape or an unknown setting is
    /// ignored.
    fn set_function_value(&mut self, id: FunctionId, setting: &str, value: &ParamValue) {
        match id {
            FunctionId::BRUSH => {
                let brush = &mut self.state.brush;
                match setting {
                    "size" => {
                        if let Some(size) = value.as_f64() {
                            brush.size = size as f32;
                        }
                    }
                    "softness" => {
                        if let Some(soft) = value.as_f64() {
                            brush.soft = soft as f32;
                        }
                    }
                    "opacity" => {
                        if let Some(opacity) = value.as_f64() {
                            brush.opacity = opacity as f32;
                        }
                    }
                    "mode" => {
                        if let Some(mode) = value.as_enum().and_then(brush_mode_from_id) {
                            brush.mode = mode;
                        }
                    }
                    "preview" => {
                        if let Some(preview) = value.as_bool() {
                            brush.preview = preview;
                        }
                    }
                    _ => {}
                }
            }
            FunctionId::Pipette => {}
        }
    }

    /// `id`'s flyout: its settings, key and, while unavailable, the notice.
    pub fn function_flyout(&self, id: FunctionId) -> FlyoutModel {
        let entry = id.entry();
        let (descs, values) = self.function_view(id);
        function_bar::flyout_model(
            entry,
            entry.availability(&self.editor_state()),
            &self.state.input.table,
            &descs,
            &values,
        )
    }

    /// The brush's radius and softness in the storage units core's retouch
    /// ops take -- the one conversion point from the toolbar's display
    /// conventions.
    fn brush_radius_softness(&self) -> (f32, f32) {
        let ceiling = self.brush_size_ceiling();
        let size = self.state.brush.size.clamp(1.0, ceiling as f32);
        (size / 2.0, self.state.brush.soft / 100.0)
    }

    /// The brush's blend mode and opacity in the storage units core's
    /// retouch ops take (`opacity` as a fraction of one).
    fn brush_mode_opacity(&self) -> (job::BrushMode, f32) {
        (self.state.brush.mode, self.state.brush.opacity / 100.0)
    }

    /// `Ctrl + Z`: steps the active tab's pending strokes back one op and
    /// queues the region it returns for rendering. Ignored while a
    /// stroke is live.
    pub fn undo(&mut self) {
        self.undo_or_redo(job::EditState::undo, false);
    }

    /// `Ctrl + Shift + Z`: re-applies the most recently undone op and
    /// queues the region it returns for rendering. Ignored while a
    /// stroke is live.
    pub fn redo(&mut self) {
        self.undo_or_redo(job::EditState::redo, true);
    }

    /// Shared by [`Self::undo`]/[`Self::redo`]: `step` is whichever of the
    /// two returns `Some` (`None` inside meaning nothing visibly changed) or
    /// `None` when there was nothing to step. A no-op while a stroke is
    /// live.
    fn undo_or_redo(
        &mut self,
        step: fn(&mut job::EditState) -> Option<Option<job::Rect>>,
        redo: bool,
    ) {
        let wake = self.region_render_wake();
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let was_unsaved = tab.unsaved();
        let Some(edit) = tab.edit.as_mut() else {
            return;
        };
        if edit.stroke.is_some() {
            return;
        }
        let Some(region) = step(edit) else {
            return;
        };
        if let Some(region) = region {
            let _action = measurement_scope(if redo {
                "gui_action_redo"
            } else {
                "gui_action_undo"
            });
            edit.queue_undo_or_redo(region, redo, &wake);
        }
        if tab.unsaved() != was_unsaved {
            self.emit(ShellEvent::ProjectsChanged);
        }
        self.emit(ShellEvent::EditorChanged);
    }

    /// The source the overlay shows under `local` (pane-local coordinates):
    /// the latest stroke covering the pixel by more than half (a frame or a
    /// checkpoint, hidden-but-kept ones included), else the stored Z-Map's
    /// frame. `None` off the image or with nothing to read; callers decide
    /// what `NO_SOURCE` and an unlisted checkpoint mean to them.
    fn source_index_at(
        &self,
        pane: PaneSource,
        local: (f32, f32),
    ) -> Result<Option<job::StrokeSource>, job::RetouchError> {
        let Some(tab) = self.state.active() else {
            return Ok(None);
        };
        let (Some(viewport), Some(rect), Some(edit)) = (
            tab.viewport.as_ref(),
            self.pane_rect(pane),
            tab.edit.as_ref(),
        ) else {
            return Ok(None);
        };
        let (sx, sy) = viewport.to_source_in(local, rect);
        let info = edit.info();
        if sx < 0.0 || sy < 0.0 {
            return Ok(None);
        }
        let (x, y) = (sx.floor() as u32, sy.floor() as u32);
        if x >= info.width() || y >= info.height() {
            return Ok(None);
        }
        let ops = edit.drawn_ops();
        let pixel = job::Rect {
            x,
            y,
            width: 1,
            height: 1,
        };
        let conditions = if job::needs_mode_conditions(&ops, info, pixel) {
            let renders = tab.checkpoint_sources();
            let unrendered = ops.iter().any(|op| {
                matches!(op, job::Op::BrushStroke {
                    source: job::StrokeSource::Checkpoint(id),
                    ..
                } if !renders.contains_key(id))
                    && job::footprint(op, info)
                        .is_ok_and(|fp| fp.is_some_and(|fp| fp.intersect(pixel).is_some()))
            });
            match (&tab.origin, tab.origin_failed) {
                (Some(origin), false) if !unrendered => {
                    origin.conditions(&ops, info, pixel, std::num::NonZeroU32::MIN, renders)?
                }
                _ => return Ok(None),
            }
        } else {
            job::ModeConditions::default()
        };
        let top = job::top_source(&ops, info, x, y, &conditions, &|id| {
            tab.checkpoint_colour(id)
        })
        .cloned();
        Ok(top.or_else(|| edit.stored_source(x, y).map(job::StrokeSource::Frame)))
    }

    /// `Alt + click`, or the armed pipette's `Start`: reads the source the
    /// overlay shows under `local` (pane-local coordinates) and makes it the
    /// brush source: a frame, or a listed checkpoint as a click on its row
    /// does. `NO_SOURCE`, a hidden-but-kept checkpoint and a point off the
    /// image leave the source unchanged.
    fn pick_source_at(&mut self, pane: PaneSource, local: (f32, f32)) {
        self.start_origin_readers(true);
        let source = match self.source_index_at(pane, local) {
            Ok(Some(source)) => source,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, "the frame under the pointer could not be read");
                if let Some(tab) = self.state.active_mut() {
                    tab.origin_failed = true;
                }
                return;
            }
        };
        match source {
            job::StrokeSource::Frame(job::NO_SOURCE) => {}
            job::StrokeSource::Frame(frame) => self.select_frame(usize::from(frame)),
            job::StrokeSource::Checkpoint(key) => {
                if self
                    .state
                    .active()
                    .is_some_and(|tab| tab.lists_checkpoint(&key))
                {
                    self.choose_checkpoint_source(key);
                }
            }
        }
    }

    /// `Alt + click`: picks without arming the pipette.
    fn pick_source_under_pointer(&mut self) {
        if self.state.mode == ShellMode::Editor && !self.function_available(FunctionId::Pipette) {
            return;
        }
        let (pane, local) = self.anchor_pane();
        self.pick_source_at(pane, local);
    }

    /// `Paint`'s `Start`. With the pipette armed, this is a pick that also
    /// disarms it, and the rest of the drag is ignored (no
    /// [`job::EditState::stroke`] is opened, so [`Self::paint_update`] has
    /// nothing to push into). Otherwise, over either pane, opens a stroke at
    /// the pointer's source position, freezing the brush's source, radius and
    /// softness for the stroke. Both panes share one viewport, so the stroke
    /// is the same whichever pane the press lands in.
    fn paint_start(&mut self, x: f32, y: f32) {
        if self.state.brush.open_flyout.is_some() {
            self.close_function_flyout();
            return;
        }
        if !self.function_available(self.selected_function()) {
            return;
        }
        if self.state.brush.picking {
            let (pane, local) = self.anchor_pane();
            self.pick_source_at(pane, local);
            self.state.brush.picking = false;
            self.emit(ShellEvent::EditorChanged);
            return;
        }
        let hit = match self.state.input.explicit_pane {
            Some(pane) => self
                .pane_rect(pane)
                .is_some_and(|rect| x >= 0.0 && x <= rect.width && y >= 0.0 && y <= rect.height),
            None => self.pane_at(x, y).is_some(),
        };
        if !hit {
            return;
        }
        let (pane, local) = self.anchor_pane();
        let Some(rect) = self.pane_rect(pane) else {
            return;
        };
        let Some(source) = self.stroke_source() else {
            return;
        };
        let (radius, softness) = self.brush_radius_softness();
        let (mode, opacity) = self.brush_mode_opacity();
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let Some(viewport) = tab.viewport.as_ref() else {
            return;
        };
        let (sx, sy) = viewport.to_source_in(local, rect);
        let Some(edit) = tab.edit.as_mut() else {
            return;
        };
        let info = edit.info();
        let preview = press_preview(
            (info.width(), info.height()),
            (sx, sy),
            radius,
            softness,
            mode,
            opacity,
        );
        edit.stroke = Some(
            brush::LiveStroke::new(
                source,
                radius,
                softness,
                mode,
                opacity,
                sx as f32 - 0.5,
                sy as f32 - 0.5,
            )
            .with_preview(preview),
        );
        self.refresh_result_previews();
    }

    /// `Paint`'s `Update`: integrates a screen-space delta into the live
    /// stroke's image-space trace. A no-op with no live stroke (a pipette
    /// pick's drag, or a stroke that started outside both panes).
    fn paint_update(&mut self, dx: f32, dy: f32) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let Some(viewport) = tab.viewport.as_ref() else {
            return;
        };
        let scale = viewport.scale() as f32;
        let Some(stroke) = tab.edit.as_mut().and_then(|edit| edit.stroke.as_mut()) else {
            return;
        };
        stroke.push(dx / scale, dy / scale);
    }

    /// Called by every repaint before it reads anything else: takes the
    /// active tab's live stroke's newest segment, if any, and queues exactly
    /// that segment's footprint for rendering into the resident tiles: the
    /// path so far blended over the pre-stroke samples, from the segments that
    /// reach the footprint. A tick no worker has taken folds into the next
    /// one, so the ticks queued behind a busy worker render as one pass. One
    /// tick per repaint, never per motion event. A no-op with no live stroke
    /// or no motion since the last flush. Returns whether a tick was queued.
    pub fn flush_live_stroke(&mut self) -> bool {
        let wake = self.region_render_wake();
        let Some(tab) = self.state.active_mut() else {
            return false;
        };
        let Some(edit) = tab.edit.as_mut() else {
            return false;
        };
        let info = edit.info();
        let Some(stroke) = edit.stroke.as_mut() else {
            return false;
        };
        let Some(segment) = stroke.take_segment() else {
            return false;
        };
        let op = job::Op::BrushStroke {
            source: stroke.source().clone(),
            path: segment,
            radius: stroke.radius(),
            softness: stroke.softness(),
            mode: stroke.mode(),
            opacity: stroke.opacity(),
        };
        let region = job::footprint(&op, info)
            .expect("a live stroke's own points are pre-clamped to what validate accepts");
        let Some(region) = region else {
            return false;
        };
        let fields = EditSpanFields {
            stroke: stroke.id(),
            segment: stroke.segments_taken(),
            area: u64::from(region.width) * u64::from(region.height),
            ..EditSpanFields::default()
        };
        stroke.tick_rects.push(region);
        let _segment = measurement_scope_with_edit("gui_stroke_segment", fields);
        edit.queue_live_tick(region, fields, &wake);
        true
    }

    /// `Paint`'s `End`: flushes remaining motion, then appends the stroke's
    /// rounded trace unless its footprint is empty or off-image. The ticks have
    /// already rendered that path over every pixel it changes, so the release
    /// only drops the pre-stroke samples once they are installed; a press with
    /// no motion, which no tick painted, renders its own footprint.
    fn paint_end(&mut self) {
        self.flush_live_stroke();
        let wake = self.region_render_wake();
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let was_unsaved = tab.unsaved();
        let Some(edit) = tab.edit.as_mut() else {
            return;
        };
        let Some(stroke) = edit.stroke.take() else {
            return;
        };
        let stroke_id = stroke.id();
        let _release = measurement_scope_with_edit(
            "gui_stroke_release",
            EditSpanFields {
                stroke: stroke_id,
                segment: stroke.segments_taken(),
                ..EditSpanFields::default()
            },
        );
        let op = stroke.whole_op();
        let has_footprint = job::footprint(&op, edit.info()).ok().flatten().is_some();
        if !has_footprint {
            edit.end_drag(&[], Vec::new(), stroke_id, false, &wake);
            return;
        }
        let region = edit
            .append(op.clone())
            .expect("a live stroke's own points are pre-clamped to what validate accepts");
        edit.note_landed(stroke_id, stroke.path_so_far().len());
        // Only the stroke that lights the unsaved mark changes what the tab
        // strip and the project card show.
        let lit = !was_unsaved;
        if stroke.tick_rects.is_empty() {
            edit.end_drag(region.as_slice(), vec![op], stroke_id, true, &wake);
        } else {
            edit.end_drag(&[], Vec::new(), stroke_id, true, &wake);
        }
        if lit {
            self.emit(ShellEvent::ProjectsChanged);
        }
        self.emit(ShellEvent::EditorChanged);
    }

    /// A screen-pixel pan on either pane, constrained by both extents.
    fn pan_viewport(&mut self, dx: f32, dy: f32) {
        let Some((left, right)) = self.state.panes else {
            return;
        };
        let Some((image, Some(viewport))) = self.viewed_mut() else {
            return;
        };
        viewport.pan_by_two(dx, dy, image, left, right);
    }

    /// The last known cursor position, mapped into pane-local coordinates:
    /// subtract the rect of whichever pane contains it, and when it is over
    /// the gutter, the divider or outside both, clamp it into the nearer
    /// pane's rect. Both panes carry the same viewport, so which pane the
    /// cursor is in does not change the result, only where inside it.
    fn anchor_pane(&self) -> (PaneSource, (f32, f32)) {
        let (x, y) = self.state.input.last_pointer;
        if let Some(pane) = self.state.input.explicit_pane {
            return (pane, (x, y));
        }
        let Some((left, right)) = self.state.panes else {
            return (PaneSource::Frame, (x, y));
        };
        let (side, pane) = if self.state.detached != Some(PaneSource::Frame)
            && pane_contains(left, x, y)
        {
            (PaneSource::Frame, left)
        } else if self.state.detached != Some(PaneSource::Composite) && pane_contains(right, x, y) {
            (PaneSource::Composite, right)
        } else {
            match self.state.detached {
                Some(PaneSource::Frame) => (PaneSource::Composite, right),
                Some(PaneSource::Composite) => (PaneSource::Frame, left),
                None => {
                    let mid = (left.x + left.width + right.x) / 2.0;
                    if x < mid {
                        (PaneSource::Frame, left)
                    } else {
                        (PaneSource::Composite, right)
                    }
                }
            }
        };
        (
            side,
            (
                x.clamp(pane.x, pane.x + pane.width) - pane.x,
                y.clamp(pane.y, pane.y + pane.height) - pane.y,
            ),
        )
    }

    /// The pane whose rect contains `(x, y)`, left first; `None` over the
    /// gutter, the divider, outside both, or with no panes installed.
    fn pane_at(&self, x: f32, y: f32) -> Option<PaneRect> {
        let (left, right) = self.state.panes?;
        [left, right]
            .into_iter()
            .find(|&pane| pane_contains(pane, x, y))
    }

    fn pane_rect(&self, pane: PaneSource) -> Option<PaneRect> {
        let (left, right) = self.state.panes?;
        Some(match pane {
            PaneSource::Frame => left,
            PaneSource::Composite => right,
        })
    }

    /// Installs both panes' current geometry, pushed by `crates/ui/ui/shell/canvas.slint`'s
    /// five `out` properties (`src/bridge.rs`'s `canvas-resized` handler and
    /// `src/main.rs`'s startup push). Fits the viewport on the first call
    /// after a project opens (`open_project` cannot, having no pane rect of
    /// its own); every later call re-`resize`s it, so fit stays sticky.
    pub fn set_pane_geometry(&mut self, left: PaneRect, right: PaneRect) {
        if !valid_pane(left) || !valid_pane(right) {
            return;
        }
        match self.state.detached {
            Some(PaneSource::Frame) => self.state.composite_pane = Some(right),
            Some(PaneSource::Composite) => self.state.frame_pane = Some(left),
            None => {
                self.state.frame_pane = Some(left);
                self.state.composite_pane = Some(right);
            }
        }
        self.install_pane_geometry();
    }

    fn install_pane_geometry(&mut self) {
        let (Some(left), Some(right)) = (self.state.frame_pane, self.state.composite_pane) else {
            return;
        };
        self.state.panes = Some((left, right));
        let Some((image, slot)) = self.viewed_mut() else {
            return;
        };
        match slot {
            Some(viewport) => viewport.resize_two(image, left, right),
            None => *slot = Some(crate::viewport::fit_two(image, left, right)),
        }
    }

    /// Updates one pane while preserving the other window's last valid rect.
    pub fn set_pane_geometry_for(&mut self, pane: PaneSource, rect: PaneRect) {
        if !valid_pane(rect) {
            return;
        }
        match pane {
            PaneSource::Frame => self.state.frame_pane = Some(rect),
            PaneSource::Composite => self.state.composite_pane = Some(rect),
        }
        self.install_pane_geometry();
    }

    /// The image the canvas shows and its viewport slot: the live preview's
    /// while the Live stack tab is selected, else the active project tab's.
    /// `None` while neither has an image size.
    fn viewed(&self) -> Option<(ImageSize, Option<&Viewport>)> {
        if self.state.live_stack_selected {
            let live = self.state.live_stack.as_ref()?;
            return Some((preview_image(&live.planes()?), live.viewport.as_ref()));
        }
        let tab = self.state.active()?;
        Some((display_image(tab)?, tab.viewport.as_ref()))
    }

    /// [`Self::viewed`] with the slot open to change.
    fn viewed_mut(&mut self) -> Option<(ImageSize, &mut Option<Viewport>)> {
        if self.state.live_stack_selected {
            let live = self.state.live_stack.as_mut()?;
            return Some((preview_image(&live.planes()?), &mut live.viewport));
        }
        let tab = self.state.active_mut()?;
        Some((display_image(tab)?, &mut tab.viewport))
    }

    /// Fits the viewport the canvas shows when it has none yet and a pane
    /// geometry is known. A load settling, a tab switch or a preview's first
    /// write resizes nothing, so gets no [`Self::set_pane_geometry`] call of
    /// its own to fit it.
    pub fn fit_if_unfitted(&mut self) {
        let Some((left, right)) = self.state.panes else {
            return;
        };
        if let Some((image, slot @ None)) = self.viewed_mut() {
            *slot = Some(crate::viewport::fit_two(image, left, right));
        }
    }

    /// One ladder step in, about the pane's centre -- a button has no
    /// cursor.
    pub fn zoom_in(&mut self) {
        self.zoom_button(1);
    }

    /// One ladder step out, about the pane's centre.
    pub fn zoom_out(&mut self) {
        self.zoom_button(-1);
    }

    fn zoom_button(&mut self, dir: i32) {
        let Some((left, right)) = self.state.panes else {
            return;
        };
        let Some((image, Some(viewport))) = self.viewed_mut() else {
            return;
        };
        let centre = (left.width / 2.0, left.height / 2.0);
        viewport.zoom_steps_in(dir, centre, image, left, right);
    }

    /// `Fit`: shows the whole image, centred, in both panes.
    pub fn fit(&mut self) {
        let Some((left, right)) = self.state.panes else {
            return;
        };
        if let Some((image, slot)) = self.viewed_mut() {
            *slot = Some(crate::viewport::fit_two(image, left, right));
        }
    }

    /// The zoom cluster's readout string -- empty while the canvas shows no
    /// fitted viewport.
    pub fn zoom_readout(&self) -> String {
        self.viewed()
            .and_then(|(_, viewport)| viewport)
            .map(Viewport::readout)
            .unwrap_or_default()
    }

    /// Whether the shown viewport is at the ladder's minimum --
    /// fit-to-window with one step below it.
    pub fn at_min_zoom(&self) -> bool {
        let (Some((image, Some(viewport))), Some((left, right))) =
            (self.viewed(), self.state.panes)
        else {
            return false;
        };
        viewport.at_min_two(image, left, right)
    }

    /// Whether the shown viewport is at the ladder's maximum --
    /// 500 %, when fit does not already exceed it.
    pub fn at_max_zoom(&self) -> bool {
        let (Some((image, Some(viewport))), Some((left, right))) =
            (self.viewed(), self.state.panes)
        else {
            return false;
        };
        viewport.at_max_two(image, left, right)
    }

    /// The shown viewport's visible source rect and its pane-local
    /// projection over the left pane's image, for
    /// `crate::gpu_canvas::CanvasRenderer::redraw_frame` and the left
    /// `FFPane`'s placement properties. `None` while no tab is active, no
    /// image size is known (on the Live stack tab, before the preview's first
    /// write), or before the first pane geometry arrives.
    pub fn frame_draw(&self) -> Option<PaneDraw> {
        let (image, viewport) = self.viewed()?;
        let (left, _) = self.state.panes?;
        viewport?.draw(image, left)
    }

    /// The shown viewport's visible source rect and its pane-local
    /// projection over the newest composite/Z-Map's own extent -- the
    /// newest held checkpoint's, else the opened project's, else (before any
    /// fuse) the raw frame's own, the same `display_image` `frame_draw`
    /// uses -- for `crate::gpu_canvas::CanvasRenderer::redraw_planes` and the
    /// right `FFPane`'s placement properties. `None` while no tab is active
    /// or before the first pane geometry arrives. On the Live stack tab the
    /// extent is the preview's, `None` before its first write.
    pub fn plane_draw(&self) -> Option<PaneDraw> {
        let (image, viewport) = self.viewed()?;
        let (_, right) = self.state.panes?;
        viewport?.draw(image, right)
    }

    /// The low-detail whole-image draw behind the left pane's exact
    /// texture, over the same image and pane as [`Self::frame_draw`].
    pub fn frame_backdrop_draw(&self) -> Option<PaneDraw> {
        let (image, _) = self.viewed()?;
        let (left, _) = self.state.panes?;
        crate::viewport::backdrop_draw(image, left)
    }

    /// The right pane's counterpart of [`Self::frame_backdrop_draw`], over
    /// the image [`Self::plane_draw`] draws.
    pub fn plane_backdrop_draw(&self) -> Option<PaneDraw> {
        let (image, _) = self.viewed()?;
        let (_, right) = self.state.panes?;
        crate::viewport::backdrop_draw(image, right)
    }

    /// Whether the active tab's edits have settled: no live stroke and no
    /// region render queued or in flight. `true` with no edit session.
    pub fn edits_settled(&self) -> bool {
        self.state
            .active()
            .and_then(|tab| tab.edit.as_ref())
            .is_none_or(job::EditState::is_settled)
    }

    /// Lifts the live run's interactive admission cap once the canvas has
    /// seen no action for [`job::INTERACTION_QUIET`] as of `now`, the exact
    /// read is idle (`exact_idle`) and the edits have settled.
    pub fn relax_admission(&mut self, exact_idle: bool, now: Instant) {
        let quiet = self
            .job
            .last_canvas_action
            .is_none_or(|acted| now.saturating_duration_since(acted) >= job::INTERACTION_QUIET);
        if quiet
            && exact_idle
            && self.edits_settled()
            && let Some(control) = &self.job.control
        {
            control.set_admission_cap(None);
        }
    }

    /// The live run's admission cap; `None` without a run, `usize::MAX`
    /// uncapped.
    pub fn admission_cap_for_test(&self) -> Option<usize> {
        self.job
            .control
            .as_ref()
            .map(|control| control.admission_cap())
    }

    /// The one wheel entry point. Axis normalisation first: an unmodified
    /// `delta_x`-dominant event resolves to the same row as
    /// `shift + delta_y`, because platforms commonly deliver a shifted
    /// wheel as a horizontal delta with the modifier consumed.
    /// `x`/`y` are the wheel's own cursor position -- `TouchArea` writes
    /// `mouse-x`/`mouse-y` before `scroll-event` is invoked.
    pub fn wheel(&mut self, delta_x: f32, delta_y: f32, x: f32, y: f32, mods: Modifiers) {
        self.wheel_for(None, delta_x, delta_y, x, y, mods);
    }

    /// Wheel input from a pane with its own local coordinate origin.
    pub fn wheel_for_pane(
        &mut self,
        pane: PaneSource,
        delta_x: f32,
        delta_y: f32,
        x: f32,
        y: f32,
        mods: Modifiers,
    ) {
        self.wheel_for(Some(pane), delta_x, delta_y, x, y, mods);
    }

    fn wheel_for(
        &mut self,
        pane: Option<PaneSource>,
        delta_x: f32,
        delta_y: f32,
        x: f32,
        y: f32,
        mods: Modifiers,
    ) {
        // Every wheel-triggered action -- zoom, pan, anything else a table
        // row binds to `Trigger::Wheel` -- stays off while the canvas is
        // blocked.
        if self.canvas_blocked() {
            return;
        }
        self.state.input.last_pointer = (x, y);
        self.state.input.explicit_pane = pane;
        let (trigger, steps) = if delta_x.abs() > delta_y.abs() && !mods.shift {
            (Trigger::Wheel(mods.with_shift()), delta_x)
        } else {
            (Trigger::Wheel(mods), delta_y)
        };
        if let Some(action) = self.state.input.table.action(&trigger, self.state.mode) {
            self.emit_action(ActionEvent::Fired { action, steps });
        }
    }

    /// The one pointer-down/up entry point (also the Cancel path -- a
    /// cancelled grab is forwarded here as `PointerKind::Up` so a live drag
    /// never gets stuck on). `Down` starts a drag on a
    /// `Trigger::Drag` hit or fires once on a `Trigger::Click` hit; `Up`
    /// ends any live drag. While the canvas is blocked, `Down` starts no
    /// drag and fires no click, but `Up` still ends whatever drag was
    /// already live, so nothing sticks on once the modal opened mid-stroke.
    ///
    /// Returns whether a repaint has anything new to show: always for `Down`
    /// and `Up`, and for a `Move` only when it changed an input the brush
    /// cursor reads (position, pane, `Alt`) in the editor.
    pub fn pointer(
        &mut self,
        kind: PointerKind,
        button: Button,
        x: f32,
        y: f32,
        mods: Modifiers,
    ) -> bool {
        self.pointer_for(None, kind, button, x, y, mods)
    }

    /// Pointer input from a pane with its own local coordinate origin;
    /// returns as [`Self::pointer`] does.
    pub fn pointer_for_pane(
        &mut self,
        pane: PaneSource,
        kind: PointerKind,
        button: Button,
        x: f32,
        y: f32,
        mods: Modifiers,
    ) -> bool {
        self.pointer_for(Some(pane), kind, button, x, y, mods)
    }

    fn pointer_for(
        &mut self,
        pane: Option<PaneSource>,
        kind: PointerKind,
        button: Button,
        x: f32,
        y: f32,
        mods: Modifiers,
    ) -> bool {
        let anchor_moved =
            self.state.input.last_pointer != (x, y) || self.state.input.explicit_pane != pane;
        self.state.input.last_pointer = (x, y);
        self.state.input.explicit_pane = pane;
        if self.canvas_blocked() && kind != PointerKind::Up {
            return kind != PointerKind::Move;
        }
        match kind {
            PointerKind::Down => {
                let drag_trigger = Trigger::Drag { button, mods };
                if let Some(action) = self
                    .state
                    .input
                    .table
                    .action(&drag_trigger, self.state.mode)
                {
                    self.state.input.drag = Some(DragState {
                        action,
                        last: (x, y),
                        pane,
                    });
                    self.emit_action(ActionEvent::Start { action, x, y });
                    return true;
                }
                let click_trigger = Trigger::Click { button, mods };
                if let Some(action) = self
                    .state
                    .input
                    .table
                    .action(&click_trigger, self.state.mode)
                {
                    self.emit_action(ActionEvent::Fired { action, steps: 0.0 });
                }
                true
            }
            PointerKind::Up => {
                if self
                    .state
                    .input
                    .drag
                    .as_ref()
                    .is_some_and(|drag| drag.pane == pane)
                    && let Some(drag) = self.state.input.drag.take()
                {
                    self.emit_action(ActionEvent::End {
                        action: drag.action,
                    });
                }
                true
            }
            // Slint's `pointer-event` fires with `PointerEventKind::Move` on
            // every mouse movement over the `TouchArea`, *before* `moved` --
            // including the first movement of a drag. It carries no motion
            // of its own; `pointer_moved` is the real motion source, so a
            // live drag must not end here. Only the editor's brush cursor
            // reads the position, the pane and `Alt`.
            PointerKind::Move => {
                let alt_changed =
                    std::mem::replace(&mut self.state.input.alt_held, mods.alt) != mods.alt;
                self.state.mode == ShellMode::Editor
                    && self.state.active().is_some()
                    && (anchor_moved || alt_changed)
            }
        }
    }

    /// Meaningful only while a drag is live. Deltas are differences
    /// between successive positions -- `PointerEvent` carries no movement
    /// delta of its own (slint-ui/slint#13189). While the canvas is
    /// blocked, a live drag commits no further stamp -- it stays live, so
    /// the next `pointer` `Up` still ends it, just with nothing added since
    /// the modal opened.
    pub fn pointer_moved(&mut self, x: f32, y: f32) {
        self.pointer_moved_for(None, x, y);
    }

    /// Motion from a pane with its own local coordinate origin.
    pub fn pointer_moved_for_pane(&mut self, pane: PaneSource, x: f32, y: f32) {
        self.pointer_moved_for(Some(pane), x, y);
    }

    fn pointer_moved_for(&mut self, pane: Option<PaneSource>, x: f32, y: f32) {
        if self.canvas_blocked() {
            return;
        }
        let Some(drag) = &mut self.state.input.drag else {
            return;
        };
        if drag.pane != pane {
            return;
        }
        let (last_x, last_y) = drag.last;
        let action = drag.action;
        drag.last = (x, y);
        self.emit_action(ActionEvent::Update {
            action,
            dx: x - last_x,
            dy: y - last_y,
        });
    }

    /// The one entry point for both key callbacks. `" "` sets/clears
    /// `space_held` (idempotent, absorbing a held key's auto-repeat) and
    /// resolves no row of its own; any other press looks up
    /// `Trigger::Key { key, mods }` -- a release resolves nothing. `text` is
    /// lowercased before the lookup: `Trigger::Key`'s `key` is always the
    /// unshifted character, and Slint reports `"Z"` for `Ctrl+Shift+Z`. No
    /// press resolves while the canvas is blocked or the function search is
    /// open.
    pub fn key(&mut self, pressed: bool, text: &str, mods: Modifiers) {
        if text == " " {
            self.set_space_held(pressed);
            return;
        }
        if !pressed || self.canvas_blocked() || self.function_search_open() {
            return;
        }
        let lowered = text.to_lowercase();
        let Some(key) = lowered.chars().next() else {
            return;
        };
        let trigger = Trigger::Key { key, mods };
        if let Some(action) = self.state.input.table.action(&trigger, self.state.mode) {
            self.emit_action(ActionEvent::Fired { action, steps: 0.0 });
        }
    }

    fn set_space_held(&mut self, held: bool) {
        self.state.input.space_held = held;
    }

    pub fn space_held(&self) -> bool {
        self.state.input.space_held
    }

    /// Called on focus loss so a Space or Alt held across an alt-tab does
    /// not latch (slint-ui/slint#6263).
    pub fn clear_input_modifiers(&mut self) {
        self.state.input.space_held = false;
        self.state.input.alt_held = false;
    }

    pub fn input_groups(&self) -> Vec<InputGroupView> {
        self.state
            .input
            .table
            .display_groups(self.function_search_available())
    }

    /// The Input map's provenance line and its refusal lines; the built-in
    /// line and no refusals until a source is installed.
    pub fn input_source(&self) -> (String, Vec<String>) {
        self.state
            .input
            .source
            .clone()
            .unwrap_or_else(|| (BUILT_IN_BINDINGS_LINE.to_string(), Vec::new()))
    }

    pub fn open_settings(&mut self) -> bool {
        self.state.settings_open = true;
        true
    }

    pub fn close_settings(&mut self) -> bool {
        self.leave_cap_rows();
        self.state.settings_open = false;
        false
    }

    /// Whether one of the dialogs that block the chrome accelerators is
    /// open: Settings, the close/quit guard, the rail-moving, series-stop,
    /// Live stack close and test-running questions, the fuse and restore questions, the frame-set
    /// warning, the Keep/Discard divergence dialog, the grouping question or
    /// the refusal dialog.
    pub fn modal_open(&self) -> bool {
        self.state.settings_open
            || self.state.pending_close.is_some()
            || self.state.pending_quit
            || self.state.pending_rail_close
            || self.state.pending_series_stop
            || self.state.pending_live_close
            || self.state.pending_test_close
            || self.state.pending_fuse.is_some()
            || self.state.pending_restore.is_some()
            || self.state.pending_checkpoint_delete.is_some()
            || self.state.pending_frame_change.is_some()
            || self.pending_divergence().is_some()
            || self.state.pending.is_some()
            || self.state.refusal_open
    }

    /// Whether any dialog is open: one of [`Self::modal_open`]'s, the
    /// frame-set mismatch, the missing-sources notice, the export dialog, the
    /// rig profile delete question, the move warning, the connection test or
    /// the driver confirmation.
    fn dialog_open(&self) -> bool {
        self.modal_open()
            || self.mismatch_copy().is_some()
            || self.sources_notice().is_some()
            || self.export_open()
            || self.rig_delete_asked()
            || self.move_warning_open()
            || self.rig.shown_test().is_some()
            || matches!(self.rig.status(), RigStatus::DriverUnconfirmed { .. })
    }

    /// Whether the canvas and the dock beneath it are blocked: a dialog from
    /// [`Self::modal_open`] is open, or the Projects overlay is.
    pub fn canvas_blocked(&self) -> bool {
        self.modal_open() || self.state.overlay_open
    }

    // -- The entry path: the picker, the drop route and `--open` all call
    // `open_paths`, so the two entrances and the flag cannot diverge. --

    /// The one entry point for the picker, the drop handler and `--open`.
    /// Classifies `paths` synchronously, then runs the directory walk,
    /// header reads or project unzip on a spawned worker, reporting
    /// [`ShellEvent::LoadStarted`]/[`ShellEvent::LoadProgress`]/[`ShellEvent::LoadReady`]
    /// through the sink; [`Self::settle_open`] applies the worker's outcome.
    ///
    /// Returns the worker's join handle; `None` when nothing started -- a
    /// load already in flight, or `paths` failed to classify.
    pub fn open_paths(&mut self, paths: &[PathBuf]) -> Option<std::thread::JoinHandle<()>> {
        let _scope = measurement_scope("gui_open_paths");
        if self.state.load.in_flight {
            return None;
        }
        let target = match entry::classify(paths) {
            Ok(target) => target,
            Err(err) => {
                self.refuse(err);
                return None;
            }
        };
        self.state.load.in_flight = true;
        self.emit(ShellEvent::LoadStarted);

        let sink = self.sink.clone();
        let outcome_slot = Arc::clone(&self.state.load.outcome);
        let hold = self.open_hold;
        let compactions = Arc::clone(&self.state.compactions);
        Some(std::thread::spawn(move || {
            std::thread::sleep(hold);
            // A closed tab's project may still be rewriting its file.
            join_compactions(&compactions);
            let mut last_tick: Option<Instant> = None;
            let mut outcome = entry::open(target, |frames_read, frame_total| {
                let done = frame_total > 0 && frames_read == frame_total;
                let due = last_tick.is_none_or(|tick| tick.elapsed() >= job::POLL);
                if !(done || due) {
                    return;
                }
                last_tick = Some(Instant::now());
                if let Some(sink) = &sink {
                    sink(ShellEvent::LoadProgress {
                        frames_read: frames_read as u32,
                        frame_total: frame_total as u32,
                    });
                }
            });
            // Decoded here, alongside the header walk, so `settle_open`
            // never reads a frame's pixels on the event-loop thread --
            // opening the reference stack's 44.8 MP first frame measured
            // ~5s synchronously.
            let thumbnails = match &mut outcome {
                OpenOutcome::Opened(opened) => decode_thumbnails(opened),
                OpenOutcome::Question(..) | OpenOutcome::Mismatch(_) | OpenOutcome::Refused(_) => {
                    Vec::new()
                }
            };
            *outcome_slot
                .lock()
                .expect("no thread panicked while holding the load outcome") = Some(LoadResult {
                outcome,
                thumbnails,
            });
            if let Some(sink) = &sink {
                sink(ShellEvent::LoadReady);
            }
        }))
    }

    /// Whether a background load started by [`Self::open_paths`] is still
    /// running -- what gates the loading indicator and a second
    /// [`Self::open_paths`] call while one is in flight.
    pub fn load_in_flight(&self) -> bool {
        self.state.load.in_flight
    }

    /// Picks up the parked outcome of a settled background load and resolves
    /// it exactly as a synchronous open does -- `accept`/`refuse` raise
    /// the same [`ShellEvent::ProjectsChanged`] / [`ShellEvent::QuestionRaised`]
    /// / [`ShellEvent::EntryRefused`]. Clears the in-flight flag. `None` when
    /// nothing is parked (called with no load having settled).
    pub fn settle_open(&mut self) -> Option<OpenOutcome> {
        let _scope = measurement_scope("gui_settle_open");
        let result = self
            .state
            .load
            .outcome
            .lock()
            .expect("no thread panicked while holding the load outcome")
            .take()?;
        self.state.load.in_flight = false;
        let outcome = self.resolve_open(result.outcome, result.thumbnails);
        self.opening = match (&outcome, self.state.active()) {
            (OpenOutcome::Opened(_), Some(tab)) if !self.any_job_running() => Some(Opening {
                tab: tab.id,
                frame: true,
                previews: self.preview_window[..self.preview_visible]
                    .iter()
                    .filter(|request| self.preview_requests.contains(request))
                    .cloned()
                    .collect(),
            }),
            _ => None,
        };
        Some(outcome)
    }

    /// Whether the last settled open still waits on the opened tab's first
    /// frame or on a preview that was visible when it settled and still is.
    /// Ends for good once neither is pending, the tab is no longer active, or
    /// a job is running.
    pub fn opening_pending(&self) -> bool {
        let Some(opening) = &self.opening else {
            return false;
        };
        if self.any_job_running() || self.state.active().map(|tab| tab.id) != Some(opening.tab) {
            return false;
        }
        let visible = &self.preview_window[..self.preview_visible];
        opening.frame
            || opening
                .previews
                .iter()
                .any(|request| visible.contains(request) && self.preview_requests.contains(request))
    }

    /// Forgets an opening that has nothing left pending, so later reads or
    /// scrolling never bring it back.
    fn end_settled_opening(&mut self) {
        if !self.opening_pending() {
            self.opening = None;
        }
    }

    /// Answers the one pending grouping question, decoding the answer's own
    /// thumbnails on a spawned worker -- the same shape [`Self::open_paths`]
    /// uses, reported and settled through the same load slot. A no-op
    /// refusal, raised inline, when nothing is pending -- the UI only ever
    /// calls this while [`Self::pending_question`] is `Some`. Returns the
    /// worker's join handle; `None` when nothing started.
    pub fn answer_question(&mut self, answer: OpenAs) -> Option<std::thread::JoinHandle<()>> {
        if self.state.load.in_flight {
            return None;
        }
        let Some((_, proposal)) = self.state.pending.take() else {
            self.refuse(EntryError::Unreadable {
                path: PathBuf::new(),
            });
            return None;
        };
        self.state.load.in_flight = true;
        self.emit(ShellEvent::LoadStarted);

        let sink = self.sink.clone();
        let outcome_slot = Arc::clone(&self.state.load.outcome);
        Some(std::thread::spawn(move || {
            let mut opened = entry::answer_question(&proposal, answer);
            let thumbnails = decode_thumbnails(&mut opened);
            *outcome_slot
                .lock()
                .expect("no thread panicked while holding the load outcome") = Some(LoadResult {
                outcome: OpenOutcome::Opened(opened),
                thumbnails,
            });
            if let Some(sink) = &sink {
                sink(ShellEvent::LoadReady);
            }
        }))
    }

    /// Withdraws the pending question with no project opened. Clears
    /// `pending`, which is what makes "asked once" a property of the state
    /// machine rather than of the dialog.
    pub fn cancel_question(&mut self) {
        self.state.pending = None;
    }

    /// The pending grouping question, if one is raised.
    pub fn pending_question(&self) -> Option<&GroupingQuestion> {
        self.state.pending.as_ref().map(|(question, _)| question)
    }

    /// The most recent refusal's already-rendered message, if any.
    pub fn last_refusal(&self) -> Option<&str> {
        self.state.last_refusal.as_deref()
    }

    /// The most recent refusal's own title, `Some` once any refusal was raised.
    pub fn refusal_title(&self) -> Option<&str> {
        self.state.refusal.as_ref().map(|r| r.title.as_str())
    }

    /// The action the most recent refusal's dialog offers beside dismissing it.
    pub fn refusal_action(&self) -> Option<RefusalAction> {
        self.state.refusal.as_ref().map(|r| r.action)
    }

    /// Closes the refusal dialog -- `Cancel`, `Close` or `Esc`; the action's
    /// own button closes it first.
    pub fn dismiss_refusal(&mut self) {
        self.state.refusal_open = false;
    }

    /// `thumbnails` are the pictures the load's own worker already decoded
    /// for `outcome`'s own projects -- both [`Self::open_paths`] and
    /// [`Self::answer_question`] decode on their worker before parking the
    /// outcome here, so [`ProjectTab::new`] never decodes one of its own.
    fn resolve_open(&mut self, outcome: OpenOutcome, thumbnails: Vec<Preloaded>) -> OpenOutcome {
        match outcome {
            OpenOutcome::Opened(opened) => {
                let skipped = opened.skipped.clone();
                self.accept(opened, thumbnails);
                OpenOutcome::Opened(Opened {
                    projects: Vec::new(),
                    skipped,
                    capture_times: HashMap::new(),
                })
            }
            OpenOutcome::Question(question, proposal) => {
                self.state.pending = Some((question.clone(), proposal.clone()));
                self.emit(ShellEvent::QuestionRaised(question.clone()));
                OpenOutcome::Question(question, proposal)
            }
            OpenOutcome::Mismatch(pending_open) => {
                let echo = Box::new(pending_open.echo());
                self.state.pending_mismatch = Some(*pending_open);
                self.emit(ShellEvent::MismatchRaised);
                OpenOutcome::Mismatch(echo)
            }
            OpenOutcome::Refused(err) => self.refuse(err),
        }
    }

    /// The pending fingerprint mismatch, if [`Self::open_paths`] raised one
    /// -- what the mismatch dialog reads before the user chooses.
    pub fn pending_mismatch(&self) -> Option<&PendingOpen> {
        self.state.pending_mismatch.as_ref()
    }

    /// The pending mismatch's own copy, if one is raised: title, body and
    /// file name -- what the mismatch dialog reads.
    pub fn mismatch_copy(&self) -> Option<(&'static str, String, &str)> {
        self.state.pending_mismatch.as_ref().map(|p| {
            (
                overlay::MISMATCH_TITLE,
                overlay::mismatch_body(p.frame_count()),
                p.file_name.as_str(),
            )
        })
    }

    /// `Open anyway`: accepts the pending mismatch and opens the project
    /// unchanged, the same way a fresh open lands a tab. A no-op with
    /// nothing pending.
    pub fn open_anyway(&mut self) {
        let Some(pending) = self.state.pending_mismatch.take() else {
            return;
        };
        let project = pending.proceed();
        self.accept(
            Opened {
                projects: vec![project],
                skipped: Vec::new(),
                capture_times: HashMap::new(),
            },
            Vec::new(),
        );
    }

    /// Dismisses the mismatch dialog with no project opened: `PendingProject`
    /// never proceeds without an explicit choice.
    pub fn cancel_mismatch(&mut self) {
        self.state.pending_mismatch = None;
        self.emit(ShellEvent::OverlayChanged);
    }

    /// The pending missing-sources notice's own copy, if accepting an open
    /// raised one: title, body and file name -- what the missing-sources
    /// dialog reads.
    pub fn sources_notice(&self) -> Option<(&'static str, String, &str)> {
        self.state.sources_notice.as_ref().map(|n| {
            (
                overlay::SOURCES_MISSING_TITLE,
                overlay::sources_missing_body(n.missing, n.total),
                n.file_name.as_str(),
            )
        })
    }

    /// The missing-sources dialog's own `Close`: dismisses the notice; the
    /// project stays open exactly as it is.
    pub fn close_sources_notice(&mut self) {
        self.state.sources_notice = None;
        self.emit(ShellEvent::OverlayChanged);
    }

    /// `Find frames…` on the missing-sources dialog itself, for the tab
    /// [`Self::sources_notice`] names. A no-op with no notice pending.
    pub fn locate_sources_notice(
        &mut self,
        folder: PathBuf,
    ) -> Option<std::thread::JoinHandle<()>> {
        let tab_id = self.state.sources_notice.as_ref()?.tab_id;
        self.locate_frames(entry::LocateTarget::Tab(tab_id), folder)
    }

    /// Places every opened project in a tab, selects the first of them, and
    /// records the skipped-subfolder notice. New tabs always go at the end,
    /// whether "+" or a project tab was selected.
    /// Every skipped subfolder becomes a `Not a project` card; an opened
    /// project whose sources do not all resolve gets a `Frames missing`
    /// failure on its own tab; a path that opens successfully clears any
    /// `Not a project` card already held for it.
    fn accept(&mut self, opened: Opened, thumbnails: Vec<Preloaded>) {
        self.publish_skipped(&opened.skipped);
        self.state.last_refusal = None;
        for skipped in &opened.skipped {
            self.record_failure(not_a_project_card(skipped.clone()));
        }
        if !opened.projects.is_empty() {
            self.set_active_tab(Some(self.state.projects.len()));
            if !self.state.overlay_survives_load {
                self.close_projects_overlay();
            }
            let mut thumbnails = thumbnails.into_iter();
            for project in opened.projects {
                self.clear_failure(&project_identity_path(&project));
                let missing = if let GuiProject::Opened(p) = &project {
                    self.record_saved_project(p.path());
                    let (missing, total) = entry::missing_sources(p);
                    (missing > 0).then(|| {
                        (
                            missing,
                            total,
                            p.validation().accepted_mismatch.is_some(),
                            entry::project_file_name(p.path()),
                        )
                    })
                } else {
                    None
                };
                let preloaded = thumbnails.next();
                let decode = preloaded.is_none();
                let (picture, meta, geometry) = match preloaded {
                    Some((decoded, meta, geometry)) => (decoded, Some(meta), Some(geometry)),
                    None => (None, None, None),
                };
                self.next_tab_id += 1;
                let id = self.next_tab_id;
                let mut tab = ProjectTab::new(project, id, picture, meta, geometry);
                if let Some((missing, total, accepted_mismatch, file_name)) = missing {
                    tab.failure = Some(TabFailure {
                        kind: FailureKind::SourcesMissing,
                        stage: String::new(),
                        reason: overlay::sources_missing_sentence(missing, total),
                    });
                    // A project that just landed through `Open anyway` shows no
                    // second modal for the same open -- its card still carries
                    // the sentence.
                    if !accepted_mismatch {
                        self.state.sources_notice = Some(SourcesNotice {
                            tab_id: id,
                            missing,
                            total,
                            file_name,
                        });
                    }
                }
                self.state.projects.push(tab);
                if decode {
                    self.request_tab_thumbnail(self.state.projects.len() - 1);
                }
            }
            self.sync_analytics_to_active_tab();
        }
        self.settle_tab_scroll();
        self.state.settings_scroll_y = 0.0;
        self.settle_settings_scroll();
        self.frames_changed(|_| false);
        // `ProjectsChanged` alone: its own push already rebuilds the panel
        // for the newly active tab (`push_projects`, `src/bridge.rs`) --
        // a second `SettingsChanged` here would schedule a second, redundant
        // rebuild one event-loop turn later, splitting one tab switch into
        // two visible updates.
        self.emit(ShellEvent::ProjectsChanged);
    }

    fn refuse(&mut self, err: EntryError) -> OpenOutcome {
        let message = err.to_string();
        match &err {
            EntryError::Unreadable { path }
            | EntryError::NoReadableFrames { path }
            | EntryError::MixedKinds { path, .. }
            | EntryError::SeveralFolders { path }
            | EntryError::UnreadableFrame { path, .. } => {
                self.record_failure(not_a_project_card(path.clone()));
            }
            _ => {}
        }
        let (title, action) = match &err {
            EntryError::NoReadableFrames { .. } | EntryError::Unreadable { .. } => {
                ("No frames here", RefusalAction::PickFolder)
            }
            EntryError::Read { .. } => ("This folder cannot be read", RefusalAction::PickFolder),
            EntryError::ProjectRefused { .. } => {
                ("This project cannot be opened", RefusalAction::Close)
            }
            EntryError::MixedKinds { .. } | EntryError::SeveralFolders { .. } => {
                ("These images are not one stack", RefusalAction::Close)
            }
            EntryError::UnreadableFrame { .. } => {
                ("These frames cannot be read", RefusalAction::Close)
            }
        };
        self.refuse_message(title, action, message);
        OpenOutcome::Refused(err)
    }

    /// Raises the refusal dialog with its own `title`, the `action` it
    /// offers and an already-rendered `message`.
    fn refuse_message(&mut self, title: &str, action: RefusalAction, message: String) {
        self.state.last_refusal = Some(message.clone());
        self.state.refusal = Some(Refusal {
            title: title.to_string(),
            action,
        });
        self.state.refusal_open = true;
        self.emit(ShellEvent::EntryRefused(message));
    }

    // -- Tabs as controller state. --

    /// Every open tab, in order -- the plain twin of
    /// `crates/ui/ui/shell/tab_strip.slint`'s `ProjectTabView`.
    pub fn project_tabs(&self) -> Vec<ProjectTabRow> {
        self.state
            .projects
            .iter()
            .enumerate()
            .map(|(i, tab)| ProjectTabRow {
                title: tab.title.clone(),
                unsaved: tab.unsaved(),
                selected: self.state.active == Some(i),
                run_mark_icon: match &tab.run {
                    job::RunState::Queued { .. } => "ellipsis".to_string(),
                    state if job::is_live(state) => "play".to_string(),
                    _ => String::new(),
                },
                would_queue: self.would_queue(i),
                leading_icon: String::new(),
                badge: String::new(),
                badge_live: false,
            })
            .chain(self.state.live_stack.as_ref().map(|_| {
                let capture = self.capture_view();
                ProjectTabRow {
                    title: live_stack::TAB_TITLE.to_string(),
                    unsaved: false,
                    selected: self.state.live_stack_selected,
                    run_mark_icon: String::new(),
                    would_queue: false,
                    leading_icon: "camera".to_string(),
                    badge: capture.badge,
                    badge_live: capture.badge_live,
                }
            }))
            .collect()
    }

    /// How many tabs the strip draws, the Live stack tab included.
    fn tab_count(&self) -> usize {
        self.state.projects.len() + usize::from(self.state.live_stack.is_some())
    }

    /// The selected tab's index, `None` while "+" is selected.
    pub fn active_project(&self) -> Option<usize> {
        self.state.active
    }

    /// Whether "+" is the selected strip element -- no project active, the
    /// empty state shown. True with zero tabs.
    pub fn plus_selected(&self) -> bool {
        self.state.active.is_none() && !self.state.live_stack_selected
    }

    /// Whether the Live stack tab is the selected strip element.
    pub fn live_stack_selected(&self) -> bool {
        self.state.live_stack_selected
    }

    /// "Take live stack": opens the Live stack tab after the last project tab
    /// unless it is open already, and selects it.
    pub fn take_live_stack(&mut self) {
        self.state
            .live_stack
            .get_or_insert_with(|| LiveStack::new(live_stack::default_output_folder()));
        self.refresh_capture_folder();
        self.set_active_tab(None);
        self.state.live_stack_selected = true;
        self.sync_analytics_to_active_tab();
        self.settle_tab_scroll();
        self.settle_settings_scroll();
        self.emit(ShellEvent::ProjectsChanged);
        self.close_projects_overlay();
    }

    /// Why Start capture is greyed on the Live stack tab; `None` when a run
    /// can start.
    pub fn start_capture_reason(&self) -> Option<String> {
        self.run_refusal().or_else(|| self.settings_refusal())
    }

    /// Why the rig, the range or the output folder cannot take a run.
    fn run_refusal(&self) -> Option<String> {
        let live = self.state.live_stack.as_ref();
        self.capture_refusal(
            live.is_some_and(|live| live.frames().is_some()),
            live.is_some_and(|live| live.range_outside_travel(self.rig.travel_nm())),
        )
        .or_else(|| Some(live?.output_folder_refusal()?.to_owned()))
    }

    /// The open Rig settings overlay holds a capture back without a line of
    /// its own: an empty reason.
    fn settings_refusal(&self) -> Option<String> {
        self.rig_settings_open().then(String::new)
    }

    /// Why no capture can start over a range that is valid or not, inside the
    /// travel or outside it.
    fn capture_refusal(&self, range_valid: bool, range_outside_travel: bool) -> Option<String> {
        live_stack::start_capture_reason(
            self.state.calculator_open,
            &self.rig.status(),
            range_valid,
            self.rig.rail_moving(),
            range_outside_travel,
            self.rig.sweeping(),
        )
        .or_else(|| {
            // A capture and a fuse share one host-memory budget.
            self.job
                .control
                .is_some()
                .then(|| "Wait for Fuse stack to finish".to_string())
        })
    }

    /// The capture run as the toolbar, the tab badge and the bottom bar show
    /// it.
    pub fn capture_view(&self) -> CaptureView {
        // The open Rig settings overlay leaves the stage word as it is.
        let ready = self.run_refusal().is_none();
        let mut view = live_stack::capture_view(self.rig.capture(), ready, self.unfinished().len());
        if view.toolbar == "resumable" {
            view.resume_reason = self.resume_refusal().unwrap_or_default();
        }
        // A refusal names the run's files from the run folder on, not by their
        // whole path.
        let above = self
            .capture_request
            .as_ref()
            .and_then(|request| request.out_dir.parent())
            .filter(|above| !above.as_os_str().is_empty());
        if let Some(above) = above {
            let above = above.join("");
            view.error = view.error.replace(&*above.to_string_lossy(), "");
        }
        view
    }

    /// Why an ended capture cannot be resumed now. The range fields do not
    /// enter into it.
    fn resume_refusal(&self) -> Option<String> {
        self.capture_refusal(true, false)
            .or_else(|| self.settings_refusal())
    }

    /// Start capture: shoots the Live stack tab's settings into a new run
    /// folder under its output folder, behind the no-travel warning as a jog
    /// is; ignored while [`Self::start_capture_reason`] holds or a move waits
    /// on that warning. A folder that changed since the toolbar was drawn
    /// updates the toolbar and starts nothing.
    pub fn start_capture(&mut self) {
        if self.pending_move.is_none()
            && self.start_capture_reason().is_none()
            && !self.refresh_capture_folder()
        {
            self.request_move(HeldMove::Capture);
        }
    }

    fn shoot_capture(&mut self) {
        if self.start_capture_reason().is_some() {
            return;
        }
        let second_axis = self.rig.second_axis().is_some();
        let live = self.state.live_stack.as_ref();
        if let Some(mut request) = live.and_then(|live| live.capture_request(second_axis)) {
            request.out_dir = free_run_dir(&request.out_dir, RUN_PREFIX, &ZonedDateTime::now());
            self.run_capture(request);
        }
    }

    /// The runs the output folder held when the Live stack tab last read it,
    /// newest first.
    fn unfinished(&self) -> &[UnfinishedRun] {
        self.state
            .live_stack
            .as_ref()
            .map_or(&[], LiveStack::unfinished)
    }

    /// Reads the Live stack tab's output folder again; true, with the toolbar
    /// and the settings updated, when it differs from what they showed.
    fn refresh_capture_folder(&mut self) -> bool {
        let changed = self
            .state
            .live_stack
            .as_mut()
            .is_some_and(LiveStack::refresh_folder);
        if changed {
            if self.unfinished().len() < 2 {
                self.resume_list_open = false;
            }
            self.emit(ShellEvent::JobChanged);
            self.emit(ShellEvent::LiveStackChanged);
        }
        changed
    }

    /// Whether Resume's list of unfinished runs is open.
    pub fn resume_list_open(&self) -> bool {
        self.resume_list_open
    }

    /// The list's rows, newest first: when the run started, its folder's path
    /// as the row's key, and its progress with the folder's name.
    pub fn resume_list(&self) -> Vec<(String, String, String)> {
        self.unfinished()
            .iter()
            .map(|run| {
                let name = run.dir.file_name().unwrap_or(run.dir.as_os_str());
                (
                    checkpoints::local_date_and_time((run.started_unix_ms / 1000) as i64),
                    run.dir.to_string_lossy().into_owned(),
                    format!(
                        "{} of {} shots · {}",
                        run.done,
                        run.total,
                        name.to_string_lossy()
                    ),
                )
            })
            .collect()
    }

    /// The key of the picked row.
    pub fn resume_list_selected(&self) -> String {
        let runs = self.unfinished();
        let run = self
            .resume_list_pick
            .as_ref()
            .and_then(|pick| runs.iter().find(|run| run.dir == *pick))
            .or_else(|| runs.first());
        run.map(|run| run.dir.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Picks the row with `key`.
    pub fn resume_list_select(&mut self, key: &str) {
        if !self.resume_list_open {
            return;
        }
        let pick = self
            .unfinished()
            .iter()
            .find(|run| run.dir.as_os_str() == key)
            .map(|run| run.dir.clone());
        if pick.is_some() {
            self.resume_list_pick = pick;
            self.emit(ShellEvent::ProjectsChanged);
        }
    }

    /// Closes the list and starts nothing.
    pub fn resume_list_cancel(&mut self) {
        if std::mem::take(&mut self.resume_list_open) {
            self.resume_list_pick = None;
            self.emit(ShellEvent::ProjectsChanged);
        }
    }

    /// The list's Resume: continues the picked run. A folder that changed
    /// since the list was drawn updates the list, or closes it when fewer than
    /// two runs remain, and resumes nothing.
    pub fn resume_list_confirm(&mut self) {
        if !self.resume_list_open || self.refresh_capture_folder() {
            self.emit(ShellEvent::ProjectsChanged);
            return;
        }
        let pick = self.resume_list_pick.take();
        let run = pick
            .as_ref()
            .and_then(|pick| self.unfinished().iter().find(|run| run.dir == *pick))
            .or_else(|| self.unfinished().first())
            .cloned();
        self.resume_list_open = false;
        self.emit(ShellEvent::ProjectsChanged);
        if let Some(run) = run {
            self.resume_run = Some(run);
            self.request_move(HeldMove::Resume);
        }
    }

    /// Pauses a running capture at its next shot boundary.
    pub fn pause_capture(&mut self) {
        self.rig.pause_capture();
    }

    /// Resume: continues a paused capture; otherwise the one unfinished run of
    /// the output folder, or asks which of several, behind the no-travel
    /// warning as a jog is. The range fields do not enter into it. A folder
    /// that changed since the toolbar was drawn updates the toolbar and
    /// resumes nothing.
    pub fn resume_capture(&mut self) {
        if self.pending_move.is_some() || !self.can_resume() {
            return;
        }
        if self.rig.capturing() {
            self.request_move(HeldMove::Resume);
        } else if !self.refresh_capture_folder() {
            match self.unfinished() {
                [] => {}
                [run] => {
                    self.resume_run = Some(run.clone());
                    self.request_move(HeldMove::Resume);
                }
                _ => {
                    self.resume_list_open = true;
                    self.resume_list_pick = None;
                    self.emit(ShellEvent::ProjectsChanged);
                }
            }
        }
    }

    /// Whether Resume would act: on a paused capture, or on an unfinished run
    /// of the output folder.
    fn can_resume(&self) -> bool {
        if self.rig.capturing() {
            let run = self.rig.capture();
            run.state == CaptureState::Paused && !run.stopping
        } else {
            !self.unfinished().is_empty() && self.resume_refusal().is_none()
        }
    }

    fn continue_capture(&mut self) {
        if !self.can_resume() {
            return;
        }
        if self.rig.capturing() {
            self.rig.resume_capture();
        } else if let Some(run) = self.resume_run.take()
            && let Some(live) = self.state.live_stack.as_ref()
        {
            self.run_capture(live.resume_request(&run));
        }
    }

    fn run_capture(&mut self, request: CaptureRequest) {
        self.capture_request = Some(request.clone());
        let resume = request.start == Start::Resume;
        // A resume of the run just shot goes on in its preview.
        let continues = resume && self.rig.capture_out_dir() == request.out_dir;
        // Read before the run starts: it appends to the same log from its own
        // thread.
        let rebuild = resume
            && self.rig.frame_source()
            && !(continues
                && self
                    .state
                    .live_stack
                    .as_ref()
                    .is_some_and(LiveStack::has_preview));
        let logged = if rebuild {
            self.rig.logged_frames(&request.out_dir)
        } else {
            Vec::new()
        };
        self.rig.start_capture(request);
        if self.rig.capturing() {
            self.start_live_preview(continues, logged);
            self.jog_mode_menu_open = false;
            self.edit_live_stack(LiveStack::clear_goto_refusal);
            self.emit(ShellEvent::JobChanged);
        }
    }

    /// A fresh Start capture replaces the preview, with none for a rig
    /// without a frame source; a resume that `continues` the last run keeps
    /// the one there is, and a preview it has to start folds the `logged`
    /// frames first.
    fn start_live_preview(&mut self, continues: bool, logged: Vec<PathBuf>) {
        let align = self
            .state
            .live_stack
            .as_ref()
            .is_some_and(LiveStack::align_frames);
        let maker = self.live_preview_maker();
        let fresh = self.rig.frame_source().then(|| maker(align));
        if let Some(live) = self.state.live_stack.as_mut()
            && !(continues && live.has_preview())
        {
            live.start_run(fresh);
            live.fold_logged(logged);
            live.viewport = None;
            self.live_preview_changed = true;
        }
    }

    /// Starts previews under the scratch root, aligning or not as asked and
    /// aligning on the GPU when GPU processing is on, borrowing nothing of
    /// `self`.
    fn live_preview_maker(&self) -> impl Fn(bool) -> LivePreview + use<> {
        let (root, budget) = (self.scratch_root().join("live"), self.frame_set_budget());
        let (gpu, max_vram) = (self.performance.gpu, self.performance.max_vram_bytes());
        move |align| {
            let backend = live_stack::preview_align_backend(align, gpu, max_vram);
            LivePreview::new(root.clone(), budget, align, backend)
        }
    }

    /// The composite and Z-Map of the live preview, `None` before its first
    /// write.
    pub fn live_planes(&self) -> Option<LivePlanes> {
        self.state.live_stack.as_ref()?.planes()
    }

    /// The run's latest frame, `None` before the first.
    pub fn live_frame(&self) -> Option<&Path> {
        self.state.live_stack.as_ref()?.latest_frame()
    }

    /// Why no live preview runs: the connected rig has no frame source and no
    /// earlier preview is on screen.
    pub fn live_preview_reason(&self) -> Option<&'static str> {
        let shown = self
            .state
            .live_stack
            .as_ref()
            .is_some_and(LiveStack::has_preview);
        (!shown && self.rig.status() == RigStatus::Connected && !self.rig.frame_source())
            .then_some("No preview: this rig does not send frames.")
    }

    /// Whether a failure ended the run's live preview.
    pub fn live_preview_stopped(&self) -> bool {
        self.state
            .live_stack
            .as_ref()
            .is_some_and(LiveStack::preview_stopped)
    }

    /// Whether the run's live preview aligns its frames; the switch takes
    /// effect at the next preview.
    pub fn live_preview_aligned(&self) -> bool {
        self.state
            .live_stack
            .as_ref()
            .is_some_and(LiveStack::preview_aligned)
    }

    /// Whether frames of the run wait to appear in the preview.
    pub fn live_preview_busy(&self) -> bool {
        self.state
            .live_stack
            .as_ref()
            .is_some_and(LiveStack::preview_busy)
    }

    /// The latest coverage check's gap cells over the Composite pane, labelled
    /// once the run has ended.
    pub fn live_gap_marks(&self) -> GapMarks {
        let live = self
            .state
            .live_stack
            .as_ref()
            .filter(|_| self.state.live_stack_selected);
        let pane = self.state.panes.map(|(_, right)| right);
        match (live, pane, self.plane_draw()) {
            (Some(live), Some(pane), Some(draw)) => {
                live.gap_marks(self.rig.capture(), pane, draw, !self.rig.capturing())
            }
            _ => GapMarks::default(),
        }
    }

    /// Whether the Live stack tab's panes changed since the last call.
    pub fn take_live_preview_change(&mut self) -> bool {
        std::mem::take(&mut self.live_preview_changed)
    }

    /// Hands the frames the run delivered to the preview.
    fn feed_live_preview(&mut self) {
        let delivered = self.rig.take_capture_frames();
        let fresh = self.live_preview_maker();
        let mut notices = Vec::new();
        if let Some(live) = self.state.live_stack.as_mut() {
            // A new stack replaces the preview the notices are read from.
            notices.extend(live.take_notices());
            if live.take_deliveries(delivered, fresh) && self.state.live_stack_selected {
                self.live_preview_changed = true;
            }
            notices.extend(live.take_notices());
        }
        for notice in notices {
            self.publish_notification(notice);
        }
    }

    /// Tells the run's refused drop-folder files in one Warning notice,
    /// published at the first refused file and rewritten with the count as more
    /// follow. The count of files already in the folder joins its message but
    /// never raises it.
    fn feed_rejections(&mut self) {
        for rejected in self.rig.take_capture_rejections() {
            let notice = &mut self.rejection_notice;
            // The window words the reader's reasons its own way; the CLI
            // prints them as they are.
            if rejected.path.is_dir() {
                let count = rejected.reason.split(' ').next().map(str::parse::<usize>);
                notice.existing = Some(match count {
                    Some(Ok(1)) => "1 older file is ignored".to_string(),
                    Some(Ok(n)) => format!("{n} older files are ignored"),
                    _ => rejected.reason,
                });
            } else {
                notice.files += 1;
                if notice.files == 1 {
                    let name = rejected
                        .path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy();
                    let reason = match rejected.reason.as_str() {
                        "no capture time: the file has no readable DateTimeOriginal" => {
                            "no capture time in the file"
                        }
                        reason => reason,
                    };
                    notice.first = format!("{name}: {reason}");
                }
            }
            if notice.files == 0 {
                continue;
            }
            let message = rejection_message(notice);
            match notice.id {
                Some(id) => {
                    if let Some(record) = self.notifications.get_mut(id) {
                        record.message = message;
                    }
                }
                None => {
                    let mut record = Notification::new(
                        Kind::Warning,
                        Source::Run,
                        "Some frames were not used",
                        message,
                    );
                    record.project_title = Some(live_stack::TAB_TITLE.to_string());
                    self.rejection_notice.id = Some(self.publish_notification(record));
                }
            }
        }
    }

    /// The next refused file starts a new notice.
    fn end_rejection_notice(&mut self) {
        self.rejection_notice = RejectionNotice::default();
    }

    /// Test-only: a run event reported by the rig, then fed to the notices.
    #[cfg(test)]
    pub(crate) fn rig_run_event_for_test(&mut self, event: focusforge_capture::sequencer::Event) {
        self.rig.apply_run_event_for_test(event);
        self.feed_rejections();
    }

    /// Stop: halts a running or paused capture at once.
    pub fn stop_capture(&mut self) {
        if !self.rig.capturing() {
            return;
        }
        self.close_series_stop();
        // A Resume waiting on its warning must not restart a stopped run.
        if matches!(self.pending_move, Some(HeldMove::Resume)) {
            self.cancel_move();
        }
        self.rig.stop_capture();
        self.emit(ShellEvent::JobChanged);
    }

    /// Whether the stop key's question to stop the running capture is open.
    /// The capture goes on meanwhile; its end closes the question.
    pub fn series_stop_open(&self) -> bool {
        self.state.pending_series_stop
    }

    /// The question's Continue, `Esc` and ×: the capture goes on.
    pub fn series_stop_cancelled(&mut self) {
        self.close_series_stop();
    }

    /// The question's Stop. A no-op while the question is closed.
    pub fn series_stop_confirmed(&mut self) {
        if self.state.pending_series_stop {
            self.stop_capture();
        }
    }

    fn close_series_stop(&mut self) {
        if std::mem::take(&mut self.state.pending_series_stop) {
            self.emit(ShellEvent::ProjectsChanged);
        }
    }

    /// The connected rig as the tab shows it; `None` while no rig is
    /// connected.
    fn axis_state(&self) -> Option<AxisState> {
        let (_, provenance) = self.rig.axis_report()?;
        Some(AxisState {
            position_nm: self.rig.position_nm(),
            provenance,
            travel_nm: self.rig.travel_nm(),
            moving: self.rig.moving() || self.held_by_test(),
            last_move: self.rig.last_move().clone(),
            frame_source: self.rig.frame_source(),
            second_axis: self.rig.second_axis().cloned(),
            sweeping: self.rig.sweeping() || self.rig.capturing(),
        })
    }

    /// The Live stack tab's jog bar. While a connection test holds the rail it
    /// draws as during a move, reading `Stopping\u{2026}` once the test was asked to
    /// stop.
    pub fn jog_bar_view(&self) -> JogBarView {
        let mut view = self
            .state
            .live_stack
            .as_ref()
            .map(|live| live.jog_bar(self.axis_state().as_ref(), self.rig.jog_steps()))
            .unwrap_or_default();
        if self.rig.sweeping() {
            let sweep = self.rig.sweep();
            view.motion = if self.rig.sweep_stopping() {
                "Stopping\u{2026}".to_string()
            } else {
                format!("Searching, swept {} of {}", sweep.done, sweep.total)
            };
        }
        if self.held_by_test() {
            // Set here too: the run can outlast the connection, after a profile
            // switch.
            view.moving = true;
            view.motion = if self.rig.test_stopped() {
                "Stopping\u{2026}".to_string()
            } else {
                String::new()
            };
        }
        view
    }

    /// A connection test runs while no move, sweep or capture does.
    fn held_by_test(&self) -> bool {
        self.rig.testing() && !self.rig.moving() && !self.rig.sweeping() && !self.rig.capturing()
    }

    /// Jogs one step of the bar's Coarse or Fine choice; `direction` is −1
    /// for Back and 1 for Forward.
    pub fn jog(&mut self, direction: i64) {
        if let Some(live) = self.state.live_stack.as_ref() {
            self.jog_step(direction, live.jog_fine());
        }
    }

    /// A jog key: one step in `direction`, fine or coarse as the key names it,
    /// on the Live stack tab over a connected rig while no dialog is open and no
    /// calculator, Analytics or Rig settings overlay covers it.
    fn jog_key(&mut self, direction: i64, fine: bool) {
        if self.state.live_stack_selected
            && self.rig.status() == RigStatus::Connected
            && !self.state.calculator_open
            && !self.analytics_open()
            && !self.rig_settings_open()
            && !self.dialog_open()
        {
            self.jog_step(direction, fine);
        }
    }

    /// The rail is moving, or a move waits on its warning.
    fn rail_busy(&self) -> bool {
        self.rig.rail_moving() || self.pending_move.is_some()
    }

    /// Requests one jog step while the rail is free.
    fn jog_step(&mut self, direction: i64, fine: bool) {
        if self.rail_busy() {
            return;
        }
        let (coarse_nm, fine_nm) = self.rig.jog_steps();
        let step_nm = if fine { fine_nm } else { coarse_nm };
        self.request_move(HeldMove::Bar(JogMotion::Jog { direction, step_nm }));
    }

    /// Runs `held`, or holds it behind the warning when the connected rig
    /// reports no travel limits and the warning is not switched off.
    fn request_move(&mut self, held: HeldMove) {
        if self.rig.travel_reported() == Some(false) && !self.move_warning_off {
            self.pending_move = Some(held);
            self.emit(ShellEvent::LiveStackChanged);
        } else {
            self.run_move(held);
        }
    }

    fn run_move(&mut self, held: HeldMove) {
        match held {
            HeldMove::Bar(motion) => {
                match motion {
                    JogMotion::Jog { direction, step_nm } => self.rig.jog(direction, step_nm),
                    JogMotion::GoTo(_, target_nm) => self.rig.go_to(target_nm),
                }
                self.edit_live_stack(|live| live.set_jog_motion(motion));
            }
            HeldMove::Search {
                from_nm,
                to_nm,
                step_nm,
            } => {
                let Some(live) = self.state.live_stack.as_ref() else {
                    return;
                };
                let typed = live.typed_timing();
                self.rig.search(from_nm, to_nm, step_nm, typed);
                if self.rig.sweeping() {
                    self.jog_mode_menu_open = false;
                    self.edit_live_stack(LiveStack::clear_goto_refusal);
                }
            }
            HeldMove::Capture => self.shoot_capture(),
            HeldMove::Resume => self.continue_capture(),
        }
    }

    pub fn set_jog_fine(&mut self, fine: bool) {
        self.edit_live_stack(|live| live.set_jog_fine(fine));
    }

    /// Chooses Go to (`true`) or Set and closes the mode list; Go to is
    /// refused while neither end is set.
    pub(crate) fn set_jog_mode(&mut self, goto: bool) {
        self.jog_mode_menu_open = false;
        self.edit_live_stack(|live| live.set_jog_goto(goto));
    }

    pub(crate) fn jog_mode_menu_open(&self) -> bool {
        self.jog_mode_menu_open
    }

    pub fn toggle_jog_mode_menu(&mut self) {
        self.jog_mode_menu_open = !self.jog_mode_menu_open;
        self.emit(ShellEvent::LiveStackChanged);
    }

    /// Whether a move waits on the warning that the rail reports no travel.
    pub fn move_warning_open(&self) -> bool {
        self.pending_move.is_some()
    }

    /// The warning's Cancel and ×: drops the held move.
    pub(crate) fn cancel_move(&mut self) {
        self.pending_move = None;
        self.emit(ShellEvent::LiveStackChanged);
    }

    /// The warning's Move: runs the held move as it was pressed; `dont_ask`
    /// switches the warning off until the application exits.
    pub(crate) fn confirm_move(&mut self, dont_ask: bool) {
        let Some(held) = self.pending_move.take() else {
            return;
        };
        self.move_warning_off |= dont_ask;
        self.run_move(held);
        self.emit(ShellEvent::LiveStackChanged);
    }

    /// Start or End on the bar: Set writes the read-back position into that
    /// RANGE field, Go to moves there unless the end lies outside the travel.
    pub(crate) fn press_jog_end(&mut self, end: RangeField) {
        if self.rail_busy() {
            return;
        }
        let travel = self.rig.travel_nm();
        let position = self.rig.position_nm();
        let goto = self.state.live_stack.as_ref().map(LiveStack::jog_goto);
        if goto == Some(false) {
            if let Some(nm) = position {
                self.edit_live_settings(|live| live.set_range_position(end, nm));
            }
            return;
        }
        let mut target = None;
        self.edit_live_stack(|live| target = live.go_to_target(end, travel));
        if let Some(target) = target {
            self.request_move(HeldMove::Bar(JogMotion::GoTo(end, target)));
        }
    }

    /// Stop on the bar: halts a running move, ends a running sweep or capture,
    /// and stops a connection test, running or queued behind any of them.
    pub(crate) fn stop_jog(&mut self) {
        if self.rig.capturing() {
            self.stop_capture();
        } else if self.rig.sweeping() {
            self.stop_search();
        } else if self.rig.moving() {
            self.rig.stop_motion();
            self.edit_live_stack(|live| live.set_jog_stopping());
        }
        self.rig.stop_test();
    }

    /// Opens the search card under RANGE; a card with no sweep to show starts
    /// from the RANGE ends.
    pub fn open_find_range(&mut self) {
        let fresh = self.rig.sweep().state == SweepState::Idle;
        self.edit_live_stack(|live| live.open_find_range(fresh));
    }

    /// The card's ×: stops a running sweep and closes the card.
    pub(crate) fn close_find_range(&mut self) {
        self.stop_search();
        self.edit_live_stack(LiveStack::close_find_range);
    }

    /// Takes `text` typed into a field of the search card.
    pub fn find_range_edit(&mut self, field: SearchField, text: &str) {
        self.edit_live_stack(|live| live.edit_find_range(field, text));
    }

    /// Sweeps the connected rig over the search card's fields, behind the
    /// no-travel warning as a jog is; ignored until all three parse, and while
    /// the rail is busy.
    pub fn search(&mut self) {
        if self.rail_busy() {
            return;
        }
        let live = self.state.live_stack.as_ref();
        let Some((from_nm, to_nm, step_nm)) = live.and_then(LiveStack::search_nm) else {
            return;
        };
        self.request_move(HeldMove::Search {
            from_nm,
            to_nm,
            step_nm,
        });
    }

    /// The search card's Stop: ends a running sweep.
    pub(crate) fn stop_search(&mut self) {
        if self.rig.sweeping() {
            self.rig.stop_motion();
            self.emit(ShellEvent::LiveStackChanged);
        }
    }

    /// Use range: writes the proposed range into Start and End, in sweep
    /// direction, and closes the search card.
    pub fn use_range(&mut self) {
        let sweep = self.rig.sweep();
        let Some(Ok(range)) = sweep
            .report
            .as_ref()
            .filter(|_| sweep.state == SweepState::Reported)
            .map(|report| report.range)
        else {
            return;
        };
        self.edit_live_settings(|live| live.use_range(range));
    }

    /// The Live stack tab's capture rig.
    pub fn rig(&self) -> &RigSession {
        &self.rig
    }

    /// Test-only: the rig reads as capturing, with no capture behind it.
    #[cfg(test)]
    pub(crate) fn hold_idle_rig_capture_for_test(&mut self) {
        self.rig.hold_idle_capture_for_test();
    }

    /// Takes what the rig worker reported; true when anything changed. A
    /// sweep that ended, or a result dropped with its rig, refreshes the
    /// Analytics overlay. A capture that ended is reported, closes its stop
    /// question and starts the next queued fuse.
    pub fn poll_rig(&mut self) -> bool {
        let capturing = self.rig.capturing();
        let capture = self.capture_view();
        let sweeping = self.rig.sweeping();
        let reported = self.rig.sweep().report.is_some();
        let status = self.rig.status();
        let published = self.notifications.published();
        let changed = self.rig.poll();
        if status != self.rig.status() || (capturing && !self.rig.capturing()) {
            self.refresh_capture_folder();
        }
        self.feed_live_preview();
        self.feed_rejections();
        if (sweeping && !self.rig.sweeping()) || (reported && self.rig.sweep().report.is_none()) {
            self.sync_analytics_to_active_tab();
        }
        if capturing && !self.rig.capturing() {
            self.end_rejection_notice();
            self.report_capture_end();
            self.close_series_stop();
            self.promote_queue();
        } else if self.capture_view() != capture {
            self.emit(ShellEvent::JobChanged);
        }
        // A preview notice can arrive on a tick with nothing from the rig.
        changed || self.notifications.published() != published
    }

    /// A failed capture publishes a notification; a finished one raises a
    /// system banner alone, while the app is in the background.
    fn report_capture_end(&mut self) {
        let run = self.rig.capture();
        let (kind, title, message) = match run.state {
            CaptureState::Failed => (Kind::Failure, "Capture failed", run.message.clone()),
            CaptureState::Finished => (Kind::Info, "Capture finished", String::new()),
            _ => return,
        };
        let mut record = Notification::new(kind, Source::Run, title, message);
        // The tab stands where a fuse's record names its project.
        record.project_title = Some(live_stack::TAB_TITLE.to_string());
        if kind == Kind::Failure {
            self.publish_notification(record);
        } else {
            record.at = local_now();
            self.notifications.announce(&record);
        }
    }

    /// Chooses saved profile `name` for the rig and closes the popover;
    /// returns the load error. An open Rig settings overlay follows to the
    /// chosen profile, loaded fresh; its unsaved edits are dropped, as Cancel
    /// drops them.
    pub fn select_rig_profile(&mut self, name: &str) -> Result<(), String> {
        self.rig_menu_open = false;
        self.rig.select(name)?;
        if self.rig_settings_open() {
            self.rig_settings_menu = None;
            self.rig_delete_asked = false;
            self.rig.open_editor(Some(name))?;
        }
        Ok(())
    }

    pub fn rig_menu_open(&self) -> bool {
        self.rig_menu_open
    }

    pub fn toggle_rig_menu(&mut self) {
        self.rig_menu_open = !self.rig_menu_open;
    }

    /// The header button: Disconnect a connected rig, otherwise Connect;
    /// with no profile chosen it does nothing.
    pub fn press_rig_action(&mut self) {
        match self.rig.status() {
            RigStatus::NoneChosen => {}
            RigStatus::Connected => self.rig.disconnect(),
            _ => self.rig.connect(),
        }
    }

    /// Connect, and Retry after a failed connect.
    pub fn connect_rig(&mut self) {
        self.rig.connect();
    }

    /// Runs the connection test with the Frame timeout the user typed over
    /// the profile's.
    pub fn test_rig(&mut self) {
        let over = self
            .state
            .live_stack
            .as_ref()
            .map(LiveStack::typed_timing)
            .unwrap_or_default();
        self.rig.start_test(over);
    }

    /// The popover's Test connection…: closes the popover and runs the test.
    pub fn press_rig_menu_test(&mut self) {
        self.rig_menu_open = false;
        self.test_rig();
    }

    /// Closes the connection test modal; while the test runs, raises
    /// [`Self::test_close_open`] instead.
    pub fn close_rig_test(&mut self) {
        if self.rig.testing() {
            self.state.pending_test_close = true;
        } else {
            self.rig.close_test();
        }
    }

    /// Whether closing the connection test waits on the question to stop it.
    /// A test that ends meanwhile leaves the question open.
    pub fn test_close_open(&self) -> bool {
        self.state.pending_test_close
    }

    /// The test question's Cancel and ×: the modal stays open and the test
    /// keeps running.
    pub fn test_close_cancelled(&mut self) {
        self.state.pending_test_close = false;
    }

    /// `Stop test`: stops the test, leaving the rig open, and closes the
    /// modal. A no-op while the question is closed.
    pub fn test_close_confirmed(&mut self) {
        if std::mem::take(&mut self.state.pending_test_close) {
            self.rig.dismiss_test();
        }
    }

    pub fn confirm_rig_driver(&mut self) {
        self.rig.confirm_driver();
    }

    pub fn decline_rig_driver(&mut self) {
        self.rig.decline_driver();
    }

    /// Whether the Rig settings overlay is open.
    pub fn rig_settings_open(&self) -> bool {
        self.rig.editor().is_some()
    }

    /// The Rig settings overlay's open menu; empty while none is open.
    pub fn rig_settings_menu(&self) -> &str {
        self.rig_settings_menu.as_deref().unwrap_or_default()
    }

    /// Closes the popover and every overlay that shares the overlay's place.
    fn close_for_rig_settings(&mut self) {
        self.rig_menu_open = false;
        self.rig_settings_menu = None;
        self.close_projects_overlay();
        self.close_calculator();
        self.close_analytics();
        self.close_function_search();
        self.notifications.close_center();
    }

    /// Opens the Rig settings overlay on the chosen profile, closing the
    /// popover and the overlays that share its place.
    pub fn open_rig_settings(&mut self) {
        let view = self.rig.view();
        if !view.chosen {
            return;
        }
        self.close_for_rig_settings();
        if let Err(err) = self.rig.open_editor(Some(&view.name)) {
            tracing::warn!("capture profile {}: {err}", view.name);
        }
    }

    /// Opens the Rig settings overlay on a new profile, closing the popover
    /// and the overlays that share its place; needs a known configuration
    /// folder.
    pub fn open_new_rig_profile(&mut self) {
        if !self.rig.view().can_create {
            return;
        }
        self.close_for_rig_settings();
        if let Err(err) = self.rig.open_editor(None) {
            tracing::warn!("new capture profile: {err}");
        }
    }

    /// Cancel and ×: closes the overlay, leaving the stored profile as it is.
    pub fn close_rig_settings(&mut self) {
        self.rig_settings_menu = None;
        self.rig_delete_asked = false;
        self.rig.cancel_editor();
        self.emit(ShellEvent::LiveStackChanged);
    }

    /// Writes the edited profile; the overlay closes once it is saved, and a
    /// new profile's save opens the popover on the reread list.
    pub fn save_rig_settings(&mut self) {
        self.rig_settings_menu = None;
        let new = self.rig.editor().is_some_and(crate::rig::RigEditor::is_new);
        if self.rig.save_editor() && new {
            self.rig_menu_open = true;
        }
    }

    /// Whether the overlay's Delete waits for confirmation.
    pub fn rig_delete_asked(&self) -> bool {
        self.rig_delete_asked
    }

    /// Delete in the overlay's footer: asks before a saved profile is removed.
    pub fn ask_rig_profile_delete(&mut self) {
        self.rig_settings_menu = None;
        self.rig_delete_asked = self.rig.editor().is_some_and(|e| !e.is_new());
    }

    pub fn cancel_rig_profile_delete(&mut self) {
        self.rig_delete_asked = false;
    }

    /// Removes the edited profile; the overlay closes once it is removed and
    /// the popover opens on the remaining profiles.
    pub fn delete_rig_profile(&mut self) {
        self.rig_settings_menu = None;
        self.rig_delete_asked = false;
        if self.rig.delete_profile() {
            self.rig_menu_open = true;
        }
    }

    /// Opens menu `menu` of the overlay, or closes it when it is open.
    pub fn toggle_rig_settings_menu(&mut self, menu: &str) {
        self.rig_settings_menu = match self.rig_settings_menu.as_deref() {
            Some(open) if open == menu => None,
            _ => Some(menu.to_string()),
        };
    }

    /// Applies `edit` to the open overlay's editor, closing its menu.
    pub fn edit_rig_settings(&mut self, edit: impl FnOnce(&mut crate::rig::RigEditor)) {
        self.rig_settings_menu = None;
        if let Some(editor) = self.rig.editor_mut() {
            edit(editor);
        }
        // A kind or transport change can show a device field on Auto.
        self.rig.list_automatic();
    }

    /// Lists the editor's devices with `lister` instead of the system's.
    pub fn set_device_lister(&mut self, lister: DeviceLister) {
        self.rig.set_device_lister(lister);
    }

    /// The Auto switch of device field `id` in the open overlay.
    pub fn toggle_rig_device_auto(&mut self, column: Column, id: &str, on: bool) {
        self.rig_settings_menu = None;
        self.rig.set_device_auto(column, id, on);
    }

    /// The search button of device field `id`: starts a search, or stops the
    /// one that runs for it.
    pub fn press_rig_device_search(&mut self, column: Column, id: &str) {
        self.rig_settings_menu = None;
        self.rig.press_device_search(column, id);
    }

    /// Highlights a device in the "Choose a device" dialog.
    pub fn select_rig_device(&mut self, value: &str) {
        self.rig.select_device(value);
    }

    /// The dialog's Choose: writes the highlighted device into its field.
    pub fn confirm_rig_device_choice(&mut self) {
        self.rig.confirm_device_choice();
    }

    /// The dialog's Cancel and ×.
    pub fn cancel_rig_device_choice(&mut self) {
        self.rig.cancel_device_choice();
    }

    /// The Live stack tab's settings for display; `None` while it is not
    /// open. The duration reads the step calculator's time per frame.
    pub fn live_settings_view(&self) -> Option<LiveSettingsView> {
        let mut view = self.state.live_stack.as_ref().map(|live| {
            live.view(
                self.state.calculator.frame_seconds(),
                self.axis_state().as_ref(),
                self.rig.sweep(),
            )
        })?;
        if self.rig.travel_reported() == Some(false) {
            view.step_caption = "Rail travel unknown".to_owned();
        }
        Some(view)
    }

    fn edit_live_stack(&mut self, edit: impl FnOnce(&mut LiveStack)) {
        if let Some(live) = self.state.live_stack.as_mut() {
            edit(live);
            self.emit(ShellEvent::LiveStackChanged);
        }
    }

    /// A change to a range, step or Settings field: after a run it brings the
    /// next run's summary back.
    fn edit_live_settings(&mut self, edit: impl FnOnce(&mut LiveStack)) {
        self.rig.retire_capture_card();
        self.edit_live_stack(edit);
    }

    /// Whether the slot over the dock's tabs shows the next run's summary: before a run,
    /// after a refused start, and again once a range, step or Settings field
    /// changed after a run.
    pub fn live_next_run_shown(&self) -> bool {
        let run = self.rig.capture();
        matches!(run.state, CaptureState::Idle | CaptureState::Refused) || run.card_retired
    }

    /// The card of the running or ended capture, over the dock's tabs.
    pub fn live_run_card(&self) -> Option<RunCard> {
        let resumable = !self.unfinished().is_empty();
        live_stack::run_card(self.rig.capture(), resumable)
    }

    /// The capture run's frames as the Images tab lists them.
    pub fn live_frame_list(&self) -> FrameList {
        let live = self.state.live_stack.as_ref();
        live_stack::frame_list(self.rig.capture(), |frame| live?.diverged(frame))
    }

    /// Takes `text` typed into a RANGE field of the Live stack tab.
    pub fn live_edit_range(&mut self, field: RangeField, text: &str) {
        self.edit_live_settings(|live| live.edit_range(field, text));
    }

    /// Takes `text` typed into the Live stack tab's TIMING field `id`.
    pub fn live_edit_timing(&mut self, id: &str, text: &str) {
        self.edit_live_settings(|live| live.edit_timing(id, text));
    }

    /// Takes `text` typed into the Live stack tab's TURNTABLE field `id`.
    pub fn live_edit_second_axis(&mut self, id: &str, text: &str) {
        self.edit_live_settings(|live| live.edit_second_axis(id, text));
    }

    /// Moves the Live stack tab's Re-shoot passes by `delta`.
    pub fn live_step_reshoot(&mut self, delta: i64) {
        self.edit_live_settings(|live| live.step_reshoot(delta));
    }

    /// Flips the Live stack tab's Align frames switch.
    pub fn live_toggle_align_frames(&mut self) {
        self.edit_live_settings(LiveStack::toggle_align_frames);
    }

    /// The folder the Live stack tab's capture saves into; `None` while the
    /// tab is not open.
    pub fn live_output_folder(&self) -> Option<PathBuf> {
        let live = self.state.live_stack.as_ref()?;
        Some(live.output_folder().to_path_buf())
    }

    /// Sets the folder the Live stack tab's capture saves into.
    pub fn live_set_output_folder(&mut self, folder: PathBuf) {
        self.edit_live_settings(|live| live.set_output_folder(folder));
        self.refresh_capture_folder();
    }

    /// Closes the Live stack tab if `index` is its strip index, as of `now`,
    /// raising [`Self::live_close_open`] instead while its capture runs or is
    /// paused; `false` for any other index.
    fn close_live_stack_at(&mut self, index: usize, now: Instant) -> bool {
        if self.state.live_stack.is_none() || index != self.state.projects.len() {
            return false;
        }
        if !self.close_debounced(now) {
            if !self.rig.capturing() {
                self.remove_live_stack(now);
            } else {
                self.state.pending_live_close = true;
                self.emit(ShellEvent::ProjectsChanged);
            }
        }
        true
    }

    fn remove_live_stack(&mut self, now: Instant) {
        self.state.last_close = Some(now);
        self.state.live_stack = None;
        self.state.live_stack_selected = false;
        self.sync_analytics_to_active_tab();
        self.settle_tab_scroll();
        self.emit(ShellEvent::ProjectsChanged);
    }

    /// Whether closing the Live stack tab waits on the question to stop its
    /// capture. A capture that ends meanwhile leaves the question open.
    pub fn live_close_open(&self) -> bool {
        self.state.pending_live_close
    }

    /// The question's Cancel and ×: the tab stays open and the capture goes on.
    pub fn live_close_cancelled(&mut self) {
        self.state.pending_live_close = false;
        self.emit(ShellEvent::ProjectsChanged);
    }

    /// The question's confirm: stops the capture and closes the tab. A no-op
    /// while the question is closed.
    pub fn live_close_confirmed(&mut self) {
        if std::mem::take(&mut self.state.pending_live_close) {
            self.stop_capture();
            self.remove_live_stack(Instant::now());
        }
    }

    /// Sets which tab is active, if any -- clearing a frame-set-change
    /// warning still queued for whichever tab was active before, on an
    /// actual switch. The pending edit belongs to that tab's own frame
    /// list, not to whatever becomes active next.
    fn set_active_tab(&mut self, active: Option<usize>) {
        if self.state.active != active {
            self.discard_live_stroke();
            self.cancel_frame_drag();
            self.state.pending_frame_change = None;
        }
        self.state.active = active;
        if active.is_some() {
            self.state.live_stack_selected = false;
        }
        self.leave_editor_if_unfit();
        self.keep_selected_image_visible();
        self.sync_analytics_to_active_tab();
        self.refresh_source_previews();
    }

    /// "+": selects the pseudo-tab, leaving every project tab open and the
    /// strip's scroll where it is. Also closes the projects overlay, the
    /// same as a gallery card click.
    pub fn select_plus(&mut self) {
        if !self.plus_selected() {
            self.state.live_stack_selected = false;
            self.set_active_tab(None);
            self.settle_settings_scroll();
            self.emit(ShellEvent::ProjectsChanged);
        }
        self.close_projects_overlay();
    }

    /// Also closes the projects overlay, the same as a gallery card click:
    /// the tab strip and the gallery both switch to the same project one
    /// way or another.
    pub fn select_project(&mut self, index: usize) {
        if index == self.state.projects.len() && self.state.live_stack.is_some() {
            self.take_live_stack();
            return;
        }
        if index < self.state.projects.len() {
            self.set_active_tab(Some(index));
            self.settle_tab_scroll();
            self.settle_settings_scroll();
            self.emit(ShellEvent::ProjectsChanged);
        }
        self.close_projects_overlay();
    }

    /// How long after a close further close requests are ignored: 300 ms. A
    /// double-click on a tab's close glyph otherwise closes two tabs -- the
    /// first click closes one, the next tab slides under the pointer and the
    /// second click closes that one too.
    pub const CLOSE_DEBOUNCE: Duration = Duration::from_millis(300);

    /// [`Self::close_project_at`] at the current time.
    pub fn close_project(&mut self, index: usize) {
        self.close_project_at(index, Instant::now());
    }

    /// Closes tab `index` as of `now` without asking, unless a close was
    /// acted on less than [`Self::CLOSE_DEBOUNCE`] before or the tab's save
    /// is running or queued. `now` is a parameter so tests step the clock
    /// without sleeping.
    pub fn close_project_at(&mut self, index: usize, now: Instant) {
        if self.close_live_stack_at(index, now) {
            return;
        }
        if let Some(tab) = self.state.projects.get(index)
            && !self.saving_tab(tab.id)
            && !self.close_debounced(now)
        {
            self.remove_tab(index, now);
        }
    }

    /// [`Self::request_close_at`] at the current time -- what every close
    /// path of the window calls.
    pub fn request_close(&mut self, index: usize) {
        self.request_close_at(index, Instant::now());
    }

    /// Asks to close tab `index` as of `now`: a tab with a modified live, an
    /// in-memory checkpoint or a queued delete raises [`Self::pending_close`]
    /// and stays open; any other tab closes at once. A no-op out of range,
    /// inside [`Self::CLOSE_DEBOUNCE`], while a quit, fuse or restore
    /// question is open, or for a tab whose save is running or queued.
    pub fn request_close_at(&mut self, index: usize, now: Instant) {
        if self.state.pending_quit
            || self.state.pending_fuse.is_some()
            || self.state.pending_restore.is_some()
            || self.state.pending_checkpoint_delete.is_some()
        {
            return;
        }
        if self.close_live_stack_at(index, now) {
            return;
        }
        let Some(tab) = self.state.projects.get(index) else {
            return;
        };
        if self.close_debounced(now) || self.saving_tab(tab.id) {
            return;
        }
        if !tab.loses_on_close() {
            self.remove_tab(index, now);
        } else {
            self.state.pending_close = Some(tab.id);
            self.emit(ShellEvent::ProjectsChanged);
        }
    }

    fn close_debounced(&self, now: Instant) -> bool {
        self.state
            .last_close
            .is_some_and(|last| now.saturating_duration_since(last) < Self::CLOSE_DEBOUNCE)
    }

    /// Closes tab `index`, re-selecting its neighbour -- "+" when the last
    /// tab closes, and "+" stays selected if it already was.
    fn remove_tab(&mut self, index: usize, now: Instant) {
        self.cancel_frame_drag();
        self.state.last_close = Some(now);
        let closed = self.state.projects.remove(index);
        self.state.analytics.cache.remove(&closed.id);
        if self.state.analytics.tab == Some(closed.id) {
            self.stop_analytics_count();
        }
        if self.state.pending_close == Some(closed.id) {
            self.state.pending_close = None;
        }
        if self
            .state
            .pending_fuse
            .is_some_and(|(id, _)| id == closed.id)
        {
            self.state.pending_fuse = None;
        }
        if self
            .state
            .pending_restore
            .as_ref()
            .is_some_and(|(id, _)| *id == closed.id)
        {
            self.state.pending_restore = None;
        }
        if self
            .state
            .pending_checkpoint_delete
            .as_ref()
            .is_some_and(|(id, _)| *id == closed.id)
        {
            self.state.pending_checkpoint_delete = None;
        }
        let mut compact_path = None;
        if let GuiProject::Opened(project) = &closed.project {
            let _ =
                std::fs::remove_dir_all(job::plane_cache_dir(&self.scratch_root(), project.path()));
            compact_path = Some(project.path().to_path_buf());
        }
        remove_in_memory(&closed.held);
        if let Some(parked) = &closed.parked {
            remove_held(std::slice::from_ref(&parked.held));
        }
        // A closed tab leaves the queue by its own id -- no renumbering by
        // index is needed for the tabs behind it.
        self.job.queue.retain(|&id| id != closed.id);
        self.renumber_queue();
        // Closing another tab never moves the selection: only the indices
        // after the removed one shift down by one -- not the tab switch
        // `set_active_tab` guards against, so a still-active tab's own
        // pending warning survives the renumbering.
        let closed_was_active = self.state.active == Some(index);
        self.state.active = match self.state.active {
            Some(active) if active == index && !self.state.projects.is_empty() => {
                Some(index.min(self.state.projects.len() - 1))
            }
            Some(active) if active > index => Some(active - 1),
            Some(active) if active < index => Some(active),
            _ => None,
        };
        if closed_was_active {
            self.state.pending_frame_change = None;
        }
        // The tab's file handle is closed before the file is rewritten.
        drop(closed);
        if let Some(path) = compact_path {
            self.state
                .compactions
                .lock()
                .expect("no thread panicked while holding the compactions")
                .push(std::thread::spawn(move || job::compact_quietly(&path)));
        }
        self.leave_editor_if_unfit();
        if closed_was_active {
            self.keep_selected_image_visible();
        }
        self.refresh_source_previews();
        // A close renumbers every later tab down by one, so an index-shaped
        // owner marker can end up comparing equal to a *different* tab --
        // force a reload rather than trust the comparison.
        self.state.canvas_dirty = true;
        self.settle_tab_scroll();
        self.settle_settings_scroll();
        self.sync_analytics_to_active_tab();
        self.emit(ShellEvent::ProjectsChanged);
    }

    // -- The projects overlay: its toggle, its gallery and the rail's
    // actions the overlay itself does not draw. --

    /// Installs the `Recent` list loaded at startup and the config
    /// directory every table's save writes `settings.toml` into --
    /// `main.rs`'s own read, mirroring `install_input_table`; this crate's
    /// one exception to "no fs touch in `controller.rs`" is
    /// [`recent::save`]/[`recent::load`] themselves, which live in
    /// `crate::recent`, not here.
    pub fn install_recent(&mut self, entries: Vec<recent::RecentEntry>, config_dir: PathBuf) {
        self.state.recent = entries;
        self.state.config_dir = Some(config_dir);
    }

    /// Holds the `run`th fuse run started after this call (counted from 1)
    /// in its fuse stage until it has been running for `floor`. Pause,
    /// resume and cancel act on it as on any run, and its output is
    /// unchanged.
    pub fn set_slow_run(&mut self, run: usize, floor: Duration) {
        self.slow_run = Some((run, floor));
        self.runs_started = 0;
    }

    /// Test-only: makes every fuse run started after this call wait at
    /// `hold` while it aligns.
    pub fn hold_alignment_for_test(&mut self, hold: Arc<job::AlignHold>) {
        self.align_hold_for_test = Some(hold);
    }

    /// Test-only: holds the fuse stage of the current run and of later ones
    /// once `units` units have started; `None` releases them. Pause, resume
    /// and cancel act on a held run, and its output is unchanged.
    pub fn hold_fuse_after_for_test(&mut self, units: Option<usize>) {
        self.fuse_hold_for_test = units;
        if let Some(control) = &self.job.control {
            control.set_unit_limit(units.unwrap_or(usize::MAX));
        }
    }

    /// Makes every folder or project load wait `hold` before it reads
    /// anything, keeping [`Self::load_in_flight`] true meanwhile.
    pub fn set_open_hold(&mut self, hold: Duration) {
        self.open_hold = hold;
    }

    /// The rail's own `Recent` rows, dates rendered against `now_unix` --
    /// a parameter rather than a live clock read, so a test controls it.
    pub fn recent_rows(&self, now_unix: i64) -> Vec<RecentRow> {
        self.state
            .recent
            .iter()
            .map(|e| RecentRow {
                name: e.name.clone(),
                folder: e.folder.display().to_string(),
                date_text: recent::format_date(e.opened_at, now_unix),
            })
            .collect()
    }

    /// Records `name`/`folder`/`path` at the front of the `Recent` list and
    /// persists it, if a config directory resolved at startup. A write
    /// failure is logged but never a reason to interrupt an open or a save: the
    /// `Recent` list stays correct in memory for the rest of the session.
    fn record_recent(&mut self, name: String, folder: PathBuf, path: PathBuf, opened_at: i64) {
        recent::record(&mut self.state.recent, name, folder, path, opened_at);
        if let Some(dir) = &self.state.config_dir
            && let Err(e) = recent::save(dir, &self.state.recent)
        {
            tracing::warn!(error = %e, "the Recent list could not be saved");
        }
    }

    /// Records the saved project at `path` as opened now: its stem for a
    /// name, its parent directory for a folder. Shared by an open of a
    /// `.ffp` and a save that wrote one.
    fn record_saved_project(&mut self, path: &Path) {
        let opened_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        self.record_recent(
            entry::project_title(path),
            path.parent().unwrap_or(path).to_path_buf(),
            path.to_path_buf(),
            opened_at,
        );
    }

    /// Test-only wrapper to exercise a save failure without driving a
    /// whole project open.
    pub fn record_recent_for_test(
        &mut self,
        name: String,
        folder: PathBuf,
        path: PathBuf,
        opened_at: i64,
    ) {
        self.record_recent(name, folder, path, opened_at);
    }

    /// Opens the `Recent` row at `index`: an already-open tab for that
    /// target is selected instead of opened again, closing the overlay the
    /// same as a fresh open; otherwise the target is opened through
    /// [`Self::open_paths`], which itself refuses a target that no longer
    /// exists. A no-op, starting no worker, when `index` is out of range or
    /// a load is already in flight.
    pub fn open_recent(&mut self, index: usize) -> Option<std::thread::JoinHandle<()>> {
        if self.state.load.in_flight {
            return None;
        }
        let entry = self.state.recent.get(index)?;
        let target = entry.path.clone();
        if let Some(tab_index) = self
            .state
            .projects
            .iter()
            .position(|t| project_identity_path(&t.project) == target)
        {
            self.select_project(tab_index);
            return None;
        }
        self.open_paths(&[target])
    }

    /// Whether the projects overlay is open.
    pub fn projects_overlay_open(&self) -> bool {
        self.state.overlay_open
    }

    /// Opens the overlay, or closes it if it is already open -- the
    /// four-square button's own toggle, and `Esc`'s.
    pub fn toggle_projects_overlay(&mut self) {
        self.state.overlay_open = !self.state.overlay_open;
        if self.state.overlay_open {
            self.close_calculator();
            self.close_analytics();
            self.close_function_search();
        }
        self.state.overlay_survives_load = self.state.overlay_open && self.load_in_flight();
        self.notifications
            .set_projects_open(self.state.overlay_open);
        self.set_gallery_scroll(self.state.gallery_scroll_y);
        self.emit(ShellEvent::OverlayChanged);
    }

    /// Closes the overlay if it is open; a no-op otherwise.
    pub fn close_projects_overlay(&mut self) {
        if self.state.overlay_open {
            self.state.overlay_open = false;
            self.state.overlay_survives_load = false;
            self.notifications.set_projects_open(false);
            self.emit(ShellEvent::OverlayChanged);
        }
    }

    /// Whether the step calculator overlay is open.
    pub fn calculator_open(&self) -> bool {
        self.state.calculator_open
    }

    /// Opens the step calculator, closing the projects overlay and the
    /// notification center, or closes it if it is open.
    pub fn toggle_calculator(&mut self) {
        if self.state.calculator_open {
            self.close_calculator();
            return;
        }
        self.close_projects_overlay();
        self.close_analytics();
        self.close_function_search();
        self.notifications.close_center();
        self.close_rig_settings();
        self.state.calculator_open = true;
        self.emit(ShellEvent::CalculatorChanged);
    }

    /// Closes the step calculator if it is open; a no-op otherwise.
    pub fn close_calculator(&mut self) {
        if self.state.calculator_open {
            self.state.calculator_open = false;
            self.emit(ShellEvent::CalculatorChanged);
        }
    }

    /// Whether the Analytics overlay is open.
    pub fn analytics_open(&self) -> bool {
        self.state.analytics.open
    }

    /// What the Analytics overlay shows.
    pub fn analytics_view(&self) -> &AnalyticsView {
        &self.state.analytics.view
    }

    /// The frame position the Analytics overlay marks: the active tab's
    /// selected frame, while the overlay lists that tab's two or more rows and
    /// no checkpoint stands in for the frame on the left.
    pub fn analytics_selected_frame(&self) -> Option<usize> {
        let tab = self.state.active()?;
        if self.state.analytics.tab != Some(tab.id) {
            return None;
        }
        let rows = match &self.state.analytics.view {
            AnalyticsView::Counting(rows) | AnalyticsView::Rows(rows, _) => rows.len(),
            _ => return None,
        };
        (rows >= 2 && tab.selected < rows && tab.listed_source().is_none()).then_some(tab.selected)
    }

    /// Makes every Analytics count wait `hold` before it reads anything.
    pub fn set_analytics_hold(&mut self, hold: Duration) {
        self.analytics_hold = hold;
    }

    /// Makes every Analytics count read in tiles of `size`.
    pub fn set_analytics_tile_size(&mut self, size: u32) {
        self.analytics_tile_size = Some(size);
    }

    /// Makes every Analytics count wait `pause` after each finished tile.
    pub fn set_analytics_tile_pause(&mut self, pause: Duration) {
        self.analytics_tile_pause = pause;
    }

    /// Starts the count of every loaded stack in the background, following
    /// the active tab, when `on`; a controller starts with it off.
    pub fn set_analytics_background(&mut self, on: bool) {
        self.analytics_background = on;
    }

    /// How hard the live count works; `None` while no count exists.
    pub fn analytics_count_priority(&self) -> Option<CountPriority> {
        let control = self.state.analytics.control.as_ref()?;
        Some(if control.held() {
            CountPriority::Held
        } else if control.admission_cap() == 1 {
            CountPriority::Low
        } else {
            CountPriority::Normal
        })
    }

    /// Opens the Analytics overlay over the active stack, closing the
    /// projects overlay, the calculator and the notification center. It
    /// shows the stack's finished count at once, speeds up the count already
    /// running, or starts one on a worker; with no stack open it waits for
    /// one. Closes it when it is open. Returns the worker's join handle when
    /// a count started; [`Self::settle_analytics`] applies its snapshots.
    pub fn toggle_analytics(&mut self) -> Option<std::thread::JoinHandle<()>> {
        if self.state.analytics.open {
            self.close_analytics();
            return None;
        }
        self.close_projects_overlay();
        self.close_calculator();
        self.close_function_search();
        self.notifications.close_center();
        if matches!(self.state.analytics.view, AnalyticsView::Failed(_)) {
            self.stop_analytics_count();
        }
        self.state.analytics.open = true;
        let before = self.state.analytics.generation;
        self.sync_analytics_to_active_tab();
        self.emit(ShellEvent::AnalyticsChanged);
        let analytics = &mut self.state.analytics;
        if analytics.generation != before {
            analytics.worker.take()
        } else {
            None
        }
    }

    /// Closes the Analytics overlay and lowers its count, which keeps
    /// running; a no-op while closed.
    pub fn close_analytics(&mut self) {
        if !self.state.analytics.open {
            return;
        }
        self.state.analytics.open = false;
        self.apply_analytics_priority();
        self.emit(ShellEvent::AnalyticsChanged);
    }

    /// Takes the worker started by a tab switch while the overlay was open.
    pub fn take_analytics_worker(&mut self) -> Option<std::thread::JoinHandle<()>> {
        self.state.analytics.worker.take()
    }

    /// Applies the parked snapshot of the current generation, caching a
    /// finished count under its tab; one of an abandoned count changes nothing.
    pub fn settle_analytics(&mut self) {
        let analytics = &mut self.state.analytics;
        let parked = analytics
            .outcome
            .lock()
            .expect("no thread panicked while holding the analytics outcome")
            .take();
        let Some((generation, snapshot)) = parked else {
            return;
        };
        if generation != analytics.generation {
            return;
        }
        analytics.view =
            match snapshot {
                AnalyticsSnapshot::Partial(counts) => AnalyticsView::Counting(
                    analytics::build_rows(&analytics.frames, &counts, RowValue::Partial),
                ),
                AnalyticsSnapshot::Done(Ok(areas)) => {
                    let view = analytics::finished_view(&analytics.frames, &areas);
                    if let Some(tab) = analytics.tab {
                        analytics
                            .cache
                            .insert(tab, (analytics.frames.clone(), areas));
                    }
                    view
                }
                AnalyticsSnapshot::Done(Err(message)) => AnalyticsView::Failed(message),
            };
        self.emit(ShellEvent::AnalyticsChanged);
    }

    /// Stops a moving rail and closes the rig, then abandons the count in
    /// flight and waits, a few seconds at most, for its threads to end, so
    /// none still reads frames or drives the graphics device while the
    /// process tears down.
    pub fn stop_background_work(&mut self) {
        self.rig.shutdown();
        self.stop_analytics_count();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&self.state.analytics.running) > 1 {
            if Instant::now() >= deadline {
                tracing::warn!(
                    generation = self.state.analytics.generation,
                    threads = Arc::strong_count(&self.state.analytics.running) - 1,
                    "the sharp-areas count was still running at exit"
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Abandons the count in flight; a result it parks later is dropped.
    fn stop_analytics_count(&mut self) {
        let analytics = &mut self.state.analytics;
        if let Some(control) = analytics.control.take() {
            control.cancel();
        }
        analytics.generation += 1;
        analytics.tab = None;
        analytics.frames.clear();
    }

    /// Sets how hard the live count works. Open: all workers, one while a
    /// stacking or export job runs. Closed: one worker, held while a job runs.
    /// Held as well while an exact pane read is pending and until
    /// [`job::INTERACTION_QUIET`] after the last canvas action; that hold
    /// ends by itself.
    fn apply_analytics_priority(&self) {
        let analytics = &self.state.analytics;
        let Some(control) = &analytics.control else {
            return;
        };
        let job_running = self.job.control.is_some() || self.state.export.in_flight.is_some();
        control.set_admission_cap((!analytics.open || job_running).then_some(1));
        control.set_held((!analytics.open && job_running) || analytics.exact_read_pending);
        if let Some(acted) = self.job.last_canvas_action {
            control.hold_until(acted + job::INTERACTION_QUIET);
        }
    }

    /// Tells the count whether an exact pane read is pending: while one is,
    /// the count starts no further work, so the read has the cores to itself.
    /// The first report of none pending after an open settled, whether the
    /// frame was shown or its read failed, ends the open's wait for it.
    pub fn set_exact_read_pending(&mut self, pending: bool) {
        if !pending && let Some(opening) = &mut self.opening {
            opening.frame = false;
            self.end_settled_opening();
        }
        if self.state.analytics.exact_read_pending != pending {
            self.state.analytics.exact_read_pending = pending;
            self.apply_analytics_priority();
        }
    }

    /// Whether the live count is held as of `now`; `None` without one.
    pub fn analytics_held_at_for_test(&self, now: Instant) -> Option<bool> {
        let control = self.state.analytics.control.as_ref()?;
        Some(control.held_at(now))
    }

    /// Whether the thumbnail worker is held as of `now`; `None` without one.
    pub fn previews_held_at_for_test(&self, now: Instant) -> Option<bool> {
        Some(self.previews.as_ref()?.held_at(now))
    }

    /// Tab `id`'s session reader when a count may read through it: a RAW
    /// project developed at the default precision. The count then scores the
    /// half-precision develop the editor shows, so on a near-tie tile it can
    /// name another frame than a count that opens the frames itself.
    fn analytics_session_reader(&self, id: u64) -> Option<crate::canvas::SharedFrames> {
        let tab = self.state.projects.iter().find(|tab| tab.id == id)?;
        let reader = &tab.edit.as_ref()?.sources;
        (reader.develop_counts().is_some() && tab.raw_precision() == job::RawPrecision::default())
            .then(|| Arc::clone(reader))
    }

    /// Starts a count over `frames` of tab `id`, abandoning the one in flight.
    /// It reads through `session` when given.
    fn start_analytics_count(
        &mut self,
        id: u64,
        frames: Vec<PathBuf>,
        session: Option<crate::canvas::SharedFrames>,
    ) {
        let sink = self.sink.clone();
        let hold = self.analytics_hold;
        let tile_pause = self.analytics_tile_pause;
        let tile_size = self.analytics_tile_size;
        let backend = focusforge_gpu::harness::sharpness_backend_for(
            !self.performance.gpu,
            self.performance.max_vram_bytes(),
        );
        let scratch = self.scratch_root().join("developed");
        self.stop_analytics_count();
        let analytics = &mut self.state.analytics;
        analytics.tab = Some(id);
        analytics.frames = frames.clone();
        analytics.sharing = session.is_some();
        analytics.view = AnalyticsView::Counting(analytics::pending_rows(&frames));
        let control = job::JobControl::new();
        analytics.control = Some(Arc::clone(&control));
        let generation = analytics.generation;
        let slot = Arc::clone(&analytics.outcome);
        let running = Arc::clone(&analytics.running);
        // The develop pass sizes its workers from the cap set here.
        self.apply_analytics_priority();
        self.state.analytics.worker = Some(std::thread::spawn(move || {
            let _running = running;
            tracing::debug!(generation, "sharp-areas count started");
            let _ended = CountEnd(generation);
            std::thread::sleep(hold);
            // Parks `snapshot` over an unsettled one, unless a newer count
            // already parked; the event is sent only when the slot was empty,
            // so a fast count leaves at most one event pending.
            let park = |snapshot: AnalyticsSnapshot| {
                let mut parked = slot
                    .lock()
                    .expect("no thread panicked while holding the analytics outcome");
                if parked
                    .as_ref()
                    .is_some_and(|(newer, _)| *newer > generation)
                {
                    return;
                }
                let was_empty = parked.is_none();
                *parked = Some((generation, snapshot));
                drop(parked);
                if was_empty && let Some(sink) = &sink {
                    sink(ShellEvent::AnalyticsReady);
                }
            };
            // A stopped count parks nothing, so it cannot replace the
            // snapshot of the count that superseded it.
            let result = match analytics::count_frames(
                &frames,
                session.as_deref(),
                &scratch,
                tile_size,
                &*control,
                &mut |counts| {
                    park(AnalyticsSnapshot::Partial(counts.to_vec()));
                    std::thread::sleep(tile_pause);
                },
                backend,
            ) {
                Ok(areas) => Ok(areas),
                Err(CountError::Failed(message)) => Err(message),
                Err(CountError::Stopped) => return,
            };
            park(AnalyticsSnapshot::Done(result));
        }));
        self.emit(ShellEvent::AnalyticsChanged);
    }

    /// Follows the active tab while the overlay is open or the background
    /// count is on: keeps the count of the active stack's frame list running,
    /// shows its finished count, or starts one; waits when no stack is left.
    fn sync_analytics_to_active_tab(&mut self) {
        if !self.state.analytics.open && !self.analytics_background {
            self.apply_analytics_priority();
            return;
        }
        let active = self.state.active().map(|tab| (tab.id, tab.frames.clone()));
        let Some((id, frames)) = active else {
            let view = match (self.selected_live_stack(), &self.rig.sweep().report) {
                (Some(_), Some(report)) => {
                    analytics::capture_view(&report.visits, report.range.ok())
                }
                (Some(_), None) => AnalyticsView::NoSweep,
                (None, _) => AnalyticsView::Waiting,
            };
            if self.state.analytics.view != view {
                self.stop_analytics_count();
                self.state.analytics.view = view;
                self.emit(ShellEvent::AnalyticsChanged);
            }
            return;
        };
        let session = self.analytics_session_reader(id);
        let analytics = &mut self.state.analytics;
        let known = analytics.tab == Some(id) && analytics.frames == frames;
        if known
            && matches!(
                analytics.view,
                AnalyticsView::Counting(_) | AnalyticsView::Failed(_)
            )
            && (analytics.sharing || session.is_none())
        {
            // The count in flight (or its failure) stands, unless a session
            // opened since it started that it can read through.
        } else if let Some((_, areas)) = analytics
            .cache
            .get(&id)
            .filter(|(counted, _)| *counted == frames)
        {
            let view = analytics::finished_view(&frames, areas);
            self.stop_analytics_count();
            let analytics = &mut self.state.analytics;
            analytics.tab = Some(id);
            analytics.frames = frames;
            analytics.view = view;
            self.emit(ShellEvent::AnalyticsChanged);
        } else {
            analytics.cache.remove(&id);
            self.start_analytics_count(id, frames, session);
        }
        self.apply_analytics_priority();
    }

    /// The calculator's entries and read-outs for display. On the Live stack
    /// tab a sixth field, Wait before shot, shows that tab's `settle_s`.
    pub fn calculator_view(&self) -> CalculatorView {
        let mut view = self.state.calculator.view();
        if let Some(live) = self.selected_live_stack() {
            let settle = live.timing_field(SETTLE_ID);
            let caption = settle
                .label
                .split_once(" (")
                .map_or(settle.label.as_str(), |(head, _)| head)
                .to_string();
            let value = format!("{} s", trimmed(live.timing_value(SETTLE_ID)));
            view.entered.push((caption, value));
            view.fields.push(Some(settle));
        }
        view
    }

    fn selected_live_stack(&self) -> Option<&LiveStack> {
        self.state
            .live_stack
            .as_ref()
            .filter(|_| self.state.live_stack_selected)
    }

    /// "Apply values" on the Live stack tab: hands the plan's step and depth
    /// range to its RANGE fields and closes the calculator.
    pub fn calculator_apply(&mut self) {
        if self.selected_live_stack().is_none() {
            return;
        }
        let step_nm = self.state.calculator.plan().step_nm;
        let range_mm = self.state.calculator.range_mm();
        self.edit_live_settings(|live| live.apply_plan(step_nm, range_mm));
        self.close_calculator();
    }

    /// Selects the calculator's optics by its variant label.
    pub fn calculator_set_optics(&mut self, label: &str) {
        self.state.calculator.set_optics(label);
        self.emit(ShellEvent::CalculatorChanged);
    }

    /// Takes `text` typed into the calculator's field slot `slot`.
    pub fn calculator_edit(&mut self, slot: usize, text: &str) {
        if slot == SETTLE_SLOT {
            if self.selected_live_stack().is_some() {
                self.live_edit_timing(SETTLE_ID, text);
            }
            return;
        }
        self.state.calculator.edit(slot, text);
        self.emit(ShellEvent::CalculatorChanged);
    }

    /// Stops a moving rail, a running sweep or a connection test when the pressed
    /// key is bound to `stop-motion`, and returns whether the key was taken. A
    /// running or paused capture is asked about first, and stopped by a second
    /// press; the `repeat` of a held key answers nothing. Stop alone also answers
    /// to its key with extra modifiers held.
    pub fn stop_key(&mut self, text: &str, mods: Modifiers, repeat: bool) -> bool {
        let Some(key) = text.chars().next() else {
            return false;
        };
        if !self.rig.rail_moving() {
            return false;
        }
        let key = key.to_lowercase().next().unwrap_or(key);
        let stops = [mods, Modifiers::NONE].into_iter().any(|mods| {
            let trigger = Trigger::Key { key, mods };
            self.state.input.table.action(&trigger, ShellMode::Stacking) == Some(Action::StopMotion)
        });
        if stops {
            let asks = self.rig.capturing()
                && !self.rig.capture().stopping
                && !self.state.pending_series_stop;
            if asks {
                self.state.pending_series_stop = true;
                self.emit(ShellEvent::ProjectsChanged);
            } else if !(repeat && self.state.pending_series_stop) {
                self.stop_jog();
            }
        }
        stops
    }

    /// A key press against the window's five fixed shortcuts -- `Esc` and
    /// `Ctrl+N/O/S/W` -- checked before [`Self::key`]'s rebindable table, so
    /// none of the five can be shadowed by a user's rebind. The four
    /// Ctrl-chords apply anywhere in the window, whether or not the overlay
    /// is open; none of them acts while [`Self::modal_open`] holds. `Esc`
    /// closes an open refusal first (it paints above the overlay), else an
    /// open overlay. Every other key press reads
    /// [`ChromeKey::None`] and falls through unchanged.
    pub fn chrome_key(&mut self, text: &str, mods: Modifiers) -> ChromeKey {
        let Some(key) = text.chars().next() else {
            return ChromeKey::None;
        };
        if key == '\u{1b}' {
            if self.state.refusal_open {
                self.dismiss_refusal();
                return ChromeKey::RefusalDismissed;
            }
            if self.state.overlay_open {
                self.close_projects_overlay();
                return ChromeKey::Consumed;
            }
            if self.state.calculator_open {
                self.close_calculator();
                return ChromeKey::Consumed;
            }
            if self.state.analytics.open {
                self.close_analytics();
                return ChromeKey::Consumed;
            }
            if self.state.live_stack_selected && self.rig_settings_open() {
                self.close_rig_settings();
                return ChromeKey::Consumed;
            }
            if self.state.function_bar.search_open {
                self.close_function_search();
                return ChromeKey::Consumed;
            }
            if self.state.brush.open_flyout.is_some() {
                self.close_function_flyout();
                return ChromeKey::Consumed;
            }
            return ChromeKey::None;
        }
        if !mods.ctrl {
            return ChromeKey::None;
        }
        let key = key.to_ascii_lowercase();
        if !matches!(key, 'n' | 'o' | 's' | 'w') {
            return ChromeKey::None;
        }
        if self.modal_open() {
            return ChromeKey::Consumed;
        }
        match key {
            'n' => ChromeKey::NewProject,
            'o' => ChromeKey::OpenProject,
            's' if self.save_enabled() => ChromeKey::SaveProject,
            'w' => {
                if let Some(i) = self.active_project() {
                    self.request_close(i);
                }
                ChromeKey::Consumed
            }
            // A disabled `Ctrl+S`.
            _ => ChromeKey::Consumed,
        }
    }

    /// The gallery's own heading: `"Open projects"` while every attempt this
    /// session opened, `"Projects"` the moment any did not.
    pub fn gallery_heading(&self) -> &'static str {
        if self.state.failures.is_empty() {
            "Open projects"
        } else {
            "Projects"
        }
    }

    /// The gallery's own count line, beside its heading: `"N open"`, or
    /// `"N · M did not open"` once a failure card exists.
    pub fn gallery_count_text(&self) -> String {
        if self.state.failures.is_empty() {
            format!("{} open", self.state.projects.len())
        } else {
            format!(
                "{} · {} did not open",
                self.state.projects.len() + self.state.failures.len(),
                self.state.failures.len()
            )
        }
    }

    /// Every card the gallery shows, positioned on the grid: one per open
    /// project, then one per stack that did not become one this session.
    /// `crate::bridge` is the one place this crosses into Slint.
    pub fn project_cards(&self) -> Vec<CardView> {
        let columns = overlay::columns(self.state.gallery_width);
        let running = self.running_tab();
        let progress = if running.is_some() {
            self.job.observer.as_ref().and_then(|o| o.last_progress())
        } else {
            None
        };
        let mut cards = Vec::with_capacity(self.state.projects.len() + self.state.failures.len());
        for (i, tab) in self.state.projects.iter().enumerate() {
            let fusing = running == Some(i);
            let frame_count = entry::tab_frame_count(&tab.project);
            let phase_line = fusing
                .then(|| job::phase_line(&tab.run, progress.as_ref()))
                .flatten();
            // A live run takes priority over the failure panel; the failure
            // stays underneath until a success clears it.
            let showing_failure = tab.failure.as_ref().filter(|_| !job::is_live(&tab.run));
            let (kind, headline, stage, reason, action_label) = match showing_failure {
                Some(failure) => (
                    failure.kind.card_kind().to_string(),
                    failure.kind.headline().to_string(),
                    failure.stage.clone(),
                    failure.reason.clone(),
                    failure.kind.action_label().to_string(),
                ),
                None => (
                    "open".to_string(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                ),
            };
            let (x, y) = overlay::card_origin(cards.len(), columns);
            cards.push(CardView {
                kind,
                opened: true,
                current: self.state.active == Some(i),
                unsaved: tab.unsaved(),
                fusing,
                fusing_fraction: if fusing {
                    job::bar_fraction(progress.as_ref())
                } else {
                    0.0
                },
                project_name: tab.title.clone(),
                meta_text: open_card_meta(
                    frame_count,
                    tab.listed_checkpoint_count(),
                    phase_line.as_deref(),
                ),
                headline,
                stage,
                reason,
                action_label,
                picture: tab.thumbnail.clone(),
                x,
                y,
            });
        }
        for failure in &self.state.failures {
            let (x, y) = overlay::card_origin(cards.len(), columns);
            cards.push(CardView {
                kind: failure.kind.card_kind().to_string(),
                opened: false,
                current: false,
                unsaved: false,
                fusing: false,
                fusing_fraction: 0.0,
                project_name: failure.title.clone(),
                meta_text: failure.meta.clone(),
                headline: failure.kind.headline().to_string(),
                stage: failure.stage.clone(),
                reason: failure.reason.clone(),
                action_label: failure.kind.action_label().to_string(),
                picture: None,
                x,
                y,
            });
        }
        cards
    }

    /// Records a `Not a project` `card`, replacing any card already held for
    /// the same path.
    fn record_failure(&mut self, card: FailureCard) {
        self.state.failures.retain(|c| c.path != card.path);
        self.state.failures.push(card);
        self.emit(ShellEvent::OverlayChanged);
    }

    /// Clears any `Not a project` card held for `path` -- what a path
    /// opening successfully does to whichever such card stood for its last
    /// attempt.
    fn clear_failure(&mut self, path: &Path) {
        let before = self.state.failures.len();
        self.state.failures.retain(|c| c.path != path);
        if self.state.failures.len() != before {
            self.emit(ShellEvent::OverlayChanged);
        }
    }

    /// A gallery card's own click, by its position in [`Self::project_cards`]:
    /// switches to that project and closes the overlay for an open card, a
    /// no-op for a not-opened one -- there is nothing to switch to.
    pub fn select_gallery_card(&mut self, index: usize) {
        if index >= self.state.projects.len() {
            return;
        }
        // Closes the overlay too -- `select_project`'s own job now.
        self.select_project(index);
    }

    /// The card at gallery index `index`'s own kind string, if it is showing
    /// a failure -- what `crate::bridge` reads before deciding whether its
    /// action needs the folder picker. Reads the tab's own failure for an
    /// open project's card, the `Not a project` list for the rest.
    pub fn gallery_failure_kind(&self, index: usize) -> Option<&'static str> {
        if let Some(tab) = self.state.projects.get(index) {
            return tab.failure.as_ref().map(|f| f.kind.card_kind());
        }
        let failure_index = index.checked_sub(self.state.projects.len())?;
        self.state
            .failures
            .get(failure_index)
            .map(|f| f.kind.card_kind())
    }

    /// `Run again` on a `Stacking failed`/`Cancelled` card: re-runs that tab's
    /// own kept request. Never more than one card's worth of work: a no-op
    /// while any run is already live, or with no matching failure, or with
    /// no request kept for it. A tab whose live holds ops raises
    /// [`Self::pending_fuse_copy`] instead and returns `false`. Returns
    /// whether a run started.
    pub fn run_gallery_action(&mut self, index: usize) -> bool {
        self.run_gallery_action_at(index, false)
    }

    /// [`Self::run_gallery_action`]; `confirmed` skips the question about
    /// unsaved ops.
    fn run_gallery_action_at(&mut self, index: usize, confirmed: bool) -> bool {
        if self.any_job_running() {
            return false;
        }
        let Some(tab) = self.state.projects.get(index) else {
            return false;
        };
        let Some(failure) = &tab.failure else {
            return false;
        };
        if !matches!(failure.kind, FailureKind::Failed | FailureKind::Cancelled) {
            return false;
        }
        let Some(request) = tab.request.clone() else {
            return false;
        };
        if !confirmed && self.ask_before_fuse(index, FuseEntry::RunAgain) {
            return false;
        }
        self.state.active = Some(index);
        self.run_request(index, request);
        true
    }

    /// Verifies `folder` against `target`'s recorded sources by content
    /// hash, off the event loop (a reference-scale stack is tens of
    /// gigabytes). [`Self::settle_locate`] applies a verified folder or
    /// raises the refusal dialog for a refused one. `None` with nothing to
    /// verify against, or while a previous verification is still running.
    pub fn locate_frames(
        &mut self,
        target: entry::LocateTarget,
        folder: PathBuf,
    ) -> Option<std::thread::JoinHandle<()>> {
        if self.state.locate.in_flight {
            return None;
        }
        let sources = match target {
            entry::LocateTarget::Mismatch => self.state.pending_mismatch.as_ref()?.sources.clone(),
            entry::LocateTarget::Tab(id) => {
                let index = self.tab_index(id)?;
                let tab = &self.state.projects[index];
                let GuiProject::Opened(project) = &tab.project else {
                    return None;
                };
                project.manifest().sources.clone()
            }
        };
        self.state.locate.in_flight = true;
        let sink = self.sink.clone();
        let outcome_slot = Arc::clone(&self.state.locate.outcome);
        Some(std::thread::spawn(move || {
            let result = entry::verify_folder(&sources, &folder);
            let meta = match &result {
                Ok(paths) if matches!(target, entry::LocateTarget::Tab(_)) => {
                    images::read_metadata(paths)
                }
                _ => HashMap::new(),
            };
            *outcome_slot
                .lock()
                .expect("no thread panicked while holding the locate outcome") = Some(LocateScan {
                target,
                folder,
                result,
                meta,
            });
            if let Some(sink) = &sink {
                sink(ShellEvent::LocateReady);
            }
        }))
    }

    /// Whether a background `Find frames…` verification is still running.
    pub fn locate_in_flight(&self) -> bool {
        self.state.locate.in_flight
    }

    /// Picks up the parked outcome of a settled [`Self::locate_frames`] and
    /// applies it: a verified folder relocates the target's frames and
    /// clears its failure and notice; a refused one raises the refusal
    /// dialog, leaving the card, frames and pending mismatch untouched.
    pub fn settle_locate(&mut self) {
        let Some(scan) = self
            .state
            .locate
            .outcome
            .lock()
            .expect("no thread panicked while holding the locate outcome")
            .take()
        else {
            return;
        };
        self.state.locate.in_flight = false;
        match scan.result {
            Ok(paths) => match scan.target {
                entry::LocateTarget::Mismatch => {
                    if let Some(pending) = self.state.pending_mismatch.take() {
                        match entry::reopen_relocated(&pending.path, scan.folder) {
                            Some(project) => {
                                self.accept(
                                    Opened {
                                        projects: vec![project],
                                        skipped: Vec::new(),
                                        capture_times: HashMap::new(),
                                    },
                                    Vec::new(),
                                );
                            }
                            None => {
                                self.refuse_message(
                                    "This project cannot be opened",
                                    RefusalAction::Close,
                                    format!("{} couldn't be opened.", pending.file_name),
                                );
                            }
                        }
                    }
                }
                entry::LocateTarget::Tab(id) => {
                    if let Some(index) = self.tab_index(id)
                        && let Some(tab) = self.state.projects.get_mut(index)
                    {
                        if let GuiProject::Opened(project) = &mut tab.project {
                            project.relocate_sources(scan.folder);
                        }
                        tab.meta.extend(scan.meta);
                        tab.excluded = vec![false; paths.len()];
                        tab.frames = paths;
                        tab.kept_frames = None;
                        tab.selected = images::first_included(&tab.excluded);
                        tab.failure = None;
                        let listed: HashSet<PathBuf> = tab.frames.iter().cloned().collect();
                        if matches!(&self.state.sources_notice, Some(n) if n.tab_id == id) {
                            self.state.sources_notice = None;
                        }
                        self.frames_changed(|request| {
                            request.tab_id == id
                                && matches!(&request.source, PreviewSource::Frame(path) if !listed.contains(path))
                        });
                        self.emit(ShellEvent::OverlayChanged);
                    }
                    if matches!(&self.state.export_dialog, Some(d) if d.tab_id == id && matches!(d.stage, ExportStage::Refused { .. }))
                    {
                        self.retry_export(id);
                    }
                }
            },
            Err(refused) => {
                self.refuse_message(
                    "These are not the project's frames",
                    RefusalAction::Close,
                    refused.message(),
                );
            }
        }
    }

    pub fn scroll_gallery(&mut self, delta_px: f32) {
        self.set_gallery_scroll(self.state.gallery_scroll_y + delta_px);
    }

    fn gallery_content_height(&self) -> f32 {
        let columns = overlay::columns(self.state.gallery_width);
        overlay::content_height(
            self.state.projects.len() + self.state.failures.len(),
            columns,
        )
    }

    fn set_gallery_scroll(&mut self, offset_px: f32) {
        let content_height = self.gallery_content_height();
        let viewport_height = self.state.gallery_viewport_height;
        let offset = settings_panel::clamp_panel_scroll(offset_px, content_height, viewport_height);
        if offset != self.state.gallery_scroll_y {
            self.state.gallery_scroll_y = offset;
            self.emit(ShellEvent::GalleryScrolled);
        }
    }

    /// The gallery scrollbar thumb's current `(top, height)` in
    /// track-pixel space -- [`Self::images_scrollbar_thumb`]'s twin.
    fn gallery_scrollbar_thumb(&self) -> (f32, f32) {
        let content_height = self.gallery_content_height();
        let viewport_height = self.state.gallery_viewport_height;
        if content_height <= 0.0 {
            return (0.0, viewport_height);
        }
        let height = (viewport_height * viewport_height / content_height).max(16.0);
        let top = self.state.gallery_scroll_y * viewport_height / content_height;
        (top, height)
    }

    /// A press on the gallery scrollbar -- [`Self::images_scrollbar_pointer`]'s
    /// twin.
    pub fn gallery_scrollbar_pointer(&mut self, kind: PointerKind, mouse_y: f32) {
        match kind {
            PointerKind::Down => {
                let (thumb_top, thumb_height) = self.gallery_scrollbar_thumb();
                if mouse_y >= thumb_top && mouse_y < thumb_top + thumb_height {
                    self.state.gallery_scrollbar_drag = Some(mouse_y - thumb_top);
                } else {
                    let viewport_height = self.state.gallery_viewport_height.max(1.0);
                    let content_height = self.gallery_content_height();
                    let target_top = mouse_y - thumb_height / 2.0;
                    self.set_gallery_scroll(target_top * content_height / viewport_height);
                    self.state.gallery_scrollbar_drag = Some(thumb_height / 2.0);
                }
            }
            PointerKind::Up => self.state.gallery_scrollbar_drag = None,
            PointerKind::Move => {}
        }
    }

    /// The live gallery scrollbar drag, if any -- [`Self::images_scrollbar_dragged`]'s
    /// twin.
    pub fn gallery_scrollbar_dragged(&mut self, mouse_y: f32) {
        let Some(grab_offset) = self.state.gallery_scrollbar_drag else {
            return;
        };
        let viewport_height = self.state.gallery_viewport_height.max(1.0);
        let content_height = self.gallery_content_height();
        let target_top = mouse_y - grab_offset;
        self.set_gallery_scroll(target_top * content_height / viewport_height);
    }

    /// The gallery viewport's measured height -- pushed on install and on
    /// every resize; re-clamps the scroll offset.
    pub fn set_gallery_viewport_height(&mut self, height: f32) {
        self.state.gallery_viewport_height = height.max(0.0);
        let content_height = self.gallery_content_height();
        self.state.gallery_scroll_y = settings_panel::clamp_panel_scroll(
            self.state.gallery_scroll_y,
            content_height,
            self.state.gallery_viewport_height,
        );
        self.emit(ShellEvent::GalleryScrolled);
    }

    pub fn gallery_scroll_y(&self) -> f32 {
        self.state.gallery_scroll_y
    }

    /// The gallery's own scrollable content height, in pixels -- what
    /// `FFScrollbar`'s `content-height` is pushed from.
    pub fn gallery_content_height_px(&self) -> f32 {
        self.gallery_content_height()
    }

    /// The gallery's measured content width -- pushed on install and on
    /// every resize; re-clamps the scroll offset since a width change moves
    /// the column count.
    pub fn set_gallery_width(&mut self, width: f32) {
        let width = width.max(0.0);
        if width == self.state.gallery_width {
            return;
        }
        self.state.gallery_width = width;
        let content_height = self.gallery_content_height();
        self.state.gallery_scroll_y = settings_panel::clamp_panel_scroll(
            self.state.gallery_scroll_y,
            content_height,
            self.state.gallery_viewport_height,
        );
        self.emit(ShellEvent::OverlayChanged);
    }

    // -- The settings panel. The model is rebuilt from scratch on every
    // call -- the schema is small, and rebuilding is what keeps "one
    // section per family, one field per `ParamDesc`" true by construction
    // rather than by an incremental patch that could drift from it. --

    /// Builds the whole panel: Prepare, Align, Fuse, Finish, in that order, each
    /// section's rows flattened from `AlgorithmRef::params()`'s own
    /// declaration order. With no tab active ("+" selected) the panel still
    /// renders -- the default algorithm of each family, with no explicit
    /// values and no `StackContext`, so an `auto` parameter reads as
    /// `pending` rather than as a user's choice.
    pub fn settings_panel(&self) -> PanelModel {
        self.forget_settings_rows();
        self.scrolled_settings_panel()
    }

    fn forget_settings_rows(&self) {
        *self
            .settings_rows
            .lock()
            .expect("no thread panicked while holding the settings rows") = None;
    }

    /// [`Self::settings_panel`] at the current scroll offset over the rows it
    /// last built: a scroll moves no row, so only the offset and the sticky
    /// heading are computed.
    pub fn scrolled_settings_panel(&self) -> PanelModel {
        let built = self.settings_rows();
        let (rows, content_height) = (built.0.clone(), built.1);
        let viewport_height = self.state.settings_viewport_height;
        let scroll_y = settings_panel::clamp_panel_scroll(
            self.state.settings_scroll_y,
            content_height,
            viewport_height,
        );
        let sticky = settings_panel::sticky_heading(&rows, scroll_y);
        let sticky_push = settings_panel::sticky_push(&rows, sticky, scroll_y);
        PanelModel {
            rows,
            sticky,
            sticky_push,
            content_height,
            scroll_y,
            viewport_height,
        }
    }

    /// The placed settings rows and their content height, built once per
    /// change of what they show.
    fn settings_rows(&self) -> SettingsRows {
        let mut cached = self
            .settings_rows
            .lock()
            .expect("no thread panicked while holding the settings rows");
        let built = cached.get_or_insert_with(|| {
            let _scope = measurement_scope("gui_settings_panel");
            let active = self
                .state
                .active()
                .map(|tab| settings_panel::ActiveTabParams {
                    ctx: tab.ctx.as_ref(),
                    errors: &tab.errors,
                    menu_open: tab.menu_open.as_deref(),
                    expanded: &tab.expanded,
                    fuse_id: &tab.fuse_id,
                    fuse_values: &tab.fuse_values,
                    align_id: &tab.align_id,
                    align_values: &tab.align_values,
                    project_values: &tab.project_values,
                    remembered: &tab.remembered,
                });
            let mut rows = settings_panel::build_rows(active);
            settings_panel::assign_tops(&mut rows);
            let content_height = settings_panel::content_height(&rows);
            Arc::new((rows, content_height))
        });
        Arc::clone(built)
    }

    /// Sets one parameter's value directly -- a slider or a toggle, whose
    /// control already guarantees a value inside the schema's own bounds.
    /// One `ShellEvent::SettingsChanged` per call.
    pub fn set_param_value(&mut self, section: &str, id: &str, value: ParamValue) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let Some(values) = tab_values_mut(tab, section) else {
            return;
        };
        values.insert(id.to_string(), value);
        tab.errors.remove(&settings_panel::menu_key(section, id));
        self.emit(ShellEvent::SettingsChanged);
    }

    /// Parses typed text against the field's own descriptor
    /// (`ParamValue::parse`): on `Ok` inserts the value and clears that
    /// field's error; on `Err` stores its one violation under this field's
    /// key, leaving any other field's own error untouched -- what lets two
    /// fields carry a message at the same time.
    pub fn set_param_text(&mut self, section: &str, id: &str, text: &str) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let Some(desc) = settings_panel::find_desc(section, &tab.fuse_id, &tab.align_id, id) else {
            return;
        };
        let key = settings_panel::menu_key(section, id);
        if tab.menu_open.as_deref() == Some(&key) {
            tab.menu_open = None;
        }
        match ParamValue::parse(desc, text) {
            Ok(value) => {
                let Some(values) = tab_values_mut(tab, section) else {
                    return;
                };
                values.insert(id.to_string(), value);
                tab.errors.remove(&key);
            }
            Err(err) => {
                let violation = err
                    .into_violations()
                    .into_iter()
                    .next()
                    .expect("ParamValue::parse returns exactly one violation");
                tab.errors.insert(key, violation);
            }
        }
        self.emit(ShellEvent::SettingsChanged);
    }

    /// Selects a Fuse or Align algorithm. The section's explicit values stay
    /// with the algorithm they were set on: switching away stashes them and
    /// switching back restores them, while an algorithm never selected
    /// before resolves its own schema from scratch. The section's errors do
    /// not follow the switch. Selecting the current algorithm changes no
    /// value. Either way the open choice list closes.
    pub fn set_fuse_algorithm(&mut self, id: &str) {
        self.set_algorithm("fuse", id);
    }

    pub fn set_align_algorithm(&mut self, id: &str) {
        self.set_algorithm("align", id);
    }

    fn set_algorithm(&mut self, section: &str, id: &str) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let current = match section {
            "fuse" => &mut tab.fuse_id,
            "align" => &mut tab.align_id,
            _ => return,
        };
        tab.menu_open = None;
        if current == id {
            self.emit(ShellEvent::SettingsChanged);
            return;
        }
        let previous = std::mem::replace(current, id.to_string());
        let values = tab_values_mut(tab, section).expect("the section matched above has a map");
        let stashed = std::mem::take(values);
        let restored = tab
            .remembered
            .remove(&settings_panel::menu_key(section, id))
            .unwrap_or_default();
        *tab_values_mut(tab, section).expect("the section matched above has a map") = restored;
        if !stashed.is_empty() {
            tab.remembered
                .insert(settings_panel::menu_key(section, &previous), stashed);
        }
        let prefix = format!("{section}:");
        tab.errors.retain(|k, _| !k.starts_with(&prefix));
        self.emit(ShellEvent::SettingsChanged);
    }

    /// Removes every explicit key of every section's `ParamValues` and
    /// drops every error at once -- the mechanically exact "back to
    /// default": no stored `Provenance`, no schema change, just re-resolving
    /// with nothing explicit any more. The panel's own bottom-of-list
    /// control, one emit for all three sections.
    pub fn reset_all_sections(&mut self) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        tab.fuse_values.clear();
        tab.align_values.clear();
        tab.project_values.clear();
        tab.remembered.clear();
        tab.errors.clear();
        self.emit(ShellEvent::SettingsChanged);
    }

    /// Opens or closes one picker/enum menu, `key` being the row's own
    /// `"<section>:<id>"` -- only one menu is ever open at a time.
    fn toggle_param_menu(&mut self, key: &str) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        tab.menu_open = if tab.menu_open.as_deref() == Some(key) {
            None
        } else {
            Some(key.to_string())
        };
        self.emit(ShellEvent::SettingsChanged);
    }

    /// `toggle_param_menu`, composing the row key from its own
    /// section and id -- what a picker/enum row's own callback reaches
    /// through, so the `"<section>:<id>"` format stays this module's alone.
    pub fn toggle_param_menu_for(&mut self, section: &str, id: &str) {
        self.toggle_param_menu(&settings_panel::menu_key(section, id));
    }

    /// Opens or closes `section`'s `More` fold-out on the active tab, in
    /// memory only: it is neither saved with the project nor copied to a
    /// duplicated tab.
    pub fn toggle_section_more(&mut self, section: &str) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        if !tab.expanded.remove(section) {
            tab.expanded.insert(section.to_string());
        }
        self.emit(ShellEvent::SettingsChanged);
    }

    /// Converts a slider's thumb position back into this field's own value
    /// ([`settings_panel::slider_value`]) against its declared bounds, then
    /// stores it -- the one entry point a drag gesture reaches through.
    /// A no-op when no tab is active or the field's descriptor cannot be
    /// found (an algorithm switch mid-drag).
    pub fn set_param_fraction(&mut self, section: &str, id: &str, fraction: f32) {
        let Some(tab) = self.state.active() else {
            return;
        };
        let Some(desc) = settings_panel::find_desc(section, &tab.fuse_id, &tab.align_id, id) else {
            return;
        };
        let value = settings_panel::slider_value(fraction, &desc.kind_for(tab.ctx.as_ref()));
        self.set_param_value(section, id, value);
    }

    /// One Left (`direction < 0`) or Right (`> 0`) key press on a slider:
    /// stores the value one step on, clamped. A no-op when no tab is
    /// active, the descriptor cannot be found or its slider ignores keys.
    pub fn step_param(&mut self, section: &str, id: &str, direction: i32) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let Some(desc) = settings_panel::find_desc(section, &tab.fuse_id, &tab.align_id, id) else {
            return;
        };
        let current = tab_values_mut(tab, section)
            .and_then(|values| values.get(id))
            .unwrap_or(&desc.default)
            .as_f64()
            .unwrap_or_default();
        let kind = desc.kind_for(tab.ctx.as_ref());
        if let Some(value) = settings_panel::stepped_value(current, direction, &kind) {
            self.set_param_value(section, id, value);
        }
    }

    /// Scrolls the settings panel by `delta_px`, clamped to its current
    /// content/viewport. Pushes only when it moved.
    pub fn scroll_settings_panel(&mut self, delta_px: f32) {
        self.set_settings_scroll(self.state.settings_scroll_y + delta_px);
    }

    /// Sets the settings panel's scroll offset to an absolute pixel
    /// position, clamped to its current content/viewport. Pushes only
    /// when it moved.
    fn set_settings_scroll(&mut self, offset_px: f32) {
        let content_height = self.settings_rows().1;
        let viewport_height = self.state.settings_viewport_height;
        let offset = settings_panel::clamp_panel_scroll(offset_px, content_height, viewport_height);
        if offset != self.state.settings_scroll_y {
            self.state.settings_scroll_y = offset;
            self.emit(ShellEvent::SettingsScrolled);
        }
    }

    /// The settings scrollbar thumb's current `(top, height)` in
    /// track-pixel space -- the same two formulas `ff_scrollbar.slint`
    /// draws it with, so a press can tell the thumb from the bare track.
    fn settings_scrollbar_thumb(&self) -> (f32, f32) {
        let content_height = self.settings_rows().1;
        let viewport_height = self.state.settings_viewport_height;
        if content_height <= 0.0 {
            return (0.0, viewport_height);
        }
        let height = (viewport_height * viewport_height / content_height).max(16.0);
        let top = self.state.settings_scroll_y * viewport_height / content_height;
        (top, height)
    }

    /// A press on the settings scrollbar: on the thumb itself, grabs it
    /// at that point so `scrollbar_dragged` below can track the pointer
    /// with no jump; on the bare track, jumps there, centring the thumb
    /// on the press and grabbing its centre for the drag that follows.
    /// `PointerKind::Move` is ignored, the same reason as
    /// [`AppController::pointer`]'s own -- it carries no motion, and
    /// ending the drag here would end it on its own first movement.
    pub fn scrollbar_pointer(&mut self, kind: PointerKind, mouse_y: f32) {
        match kind {
            PointerKind::Down => {
                let (thumb_top, thumb_height) = self.settings_scrollbar_thumb();
                if mouse_y >= thumb_top && mouse_y < thumb_top + thumb_height {
                    self.state.scrollbar_drag = Some(mouse_y - thumb_top);
                } else {
                    let viewport_height = self.state.settings_viewport_height.max(1.0);
                    let content_height = self.settings_rows().1;
                    let target_top = mouse_y - thumb_height / 2.0;
                    self.set_settings_scroll(target_top * content_height / viewport_height);
                    self.state.scrollbar_drag = Some(thumb_height / 2.0);
                }
            }
            PointerKind::Up => self.state.scrollbar_drag = None,
            PointerKind::Move => {}
        }
    }

    /// The live settings-scrollbar drag, if any: `mouse_y` minus the grab
    /// offset is the thumb's new top edge, converted back to a
    /// content-space offset the same way `settings_scrollbar_thumb`
    /// converts the other way.
    pub fn scrollbar_dragged(&mut self, mouse_y: f32) {
        let Some(grab_offset) = self.state.scrollbar_drag else {
            return;
        };
        let viewport_height = self.state.settings_viewport_height.max(1.0);
        let content_height = self.settings_rows().1;
        let target_top = mouse_y - grab_offset;
        self.set_settings_scroll(target_top * content_height / viewport_height);
    }

    /// The settings panel viewport's measured height -- pushed on install
    /// and on every resize; re-clamps the scroll offset.
    pub fn set_settings_viewport_height(&mut self, height: f32) {
        self.state.settings_viewport_height = height.max(0.0);
        let content_height = self.settings_rows().1;
        self.state.settings_scroll_y = settings_panel::clamp_panel_scroll(
            self.state.settings_scroll_y,
            content_height,
            self.state.settings_viewport_height,
        );
        self.emit(ShellEvent::SettingsScrolled);
    }

    pub fn settings_scroll_y(&self) -> f32 {
        self.state.settings_scroll_y
    }

    // -- The `Images` panel. `frames`/`excluded` live on the active
    // `ProjectTab`; every mutation below is a no-op outside stacking mode,
    // and every frame-set-changing one -- everything but the reversible
    // exclude -- is gated behind the active tab's own checkpoint count. --

    /// Builds the whole `Images` panel for the active tab -- empty with no
    /// tab active ("+" selected).
    pub fn images_panel(&self) -> images::ImagesModel {
        let legend = self.mode() == ShellMode::Editor;
        let row_height = self.image_row_height();
        let Some(tab) = self.state.active() else {
            return images::build_model(&[], &[], None, legend, &HashMap::new(), row_height, None);
        };
        // Stacking lists the Results group once the tab holds a checkpoint
        // (the current row is always listed).
        let groups = tab.image_groups();
        let groups = (legend || !groups.rows.is_empty()).then_some(groups);
        let source_is_checkpoint = groups.as_ref().is_some_and(|g| g.selected.is_some());
        images::build_model(
            &tab.frames,
            &tab.excluded,
            (!source_is_checkpoint).then_some(tab.selected),
            legend,
            &tab.meta,
            row_height,
            groups.as_ref(),
        )
    }

    /// The frame shown on row `row` of [`Self::images_panel`]; `None` for a
    /// group heading, a checkpoint row, the hidden line or past the end.
    pub fn image_row_frame(&self, row: usize) -> Option<usize> {
        self.images_panel().rows.get(row)?.frame
    }

    /// The checkpoint chosen as the brush source, `None` while a frame is.
    pub fn source_checkpoint(&self) -> Option<String> {
        if self.mode() != ShellMode::Editor {
            return None;
        }
        self.state.active()?.listed_source()
    }

    /// Acts on a click on row `index` of [`Self::images_panel`]: a frame row
    /// selects that frame, a checkpoint row shows it in the left pane (the
    /// edited checkpoint stays), a group heading folds its group.
    pub fn select_image_row(&mut self, index: usize) {
        if let Some(row) = self.images_panel().rows.into_iter().nth(index) {
            self.select_row(row);
        }
    }

    /// Acts on `row` as a click does. Choosing a checkpoint row opens one
    /// `gui_action_result_choice` span: `first` the row's 0-based place among
    /// the listed checkpoint rows, `last` the pane showing it (0, the left),
    /// `count` the checkpoint rows listed, `coalesced` the mode
    /// (0 stacking, 1 editor).
    fn select_row(&mut self, row: images::ImageRow) {
        match row.kind {
            images::RowKind::Frame => {
                if let Some(frame) = row.frame {
                    self.select_frame(frame);
                }
            }
            images::RowKind::Checkpoint => {
                if let Some(key) = row.key {
                    let editing = self.mode() == ShellMode::Editor;
                    let (place, listed) = if timing_enabled() {
                        let panel = self.images_panel();
                        let results = panel
                            .rows
                            .iter()
                            .filter(|listed| listed.kind == images::RowKind::Checkpoint);
                        (
                            results
                                .clone()
                                .position(|listed| listed.key.as_ref() == Some(&key)),
                            results.count(),
                        )
                    } else {
                        (None, 0)
                    };
                    let _scope = measurement_scope_with_fields(
                        "gui_action_result_choice",
                        place.unwrap_or(0) as u64,
                        0,
                        listed as u64,
                        u64::from(editing),
                        false,
                        0,
                    );
                    self.choose_checkpoint_source(key);
                }
            }
            images::RowKind::ResultsHeading => self.toggle_image_group(true),
            images::RowKind::FramesHeading => self.toggle_image_group(false),
            images::RowKind::Hidden => {}
        }
    }

    /// Chooses listed checkpoint `key` for the left pane and, in the editor,
    /// as the brush source (the edited checkpoint stays).
    fn choose_checkpoint_source(&mut self, key: String) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        tab.source_checkpoint = Some(key.clone());
        let tab_id = tab.id;
        self.state
            .sources
            .failed
            .retain(|(tab, _, failed)| (*tab, failed) != (tab_id, &key));
        if let Some(index) = self.state.active {
            self.ensure_checkpoint_sources(index);
        }
        self.refresh_result_previews();
        self.emit(ShellEvent::ImagesChanged);
    }

    /// Folds or unfolds the Results (`results`) or Frames group of the
    /// editor list; the brush source is untouched.
    fn toggle_image_group(&mut self, results: bool) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let flag = if results {
            &mut tab.results_collapsed
        } else {
            &mut tab.frames_collapsed
        };
        *flag = !*flag;
        self.set_images_scroll(self.state.images_scroll_y, None);
        self.refresh_source_previews();
        self.emit(ShellEvent::ImagesChanged);
    }

    /// Queues only the active virtual window. The worker owns all source I/O
    /// and admission; this controller path only replaces immutable identities.
    pub fn refresh_source_previews(&mut self) {
        self.refresh_source_previews_in(None);
    }

    /// [`Self::refresh_source_previews`] over `panel`, the model the caller
    /// already built; `None` builds it when the window needs it.
    fn refresh_source_previews_in(&mut self, panel: Option<&images::ImagesModel>) {
        self.refresh_result_previews();
        if self.any_job_running() {
            self.preview_requests.clear();
            self.preview_budget_bytes = 0;
            if let Some(worker) = &self.previews {
                worker.set_visible(Vec::new(), job::HostBudget::explicit(0));
            }
            return;
        }
        let (requests, visible) = if self.source_presentation() == SourcePresentation::List {
            (Vec::new(), 0)
        } else if let Some(tab) = self.state.active() {
            if self.state.images_viewport_height <= 0.0 {
                (Vec::new(), 0)
            } else {
                let built;
                let panel = match panel {
                    Some(panel) => panel,
                    None => {
                        built = self.images_panel();
                        &built
                    }
                };
                let visible = self.visible_image_rows(panel);
                let (first, visible_end) = (visible.start, visible.end);
                let count = panel.rows.len();
                let start = first.saturating_sub(PREFETCH_ROWS);
                let end = visible_end.saturating_add(PREFETCH_ROWS).min(count);
                // Visible rows render first, top to bottom, then the prefetch
                // rows above and below.
                let order = [first..visible_end, start..first, visible_end..end];
                let mut held = None;
                let scratch_root = self.scratch_root();
                let tagged: Vec<_> = order
                    .into_iter()
                    .enumerate()
                    .flat_map(|(i, range)| panel.rows[range].iter().map(move |row| (i == 0, row)))
                    .filter_map(|(visible, row)| {
                        tab.preview_source(row, &scratch_root, || {
                            held.get_or_insert_with(|| HeldSnapshot(tab.held.clone().into()))
                                .clone()
                        })
                        .map(|source| (visible, source))
                    })
                    .collect();
                let visible = tagged.iter().take_while(|(visible, _)| *visible).count();
                let requests = tagged
                    .into_iter()
                    .map(|(_, source)| PreviewRequest {
                        tab_id: tab.id,
                        source,
                    })
                    .collect();
                (requests, visible)
            }
        } else {
            (Vec::new(), 0)
        };
        let open: HashSet<u64> = self.state.projects.iter().map(|tab| tab.id).collect();
        self.preview_cache
            .retain(|request, _| open.contains(&request.tab_id));
        self.preview_failures
            .retain(|request, _| requests.contains(request));
        self.preview_refreshes += 1;
        for request in &requests {
            self.preview_shown
                .insert(request.clone(), self.preview_refreshes);
        }
        self.preview_shown.retain(|request, _| {
            self.preview_cache.contains_key(request) || requests.contains(request)
        });
        self.preview_cache_bytes = self
            .preview_cache
            .values()
            .map(|pixels| pixels.rgba.len() as u64 * 2)
            .sum();
        let pending: Vec<_> = requests
            .iter()
            .filter(|request| {
                !self.preview_cache.contains_key(*request)
                    && !self.preview_failures.contains_key(*request)
            })
            .cloned()
            .collect();
        self.preview_window = requests;
        self.preview_visible = visible;
        let admission_budget = |controller: &Self| {
            controller
                .frame_set_budget()
                .reduced_by(controller.preview_cache_bytes)
                .reduced_by(controller.result_preview_bytes())
                .reduced_by(controller.published_preview_bytes.load(Ordering::Acquire))
        };
        let mut budget = admission_budget(self);
        if budget.bytes() == 0 && !pending.is_empty() && self.release_off_window_thumbnails() {
            budget = admission_budget(self);
        }
        let remaining = budget.bytes();
        self.preview_requests = if remaining == 0 { Vec::new() } else { pending };
        self.preview_budget_bytes = remaining;
        if let Some(worker) = &self.previews {
            worker.set_visible(self.preview_requests.clone(), budget);
        }
        self.end_settled_opening();
    }

    /// Publishes settled worker outcomes only when their immutable identity
    /// still belongs to the active virtual window.
    pub fn poll_source_previews(&mut self) -> bool {
        let outcomes = self
            .previews
            .as_ref()
            .map(PreviewWorker::drain)
            .unwrap_or_default();
        let mut changed = false;
        for outcome in outcomes {
            if !self.preview_requests.contains(&outcome.request) {
                continue;
            }
            match outcome.result {
                Ok(pixels) => {
                    let bytes = pixels.rgba.len() as u64 * 2;
                    if bytes > MAX_CACHE_BYTES {
                        self.preview_failures
                            .insert(outcome.request, "preview exceeds cache limit".to_string());
                    } else {
                        let native = self.published_preview_bytes.load(Ordering::Acquire);
                        while self
                            .preview_cache_bytes
                            .saturating_add(native)
                            .saturating_add(bytes)
                            > MAX_CACHE_BYTES
                            && self.evict_least_recently_shown()
                        {}
                        if self
                            .preview_cache_bytes
                            .saturating_add(native)
                            .saturating_add(bytes)
                            > MAX_CACHE_BYTES
                        {
                            self.preview_failures
                                .insert(outcome.request, "preview exceeds cache limit".to_string());
                        } else {
                            self.preview_cache_bytes =
                                self.preview_cache_bytes.saturating_add(bytes);
                            self.preview_cache.insert(outcome.request, pixels);
                        }
                    }
                    changed = true;
                }
                Err(PreviewError::Cancelled) => {}
                // The off-screen thumbnails make room and the refresh asks
                // again with the budget a window-only cache leaves.
                Err(PreviewError::OverBudget) if self.release_off_window_thumbnails() => {
                    changed = true;
                }
                Err(error) => {
                    self.preview_failures
                        .insert(outcome.request, error.to_string());
                    changed = true;
                }
            }
        }
        changed |= self.settle_result_previews();
        if changed {
            self.refresh_source_previews();
        }
        changed
    }

    /// The source `row`'s thumbnail shows, for [`Self::source_preview`] and
    /// [`Self::source_preview_state`]; `None` for rows without a thumbnail.
    pub fn row_preview_source(&self, row: &images::ImageRow) -> Option<PreviewSource> {
        self.state
            .active()?
            .preview_source(row, &self.scratch_root(), HeldSnapshot::default)
    }

    pub fn source_preview(&self, source: &PreviewSource) -> Option<&Arc<PreviewPixels>> {
        let tab_id = self.state.active()?.id;
        self.preview_cache.get(&PreviewRequest {
            tab_id,
            source: source.clone(),
        })
    }

    /// The rows of `panel` meeting the list viewport: the clamped scroll
    /// offset to that offset plus the measured viewport height. Requests and
    /// published pixels both follow it; prefetched pixels stay Rust-side
    /// until their row is in it.
    pub fn visible_image_rows(&self, panel: &images::ImagesModel) -> std::ops::Range<usize> {
        if self.state.images_viewport_height <= 0.0 {
            return 0..0;
        }
        let scroll_y = self.images_scroll_y_in(panel.content_height());
        let viewport_end = scroll_y + self.state.images_viewport_height;
        let count = panel.rows.len();
        let first = panel
            .rows
            .iter()
            .position(|row| row.top + row.height > scroll_y)
            .unwrap_or(count);
        let end = panel
            .rows
            .iter()
            .position(|row| row.top >= viewport_end)
            .unwrap_or(count)
            .max(first);
        first..end
    }

    /// The indices of the rows the list instantiates, in order: the visible
    /// rows, one row of margin on each side, and the row being dragged, so
    /// the list's element count stays bounded by its viewport.
    pub fn published_image_rows(&self, panel: &images::ImagesModel) -> Vec<usize> {
        let visible = self.visible_image_rows(panel);
        let count = panel.rows.len();
        let window = visible.start.saturating_sub(LIST_ROW_MARGIN)
            ..visible.end.saturating_add(LIST_ROW_MARGIN).min(count);
        let mut rows: Vec<usize> = window.clone().collect();
        if let Some(dragged) = self
            .state
            .drag_row
            .and_then(|drag| panel.row_of_frame(drag.from))
            && dragged < count
            && !window.contains(&dragged)
        {
            rows.push(dragged);
            rows.sort_unstable();
        }
        rows
    }

    pub fn source_preview_state(&self, source: &PreviewSource, unresolved: bool) -> &'static str {
        if unresolved {
            return "missing";
        }
        if self.source_preview(source).is_some() {
            return "ready";
        }
        let active = self.state.active().map(|tab| tab.id);
        if self
            .preview_failures
            .keys()
            .any(|request| Some(request.tab_id) == active && request.source == *source)
        {
            return "unavailable";
        }
        "loading"
    }

    pub fn source_preview_snapshot(&self) -> SourcePreviewSnapshot {
        let host_budget = job::host_budget().capped_to(self.performance.max_host_memory_bytes());
        let metrics = self
            .previews
            .as_ref()
            .map(PreviewWorker::metrics)
            .unwrap_or_default();
        let snapshot = SourcePreviewSnapshot {
            configured_cap: host_budget.bytes(),
            admission_bytes: self.preview_budget_bytes,
            scheduled: self.preview_requests.len(),
            active_workers: metrics.active_workers,
            peak_workers: metrics.peak_workers,
            cache_entries: self.preview_cache.len(),
            cache_bytes: self.preview_cache_bytes,
            resident_bytes: self.preview_cache_bytes / 2,
            conversion_bytes: self.preview_cache_bytes / 2,
            native_bytes: self.published_preview_bytes.load(Ordering::Acquire),
            peak_native_bytes: self.peak_published_preview_bytes.load(Ordering::Acquire),
            host_remaining: host_budget
                .bytes()
                .saturating_sub(self.preview_cache_bytes)
                .saturating_sub(self.published_preview_bytes.load(Ordering::Acquire)),
            outcome_bytes: metrics.outcome_bytes,
            peak_outcome_bytes: metrics.peak_outcome_bytes,
            owned_bytes: self
                .preview_cache_bytes
                .saturating_add(self.published_preview_bytes.load(Ordering::Acquire))
                .saturating_add(metrics.outcome_bytes),
            renders_started: metrics.renders_started,
            renders_finished: metrics.renders_finished,
            outcomes_dropped: metrics.outcomes_dropped,
        };
        tracing::debug!(
            configured_cap = snapshot.configured_cap,
            admission_bytes = snapshot.admission_bytes,
            scheduled = snapshot.scheduled,
            active_workers = snapshot.active_workers,
            peak_workers = snapshot.peak_workers,
            cache_entries = snapshot.cache_entries,
            cache_bytes = snapshot.cache_bytes,
            resident_bytes = snapshot.resident_bytes,
            conversion_bytes = snapshot.conversion_bytes,
            native_bytes = snapshot.native_bytes,
            peak_native_bytes = snapshot.peak_native_bytes,
            host_remaining = snapshot.host_remaining,
            outcome_bytes = snapshot.outcome_bytes,
            peak_outcome_bytes = snapshot.peak_outcome_bytes,
            owned_bytes = snapshot.owned_bytes,
            renders_started = snapshot.renders_started,
            renders_finished = snapshot.renders_finished,
            outcomes_dropped = snapshot.outcomes_dropped,
            "source preview resources"
        );
        snapshot
    }

    /// Replaces the Slint-owned preview allocation after a whole model push.
    /// The value stays charged until the next model replacement or retirement.
    pub fn set_published_preview_bytes(&self, bytes: u64) {
        self.published_preview_bytes.store(bytes, Ordering::Release);
        self.peak_published_preview_bytes
            .fetch_max(bytes, Ordering::AcqRel);
    }

    /// Drops the cached thumbnail outside the request window that was least
    /// recently in it; `false` when every cached thumbnail is in the window.
    fn evict_least_recently_shown(&mut self) -> bool {
        let Some(oldest) = self
            .preview_cache
            .keys()
            .filter(|request| !self.preview_window.contains(request))
            .min_by_key(|request| self.preview_shown.get(*request).copied().unwrap_or(0))
            .cloned()
        else {
            return false;
        };
        if let Some(removed) = self.preview_cache.remove(&oldest) {
            self.preview_cache_bytes = self
                .preview_cache_bytes
                .saturating_sub(removed.rgba.len() as u64 * 2);
        }
        self.preview_shown.remove(&oldest);
        true
    }

    /// Drops every cached thumbnail outside the request window, so the
    /// retained bytes are what a window-only cache would hold; `false` when
    /// there was none.
    fn release_off_window_thumbnails(&mut self) -> bool {
        let mut released = false;
        while self.evict_least_recently_shown() {
            released = true;
        }
        released
    }

    /// Settles the list after a tab's frame list was set or edited, or the
    /// active tab changed: drops the cached thumbnails `stale` names, keeps
    /// every other one, and asks again for those that failed.
    fn frames_changed(&mut self, stale: impl Fn(&PreviewRequest) -> bool) {
        self.cancel_frame_drag();
        self.preview_cache.retain(|request, _| !stale(request));
        self.preview_failures.clear();
        self.keep_selected_image_visible();
        self.refresh_source_previews();
        self.sync_analytics_to_active_tab();
    }

    fn images_content_height(&self) -> f32 {
        self.images_panel().content_height()
    }

    fn keep_selected_image_visible(&mut self) {
        let Some(selected) = self.state.active().map(|tab| tab.selected) else {
            return;
        };
        self.keep_image_visible(selected);
    }

    /// Scrolls the row of frame `index` into the source-list viewport
    /// without changing which source is selected; a frame hidden by a
    /// collapsed group or past the list is left alone.
    fn keep_image_visible(&mut self, index: usize) {
        let viewport = self.state.images_viewport_height;
        if viewport <= 0.0 {
            return;
        }
        let panel = self.images_panel();
        let Some(row) = panel.row_of_frame(index).map(|row| &panel.rows[row]) else {
            return;
        };
        self.scroll_rows_into_view(&panel, row.top, row.height);
    }

    /// Scrolls the source-list viewport the least that shows the span
    /// `top .. top + height` of `panel`, the current list.
    fn scroll_rows_into_view(&mut self, panel: &images::ImagesModel, top: f32, height: f32) {
        let viewport = self.state.images_viewport_height;
        if viewport <= 0.0 {
            return;
        }
        let bottom = top + height;
        let current = self.state.images_scroll_y;
        let target = if top < current {
            top
        } else if bottom > current + viewport {
            bottom - viewport
        } else {
            current
        };
        self.set_images_scroll(target, Some(panel));
    }

    fn image_row_height(&self) -> f32 {
        match self.source_presentation() {
            SourcePresentation::List => images::ROW_HEIGHT,
            SourcePresentation::ImageList => 120.0,
            SourcePresentation::Large => 200.0,
        }
    }

    /// The active tab's checkpoint count, `0` with none active -- what every
    /// frame-set-change gate below reads.
    fn frame_change_checkpoints(&self) -> usize {
        self.checkpoint_count().unwrap_or(0)
    }

    /// Toggles one frame's exclusion -- reversible, changes no other frame's
    /// position, never gated behind a checkpoint (the reversible default).
    /// A no-op outside stacking mode, past the frame list's end, or while
    /// this tab's own job is running.
    pub fn toggle_frame_excluded(&mut self, index: usize) {
        if self.mode() != ShellMode::Stacking || self.job_running() {
            return;
        }
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let Some(excluded) = tab.excluded.get_mut(index) else {
            return;
        };
        *excluded = !*excluded;
        self.emit(ShellEvent::ImagesChanged);
    }

    /// Selects the frame at `index` for the left pane. No gate: which frame
    /// is on the canvas changes no frame set, so this works even mid-run or
    /// past the checkpoint count that gates a set-changing edit. A no-op
    /// past the frame list's end or with no tab active.
    pub fn select_frame(&mut self, index: usize) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        if index >= tab.frames.len() {
            return;
        }
        tab.selected = index;
        tab.source_checkpoint = None;
        if let Some(index) = self.state.active {
            self.ensure_checkpoint_sources(index);
        }
        self.emit(ShellEvent::ImagesChanged);
    }

    /// Selects tab frame `index` from the Analytics overlay the way a click on
    /// its image-list row does, unfolds a folded Frames group that hides it,
    /// and scrolls the list the least that shows its row. A no-op when the
    /// overlay's view belongs to another tab or `index` is past the frame
    /// list's end.
    pub fn select_analytics_frame(&mut self, index: usize) {
        let Some(tab) = self.state.active() else {
            return;
        };
        if self.state.analytics.tab != Some(tab.id) || index >= tab.frames.len() {
            return;
        }
        if tab.frames_collapsed && self.images_panel().row_of_frame(index).is_none() {
            self.toggle_image_group(false);
        }
        self.select_frame(index);
        self.keep_image_visible(index);
    }

    /// Selects the next resolved source in `direction` (negative up) in list
    /// order: in the editor the Results group's checkpoint rows come before
    /// the frames, so stepping up from the first frame lands on the last
    /// checkpoint row. Headings, the hidden line and unresolved frames are
    /// skipped; the source is retained at either end of the list.
    pub fn select_adjacent_image_row(&mut self, direction: i32) {
        if direction == 0 {
            return;
        }
        let panel = self.images_panel();
        if let Some(from) = self.current_image_row(&panel) {
            self.step_image_rows(&panel, from, direction.signum());
        }
    }

    /// The active tab's frame list, in order; `None` with no tab.
    pub fn frame_paths(&self) -> Option<Vec<PathBuf>> {
        Some(self.state.active()?.frames.clone())
    }

    /// The active tab's RAW develop precision; half precision with no tab.
    pub fn raw_precision(&self) -> job::RawPrecision {
        self.state
            .active()
            .map(ProjectTab::raw_precision)
            .unwrap_or_default()
    }

    /// The selected frame's path -- `None` with no tab active or an empty
    /// frame list.
    pub fn selected_frame_path(&self) -> Option<PathBuf> {
        self.state.active()?.selected_frame().cloned()
    }

    /// The selected frame's own view onto the active tab's newest fuse --
    /// `None` before any fuse, when the left pane draws the raw frame. The
    /// transform is looked up by path in the fused sources, identity for a
    /// frame added to the tab after its last fuse.
    pub fn selected_frame_view(&self) -> Option<FrameView> {
        let tab = self.state.active()?;
        let (sources, registration) = tab.fused()?;
        let path = tab.selected_frame()?;
        let position = sources.iter().position(|source| source == path);
        let transform = position
            .map(|i| registration.transform(i))
            .unwrap_or_else(job::Transform::identity);
        let gain = position.map_or(job::UNIT_GAIN, |i| registration.gain(i));
        let extent = display_image(tab)?;
        Some(FrameView {
            transform,
            gain,
            origin: registration.origin(),
            extent: (extent.width, extent.height),
        })
    }

    /// What the left pane shows: the chosen checkpoint's scratch render (or
    /// its pending or refused state) while one is chosen, else the selected
    /// frame. On the Live stack tab, the latest frame of the run. `None` with
    /// no tab active or nothing selected.
    pub fn frame_pane(&self) -> Option<FramePane> {
        if self.state.live_stack_selected {
            return Some(FramePane::Frame(self.live_frame()?.to_path_buf(), None));
        }
        let Some(row) = self.source_row() else {
            let path = self.selected_frame_path()?;
            return Some(FramePane::Frame(path, self.selected_frame_view()));
        };
        let tab = self.state.active()?;
        if let Some(source) = tab
            .checkpoint_sources()
            .get(&row.key)
            .or_else(|| tab.kept(&row.key))
        {
            return Some(FramePane::Checkpoint(source.path().to_path_buf()));
        }
        let failed = self
            .state
            .sources
            .failed
            .iter()
            .any(|(id, generation, key)| {
                (*id, *generation, key.as_str())
                    == (tab.id, tab.session_generation, row.key.as_str())
            });
        if failed {
            return Some(FramePane::Refused(job::checkpoint_refusal_lines(
                &checkpoint_pane_label(&row),
            )));
        }
        Some(match (tab.result_preview(&row.key), display_image(tab)) {
            (Some(pixels), Some(image)) => FramePane::Preview {
                pixels: Arc::clone(pixels),
                extent: (image.width, image.height),
            },
            _ => FramePane::Rendering,
        })
    }

    /// The chosen checkpoint's Results row, while it is listed.
    fn source_row(&self) -> Option<images::ResultRow> {
        let groups = self.state.active()?.image_groups();
        let key = groups.selected?;
        groups.rows.into_iter().find(|row| row.key == key)
    }

    /// The left pane's label: `Checkpoint · [<name> · ]<method> <time>[ · N
    /// strokes]` while a checkpoint is chosen, else the selected
    /// frame's file name; empty with no tab active or nothing selected. On the
    /// Live stack tab, the latest frame's file name, empty before the first.
    pub fn frame_pane_label(&self) -> String {
        if self.state.live_stack_selected {
            return self.live_frame().map(images::file_name).unwrap_or_default();
        }
        if let Some(row) = self.source_row() {
            return checkpoint_pane_label(&row);
        }
        self.selected_frame_path()
            .map(|path| images::file_name(&path))
            .unwrap_or_default()
    }

    /// The mark ahead of the left pane label: the checkpoint icon in the
    /// checkpoint's colour, or for a chosen frame a square in the colour the
    /// overlay and the pipette swatch use for it. `None` with no tab active
    /// or nothing selected.
    pub fn frame_pane_label_mark(&self) -> Option<LabelMark> {
        if let Some(row) = self.source_row() {
            return Some(LabelMark::Icon(row.colour));
        }
        self.selected_frame_path()?;
        let tab = self.state.active()?;
        let source = u16::try_from(tab.selected).unwrap_or(u16::MAX);
        Some(LabelMark::Swatch(job::source_color(
            source,
            tab.frames.len().max(1) as u32,
        )))
    }

    /// Adds `paths` to the active tab: hashes on a worker thread, then
    /// [`Self::settle_import`] applies the scan. An [`ImportRefused`] leaves
    /// the tab untouched.
    pub fn add_frames(
        &mut self,
        paths: &[PathBuf],
    ) -> Result<Option<std::thread::JoinHandle<()>>, ImportRefused> {
        let result = self.try_add_frames(paths);
        if let Err(refused) = &result {
            let message = refused.to_string();
            let mut record =
                Notification::new(Kind::Failure, Source::Import, message.clone(), message);
            self.fill_active_project(&mut record);
            self.publish_notification(record);
        }
        result
    }

    fn try_add_frames(
        &mut self,
        paths: &[PathBuf],
    ) -> Result<Option<std::thread::JoinHandle<()>>, ImportRefused> {
        let Some(tab) = self.state.active() else {
            return Ok(None);
        };
        if paths.is_empty() {
            return Ok(None);
        }
        if self.mode() != ShellMode::Stacking {
            return Err(ImportRefused::NotStacking);
        }
        if self.job_running() {
            return Err(ImportRefused::JobRunning);
        }
        if self.state.import.in_flight {
            return Err(ImportRefused::StillChecking);
        }
        let incoming = entry::expand_import(paths, &tab.frames)?;
        let tab_id = tab.id;
        let frames = tab.frames.clone();

        self.state.import.in_flight = true;
        let sink = self.sink.clone();
        let outcome_slot = Arc::clone(&self.state.import.outcome);
        Ok(Some(std::thread::spawn(move || {
            let (add, replace) = entry::diff_import(&frames, incoming);
            let incoming: Vec<PathBuf> = add
                .iter()
                .chain(replace.iter().map(|(_, path)| path))
                .cloned()
                .collect();
            let meta = images::read_metadata(&incoming);
            *outcome_slot
                .lock()
                .expect("no thread panicked while holding the import outcome") = Some(ImportScan {
                tab_id,
                frames,
                add,
                replace,
                meta,
            });
            if let Some(sink) = &sink {
                sink(ShellEvent::ImportReady);
            }
        })))
    }

    /// Adds a drop to the active tab through [`Self::add_frames`]; with no
    /// active tab, or for a lone saved project, opens it through
    /// [`Self::open_paths`] instead.
    pub fn drop_paths(
        &mut self,
        paths: &[PathBuf],
    ) -> Result<Option<std::thread::JoinHandle<()>>, ImportRefused> {
        if self.state.active().is_some() && !entry::is_lone_project(paths) {
            return self.add_frames(paths);
        }
        Ok(self.open_paths(paths))
    }

    /// Applies the scan [`Self::add_frames`] parked, only to the tab it
    /// scanned and only while that tab is active, idle in Stacking mode and
    /// its frame list unchanged; otherwise discards it.
    pub fn settle_import(&mut self) {
        let Some(scan) = self
            .state
            .import
            .outcome
            .lock()
            .expect("no thread panicked while holding the import outcome")
            .take()
        else {
            return;
        };
        self.state.import.in_flight = false;
        let Some(index) = self.tab_index(scan.tab_id) else {
            return;
        };
        if self.state.active != Some(index)
            || self.mode() != ShellMode::Stacking
            || self.job_running()
            || self.state.projects[index].frames != scan.frames
        {
            return;
        }
        let tab = &mut self.state.projects[index];
        for (path, meta) in scan.meta {
            tab.meta.entry(path).or_insert(meta);
        }
        let plan = ImportPlan {
            add: scan.add,
            replace: scan.replace,
        };
        if plan.replace.is_empty() {
            self.stage_import(plan);
        } else {
            self.state.pending_frame_change = Some(PendingFrameChange::Duplicates(plan));
            self.emit(ShellEvent::ImagesChanged);
        }
    }

    /// Stages a conflict-free import: nothing for an empty plan, the counted
    /// "Add and re-fuse" warning once a checkpoint exists, or applies at
    /// once before the first one. Always emits `ImagesChanged`, so an
    /// answered duplicate question closes even when its plan is empty.
    fn stage_import(&mut self, plan: ImportPlan) {
        if !plan.is_empty() {
            if self.frame_change_checkpoints() > 0 {
                self.state.pending_frame_change = Some(PendingFrameChange::Add(plan));
            } else {
                self.apply_add_frames(&plan);
            }
        }
        self.emit(ShellEvent::ImagesChanged);
    }

    fn apply_add_frames(&mut self, plan: &ImportPlan) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        for (position, path) in &plan.replace {
            if let Some(slot) = tab.frames.get_mut(*position) {
                *slot = path.clone();
            }
        }
        tab.frames.extend_from_slice(&plan.add);
        tab.kept_frames = None;
        tab.excluded
            .extend(std::iter::repeat_n(false, plan.add.len()));
        tab.frame_sort = None;
        tab.read_missing_meta();
        self.frames_changed(|_| false);
    }

    /// Removes the frame at `index` -- immediately, before the first
    /// checkpoint; behind the counted warning once one exists. A no-op
    /// outside stacking mode, past the frame list's end, or while this
    /// tab's own job is running.
    pub fn remove_frame(&mut self, index: usize) {
        if self.mode() != ShellMode::Stacking || self.job_running() {
            return;
        }
        let Some(tab) = self.state.active() else {
            return;
        };
        if index >= tab.frames.len() {
            return;
        }
        if self.frame_change_checkpoints() > 0 {
            self.state.pending_frame_change = Some(PendingFrameChange::Remove(index));
        } else {
            self.apply_remove_frame(index);
        }
        self.emit(ShellEvent::ImagesChanged);
    }

    fn apply_remove_frame(&mut self, index: usize) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        if index >= tab.frames.len() {
            return;
        }
        let removed = PreviewRequest {
            tab_id: tab.id,
            source: PreviewSource::Frame(tab.frames.remove(index)),
        };
        tab.kept_frames = None;
        if index < tab.excluded.len() {
            tab.excluded.remove(index);
        }
        tab.selected = if tab.selected > index {
            tab.selected - 1
        } else {
            tab.selected.min(tab.frames.len().saturating_sub(1))
        };
        self.frames_changed(|request| *request == removed);
    }

    /// Drags the frame at `from` to `to` -- the manual order, which clears
    /// the sort menu's own selection. Immediate before the first checkpoint,
    /// behind the counted warning once one exists. A no-op outside stacking
    /// mode or while this tab's own job is running.
    pub fn move_frame(&mut self, from: usize, to: usize) {
        if self.mode() != ShellMode::Stacking || self.job_running() {
            return;
        }
        let Some(tab) = self.state.active() else {
            return;
        };
        if from >= tab.frames.len() || to >= tab.frames.len() {
            return;
        }
        if self.frame_change_checkpoints() > 0 {
            self.state.pending_frame_change = Some(PendingFrameChange::Move { from, to });
        } else {
            self.apply_move_frame(from, to);
        }
        self.emit(ShellEvent::ImagesChanged);
    }

    fn apply_move_frame(&mut self, from: usize, to: usize) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let order = images::move_order(tab.frames.len(), from, to);
        tab.reorder(&order);
        tab.frame_sort = None;
        self.sync_analytics_to_active_tab();
        self.refresh_source_previews();
        self.keep_image_visible(to);
    }

    /// Sorts the active tab's frame list by `sort` -- one code path for "the
    /// order changed": the same gating and application [`Self::move_frame`]
    /// uses for a manual drag. A no-op while this tab's own job is running.
    pub fn set_frame_sort(&mut self, sort: images::FrameSort) {
        if self.mode() != ShellMode::Stacking || self.state.active().is_none() || self.job_running()
        {
            return;
        }
        self.state.images_sort_menu_open = false;
        if self.frame_change_checkpoints() > 0 {
            self.state.pending_frame_change = Some(PendingFrameChange::Sort(sort));
        } else {
            self.apply_sort(sort);
        }
        self.emit(ShellEvent::ImagesChanged);
    }

    /// Opens or closes the sort menu -- the same externally-driven
    /// convention `toggle_param_menu` uses for a settings row. A
    /// no-op outside stacking mode.
    pub fn toggle_images_sort_menu(&mut self) {
        if self.mode() != ShellMode::Stacking {
            return;
        }
        self.state.images_sort_menu_open = !self.state.images_sort_menu_open;
        self.emit(ShellEvent::ImagesChanged);
    }

    pub fn images_sort_menu_open(&self) -> bool {
        self.state.images_sort_menu_open
    }

    /// The [`Self::images_panel`] row currently being dragged, if any -- the
    /// origin slot's own placeholder styling and the floating copy
    /// [`Self::drag_offset`] positions both render against it.
    pub fn dragging_row(&self) -> Option<usize> {
        let drag = self.state.drag_row?;
        self.images_panel().row_of_frame(drag.from)
    }

    /// A moved drag keeps its panel-wide capture through a zero offset. A
    /// stationary source press remains uncaptured for ordinary row actions.
    pub fn drag_capture_active(&self) -> bool {
        self.state.drag_row.is_some_and(|drag| drag.capture_active)
    }

    /// The live pixel offset a drag has moved by since the press, clamped so
    /// the dragged row's floating copy never leaves the list's own content
    /// band. `0.0` with no drag in progress.
    pub fn drag_offset(&self) -> f32 {
        let Some(drag) = self.state.drag_row else {
            return 0.0;
        };
        let Some(tab) = self.state.active() else {
            return 0.0;
        };
        let row_height = self.image_row_height();
        let top = drag.from as f32 * row_height;
        let content_height = tab.frames.len() as f32 * row_height;
        let max = (content_height - row_height - top).max(0.0);
        (drag.current_y - drag.press_y).clamp(-top, max)
    }

    /// The [`Self::images_panel`] row a drag would land at if released right
    /// now -- the same rounding [`Self::frame_drag_pointer`]'s own release
    /// arm applies, read live off the drag's current position rather than a
    /// fresh pointer sample. `None` with no drag in progress.
    pub fn drag_target_row(&self) -> Option<usize> {
        let drag = self.state.drag_row?;
        self.images_panel()
            .row_of_frame(self.drag_target(&drag, drag.current_y))
    }

    /// The filename/image raw pointer stream for the row at `index`: `Down` starts a
    /// drag there; `Up` commits it, moving the row by however many whole
    /// [`images::ROW_HEIGHT`] steps `mouse_y` has travelled from the press;
    /// `Move` updates [`Self::drag_offset`], the floating copy's live
    /// position. `Move` and `Up` belong to the drag in progress whatever
    /// their `index`. A no-op outside stacking mode or while this tab's own
    /// job is running; `Down` on an unresolved row or past the end starts
    /// nothing.
    pub fn frame_drag_pointer(&mut self, index: usize, kind: PointerKind, mouse_y: f32) {
        if self.mode() != ShellMode::Stacking || self.job_running() {
            return;
        }
        match kind {
            PointerKind::Down => {
                let draggable = self.state.active().is_some_and(|tab| {
                    tab.frames
                        .get(index)
                        .is_some_and(|path| tab.meta.get(path).is_some_and(|meta| !meta.unresolved))
                });
                if !draggable {
                    return;
                }
                self.state.drag_row = Some(DragRow {
                    from: index,
                    press_y: mouse_y,
                    current_y: mouse_y,
                    capture_active: false,
                });
                self.emit(ShellEvent::ImagesChanged);
            }
            PointerKind::Move => {
                let Some(drag) = self.state.drag_row.as_mut() else {
                    return;
                };
                drag.current_y = mouse_y;
                drag.capture_active |= mouse_y != drag.press_y;
                self.emit(ShellEvent::ImagesChanged);
            }
            PointerKind::Up => {
                let Some(drag) = self.state.drag_row.take() else {
                    return;
                };
                let target = self.drag_target(&drag, mouse_y);
                if target != drag.from {
                    self.move_frame(drag.from, target);
                } else {
                    self.emit(ShellEvent::ImagesChanged);
                }
            }
        }
    }

    /// Advances a moved source drag while its physical pointer remains in the
    /// viewport's top or bottom row band. The bridge calls this every 30 ms
    /// while a drag is captured; a stationary press never reaches this path.
    pub fn advance_frame_drag_autoscroll(&mut self) -> bool {
        if self.mode() != ShellMode::Stacking || self.job_running() {
            return false;
        }
        let Some(drag) = self.state.drag_row else {
            return false;
        };
        if !drag.capture_active {
            return false;
        }
        let viewport = self.state.images_viewport_height;
        if viewport <= 0.0 {
            return false;
        }
        let row_height = self.image_row_height();
        let edge = (row_height / 2.0).min(viewport / 2.0);
        let physical_y = drag.current_y - self.state.images_scroll_y;
        let direction = if physical_y <= edge {
            -1.0
        } else if physical_y >= viewport - edge {
            1.0
        } else {
            return false;
        };
        let before = self.state.images_scroll_y;
        if !self.images_viewport_scrolled(before + direction * row_height / 4.0) {
            return false;
        }
        let moved = self.state.images_scroll_y - before;
        if let Some(drag) = self.state.drag_row.as_mut() {
            drag.current_y += moved;
        }
        true
    }

    fn cancel_frame_drag(&mut self) {
        self.state.drag_row = None;
    }

    fn drag_target(&self, drag: &DragRow, mouse_y: f32) -> usize {
        let Some(tab) = self.state.active() else {
            return drag.from;
        };
        let last = tab.frames.len().saturating_sub(1);
        let steps = ((mouse_y - drag.press_y) / self.image_row_height()).round() as isize;
        (drag.from as isize + steps).clamp(0, last as isize) as usize
    }

    fn apply_sort(&mut self, sort: images::FrameSort) {
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let order = images::sort_order(&tab.frames, sort, &tab.meta);
        tab.reorder(&order);
        tab.frame_sort = Some(sort);
        self.sync_analytics_to_active_tab();
        self.refresh_source_previews();
    }

    /// The sort menu's own selection -- `None` while the order came from a
    /// manual drag, or no tab is active.
    pub fn frame_sort(&self) -> Option<images::FrameSort> {
        self.state.active().and_then(|tab| tab.frame_sort)
    }

    /// The frame-set-change warning still open, if any -- `None` whenever
    /// the active tab carries no checkpoint of its own to invalidate, since
    /// there is nothing for a frame-set edit to disagree with. A pending
    /// duplicate question shows regardless of checkpoint count: it is about
    /// the import decision itself, not about re-fuse risk.
    pub fn pending_frame_change(&self) -> Option<images::FrameSetWarningCopy> {
        let pending = self.state.pending_frame_change.as_ref()?;
        if let PendingFrameChange::Duplicates(plan) = pending {
            let tab = self.state.active()?;
            let names: Vec<String> = plan
                .replace
                .iter()
                .filter_map(|&(position, _)| tab.frames.get(position).map(|p| images::file_name(p)))
                .collect();
            return Some(images::duplicate_question_copy(&names));
        }
        if self.frame_change_checkpoints() == 0 {
            return None;
        }
        Some(images::frame_set_warning_copy(
            pending.kind(),
            self.frame_change_checkpoints(),
        ))
    }

    /// The close question still open, if any: which tab, what closing it
    /// loses -- strokes in live, in-memory checkpoints, queued deletes -- and
    /// where saving it would write.
    pub fn pending_close(&self) -> Option<CloseGuardCopy> {
        let id = self.state.pending_close?;
        let tab = self.state.projects.iter().find(|tab| tab.id == id)?;
        let (listed, deletes) = tab.unsaved_parts();
        let ops: Vec<&job::Op> = tab
            .edit
            .as_ref()
            .map(|edit| edit.ops().collect())
            .unwrap_or_default();
        let mut parts = Vec::new();
        if !ops.is_empty() {
            parts.push(unsaved_ops(ops.iter().copied()));
        }
        if listed > 0 {
            parts.push(format!(
                "{listed} unsaved checkpoint{}",
                if listed == 1 { "" } else { "s" }
            ));
        }
        if deletes > 0 {
            parts.push(format!(
                "{deletes} checkpoint{} to delete",
                if deletes == 1 { "" } else { "s" }
            ));
        }
        Some(CloseGuardCopy {
            title: "Save this state first?".to_string(),
            context: format!("Closing {}", tab.title),
            body: format!("{}.", parts.join(", ")),
            info: String::new(),
            secondary_label: "Save and close".to_string(),
            confirm_label: "Close anyway".to_string(),
        })
    }

    /// The fuse question still open, if any: the ops a fuse would lose and
    /// what each answer does.
    pub fn pending_fuse_copy(&self) -> Option<CloseGuardCopy> {
        let (id, _) = self.state.pending_fuse?;
        let tab = self.state.projects.iter().find(|tab| tab.id == id)?;
        let ops: Vec<&job::Op> = tab.edit.as_ref()?.ops().collect();
        Some(CloseGuardCopy {
            title: "Save your edits first?".to_string(),
            context: format!("Fusing {}", tab.title),
            body: format!("{} will be lost.", unsaved_ops(ops)),
            info: String::new(),
            secondary_label: "Save and fuse".to_string(),
            confirm_label: "Fuse anyway".to_string(),
        })
    }

    /// Clears the fuse question, returning its tab's index -- `None` when the
    /// tab is gone -- and the press it interrupted.
    fn take_pending_fuse(&mut self) -> Option<(Option<usize>, FuseEntry)> {
        let (id, entry) = self.state.pending_fuse.take()?;
        self.emit(ShellEvent::ProjectsChanged);
        let index = self.state.projects.iter().position(|tab| tab.id == id);
        Some((index, entry))
    }

    /// Repeats `entry` on tab `index` without asking again. Returns whether
    /// a run started or was enqueued.
    fn resume_fuse(&mut self, index: usize, entry: FuseEntry) -> bool {
        match entry {
            FuseEntry::Fuse => self.start_fuse_at(index, true),
            FuseEntry::Retry => self.retry_fuse_at(index, true),
            FuseEntry::RunAgain => self.run_gallery_action_at(index, true),
        }
    }

    /// The restore question still open, if any: the ops it would drop, the
    /// row it would restore and what each answer does.
    pub fn pending_restore_copy(&self) -> Option<CloseGuardCopy> {
        let (id, key) = self.state.pending_restore.as_ref()?;
        let tab = self.state.active().filter(|tab| tab.id == *id)?;
        let ops: Vec<&job::Op> = tab.edit.as_ref()?.ops().collect();
        let panel = self.checkpoints_panel();
        let target = panel
            .entries
            .iter()
            .find(|entry| entry.id.as_deref() == Some(key.as_str()))?;
        let are = if ops.len() == 1 { "is" } else { "are" };
        Some(CloseGuardCopy {
            title: "Save this state first?".to_string(),
            context: format!("Restoring {} · {}", target.algorithm, target.time_text),
            body: format!(
                "{} since the last checkpoint {are} not saved.",
                checkpoints::op_summary(ops)
            ),
            info: String::new(),
            secondary_label: "Save first, then restore".to_string(),
            confirm_label: "Discard and restore".to_string(),
        })
    }

    /// Clears the restore question, returning the index of its tab -- `None`
    /// when that tab is no longer the active one, so no answer restores
    /// anything -- and its row key.
    fn take_pending_restore(&mut self) -> Option<(Option<usize>, String)> {
        let (id, key) = self.state.pending_restore.take()?;
        self.emit(ShellEvent::ProjectsChanged);
        let index = self
            .state
            .active
            .filter(|&i| self.state.projects.get(i).is_some_and(|tab| tab.id == id));
        Some((index, key))
    }

    /// The pending close's tab index, clearing the question either way.
    fn take_pending_close(&mut self) -> Option<usize> {
        let id = self.state.pending_close.take()?;
        self.state.projects.iter().position(|tab| tab.id == id)
    }

    /// `Cancel` on the close question: the tab stays open, all it holds kept.
    pub fn cancel_close(&mut self) {
        self.state.pending_close = None;
        self.emit(ShellEvent::ProjectsChanged);
    }

    /// `Close without saving`: closes the asking tab and drops its held
    /// checkpoints.
    pub fn close_without_saving(&mut self) {
        match self.take_pending_close() {
            Some(index) => self.remove_tab(index, Instant::now()),
            None => self.emit(ShellEvent::ProjectsChanged),
        }
    }

    /// `Save and close`: clears the question and starts saving the asking
    /// tab as `save_project_at` does. The tab closes once that write
    /// has settled and nothing is unsaved on it -- otherwise the question is
    /// raised again, unless a quit or rail question is open; a failed write
    /// leaves the tab open. Returns whether a
    /// save started; with another save running nothing happens and the
    /// question stays.
    pub fn start_save_and_close(&mut self, pick: impl FnOnce(&Path) -> Option<PathBuf>) -> bool {
        match self.save_and_close_request() {
            Some(ask) => {
                let (tab_id, path) = ask.answer(pick);
                self.save_and_close_chosen(tab_id, path)
            }
            None => false,
        }
    }

    /// The first half of [`Self::start_save_and_close`]: where the asking tab
    /// saves, leaving the question open. `None` with another save running
    /// (the question stays) and, clearing the question, when no question is
    /// open or its tab has nothing to write.
    pub fn save_and_close_request(&mut self) -> Option<SaveAsk> {
        if self.save_in_flight() {
            return None;
        }
        let ask = self
            .state
            .pending_close
            .and_then(|id| self.tab_index(id))
            .and_then(|index| self.save_request(index));
        if ask.is_none() {
            self.state.pending_close = None;
            self.emit(ShellEvent::ProjectsChanged);
        }
        ask
    }

    /// The second half of [`Self::start_save_and_close`]: `path` is where the
    /// asking tab saves, `None` when the save dialog was cancelled -- the
    /// question clears either way. Does nothing unless the close question is
    /// still open for `tab_id` and no save is running. Returns whether a save
    /// started.
    pub fn save_and_close_chosen(&mut self, tab_id: u64, path: Option<PathBuf>) -> bool {
        if self.state.pending_close != Some(tab_id) || self.save_in_flight() {
            return false;
        }
        self.state.pending_close = None;
        let started = path.is_some_and(|path| self.save_project_chosen(tab_id, path));
        if started {
            self.state.save.then = AfterSave::CloseTab(tab_id);
        } else {
            self.emit(ShellEvent::ProjectsChanged);
        }
        started
    }

    /// [`Self::start_save_and_close`] run to completion on the calling
    /// thread: the entry for headless runs and tests. Returns whether the
    /// save started and wrote.
    pub fn save_and_close(&mut self, pick: impl FnOnce(&Path) -> Option<PathBuf>) -> bool {
        let started = self.start_save_and_close(pick);
        self.finish_saves() && started
    }

    /// The quit question still open, if any: how many tabs hold unsaved work
    /// -- a modified live, an in-memory checkpoint, a queued delete -- or a
    /// parked run nobody decided on.
    pub fn pending_quit_copy(&self) -> Option<CloseGuardCopy> {
        if !self.state.pending_quit {
            return None;
        }
        let n = self
            .state
            .projects
            .iter()
            .filter(|tab| tab.quit_loses_work())
            .count();
        let body = if n == 1 {
            "1 project has unsaved work.".to_string()
        } else {
            format!("{n} projects have unsaved work.")
        };
        Some(CloseGuardCopy {
            title: "Quit without saving?".to_string(),
            context: "Quitting FocusForge".to_string(),
            body,
            info: String::new(),
            secondary_label: "Save all and quit".to_string(),
            confirm_label: "Quit without saving".to_string(),
        })
    }

    /// `Cancel` on the quit question: every tab stays open, all it holds
    /// kept.
    pub fn cancel_quit(&mut self) {
        self.state.pending_quit = false;
        self.emit(ShellEvent::ProjectsChanged);
    }

    fn request_window_close(&self) {
        if self.state.detached.is_some() {
            self.emit(ShellEvent::DetachedWindowCloseRequested);
        }
        self.emit(ShellEvent::WindowCloseRequested);
    }

    /// `Quit without saving`: closes the window, dropping every tab's held
    /// checkpoints.
    pub fn quit_without_saving(&mut self) {
        self.state.pending_quit = false;
        self.remove_parked_runs();
        self.request_window_close();
    }

    /// `Save all and quit`: asks `pick` now for each tab that would lose work
    /// on close, then saves them in turn. The window closes after the last
    /// write unless a tab holds unsaved work, then the quit question
    /// returns. A declined pick or failed write cancels the quit, keeping
    /// what saved. Returns whether every pick was answered and the first
    /// save started.
    pub fn start_save_all_and_quit(&mut self, pick: impl Fn(&Path) -> Option<PathBuf>) -> bool {
        if self.save_in_flight() {
            return false;
        }
        let chosen = answer_all(self.save_all_requests(), pick);
        self.queue_save_all_and_quit(&chosen)
    }

    /// The first half of [`Self::start_save_all_and_quit`]: the proposed
    /// destination of every never-saved tab that would lose work on close, in
    /// tab order. Opened tabs write to their own file and ask nothing.
    pub fn save_all_requests(&self) -> Vec<(u64, PathBuf)> {
        self.state
            .projects
            .iter()
            .filter(|tab| tab.loses_on_close())
            .filter_map(|tab| match save_ask(tab) {
                SaveAsk::Ask(id, proposed) => Some((id, proposed)),
                SaveAsk::Write(..) => None,
            })
            .collect()
    }

    /// The second half of [`Self::start_save_all_and_quit`], for the dialogs
    /// answered off the controller: queues every tab that would lose work on
    /// close -- an opened tab to its own file, a never-saved one to its
    /// `chosen` path -- and starts saving. The first never-saved tab without
    /// one cancels the quit. A no-op unless the quit question is still open
    /// and no save is running. Returns whether every tab had a destination.
    pub fn save_all_and_quit_chosen(&mut self, chosen: &[(u64, PathBuf)]) -> bool {
        if self.save_in_flight() || !self.state.pending_quit {
            return false;
        }
        self.queue_save_all_and_quit(chosen)
    }

    /// Queues every tab that would lose work on close -- an opened tab to its
    /// own file, a never-saved one to its `chosen` path -- and starts saving.
    /// The first never-saved tab without one cancels the quit. Returns whether
    /// every tab had a destination.
    fn queue_save_all_and_quit(&mut self, chosen: &[(u64, PathBuf)]) -> bool {
        let mut queue = VecDeque::new();
        let mut declined = false;
        for tab in self
            .state
            .projects
            .iter()
            .filter(|tab| tab.loses_on_close())
        {
            let target = match save_ask(tab) {
                SaveAsk::Write(_, target) => Some(target),
                SaveAsk::Ask(id, _) => chosen
                    .iter()
                    .find_map(|(chosen_id, path)| (*chosen_id == id).then(|| path.clone())),
            };
            match target {
                Some(target) => queue.push_back((tab.id, target)),
                None => {
                    declined = true;
                    break;
                }
            }
        }
        self.state.pending_quit = false;
        self.state.save.queue = queue;
        if !declined {
            self.state.save.then = AfterSave::Quit;
        }
        let advanced = self.advance_saves();
        self.emit(ShellEvent::ProjectsChanged);
        !declined && advanced
    }

    /// [`Self::start_save_all_and_quit`] run to completion on the calling
    /// thread: the entry for headless runs and tests. Returns whether every
    /// save started and wrote.
    pub fn save_all_and_quit(&mut self, pick: impl Fn(&Path) -> Option<PathBuf>) -> bool {
        let started = self.start_save_all_and_quit(pick);
        self.finish_saves() && started
    }

    /// The close guard's `Cancel`, whichever question is open -- the fuse or
    /// restore question, a close question, otherwise a quit question. A no-op
    /// with none open.
    pub fn close_guard_cancelled(&mut self) {
        if self.state.pending_fuse.is_some() {
            self.take_pending_fuse();
        } else if self.state.pending_restore.is_some() {
            self.take_pending_restore();
        } else if self.state.pending_close.is_some() {
            self.cancel_close();
        } else if self.state.pending_quit {
            self.cancel_quit();
        }
    }

    /// [`Self::start_close_guard_secondary`] run to completion on the calling
    /// thread: the entry for headless runs and tests.
    pub fn close_guard_secondary_pressed(
        &mut self,
        pick: impl Fn(&Path) -> Option<PathBuf>,
    ) -> bool {
        let started = self.start_close_guard_secondary(pick);
        self.finish_saves() && started
    }

    /// The close guard's secondary answer, whichever question is open --
    /// [`Self::snapshot_live`] then the interrupted fuse for the fuse
    /// question, [`Self::start_save_and_close`] for a close question,
    /// [`Self::start_save_all_and_quit`] for a quit question. `false` with
    /// none open, and for a fuse question when no run started or was queued.
    pub fn start_close_guard_secondary(&mut self, pick: impl Fn(&Path) -> Option<PathBuf>) -> bool {
        match self.close_guard_secondary_request() {
            GuardSecondary::Done(started) => started,
            GuardSecondary::Close(ask) => {
                let (tab_id, path) = ask.answer(pick);
                self.save_and_close_chosen(tab_id, path)
            }
            GuardSecondary::Quit(requests) => {
                let chosen = answer_all(requests, pick);
                self.save_all_and_quit_chosen(&chosen)
            }
        }
    }

    /// The first half of [`Self::start_close_guard_secondary`]: runs the fuse
    /// and restore answers, which need no dialog, and for a close or quit
    /// question returns what to ask, leaving the question open for
    /// [`Self::save_and_close_chosen`] or [`Self::save_all_and_quit_chosen`].
    pub fn close_guard_secondary_request(&mut self) -> GuardSecondary {
        if let Some((index, entry)) = self.take_pending_fuse() {
            GuardSecondary::Done(match index {
                Some(index) if self.snapshot_live(index) => self.resume_fuse(index, entry),
                _ => false,
            })
        } else if let Some((tab, key)) = self.take_pending_restore() {
            if let Some(index) = tab
                && self.snapshot_live(index)
            {
                self.restore_row(key);
            }
            GuardSecondary::Done(false)
        } else if self.state.pending_close.is_some() {
            self.save_and_close_request()
                .map_or(GuardSecondary::Done(false), GuardSecondary::Close)
        } else if self.state.pending_quit && !self.save_in_flight() {
            GuardSecondary::Quit(self.save_all_requests())
        } else {
            GuardSecondary::Done(false)
        }
    }

    /// The close guard's destructive answer, whichever question is open --
    /// the interrupted fuse for the fuse question,
    /// [`Self::close_without_saving`] for a close question,
    /// [`Self::quit_without_saving`] for a quit question. A no-op with none
    /// open.
    pub fn close_guard_confirmed(&mut self) {
        if let Some((index, entry)) = self.take_pending_fuse() {
            if let Some(index) = index {
                self.resume_fuse(index, entry);
            }
        } else if let Some((tab, key)) = self.take_pending_restore() {
            if tab.is_some() {
                self.restore_row(key);
            }
        } else if self.state.pending_close.is_some() {
            self.close_without_saving();
        } else if self.state.pending_quit {
            self.quit_without_saving();
        }
    }

    /// Applies the pending frame-set change and re-fuses -- the ordinary
    /// [`Self::start_fuse`], which appends a checkpoint onto an
    /// already-`Opened` tab rather than discarding any. A no-op, returning
    /// `false`, with nothing pending.
    pub fn confirm_frame_change(&mut self) -> bool {
        let Some(pending) = self.state.pending_frame_change.take() else {
            return false;
        };
        match pending {
            PendingFrameChange::Add(plan) => self.apply_add_frames(&plan),
            // Never calls `start_fuse` directly; stages through the same
            // checkpoint gate every other add goes through.
            PendingFrameChange::Duplicates(plan) => {
                let existing = self
                    .state
                    .active()
                    .map(|tab| tab.frames.clone())
                    .unwrap_or_default();
                self.stage_import(plan.without_same_path_replacements(&existing));
                return false;
            }
            PendingFrameChange::Move { from, to } => self.apply_move_frame(from, to),
            PendingFrameChange::Sort(sort) => self.apply_sort(sort),
            PendingFrameChange::Remove(index) => self.apply_remove_frame(index),
        }
        self.emit(ShellEvent::ImagesChanged);
        self.start_fuse()
    }

    /// The duplicate question's non-destructive answer: keeps every
    /// existing frame, staging only the incoming files that were not
    /// conflicts (through the same checkpoint gate every other add goes
    /// through). `false` with nothing pending, or nothing pending a
    /// duplicate answer.
    pub fn keep_existing(&mut self) -> bool {
        match self.state.pending_frame_change.take() {
            Some(PendingFrameChange::Duplicates(plan)) => {
                self.stage_import(ImportPlan {
                    add: plan.add,
                    replace: Vec::new(),
                });
                true
            }
            other => {
                self.state.pending_frame_change = other;
                false
            }
        }
    }

    /// Withdraws the pending frame-set change with nothing applied -- the
    /// project stays exactly as it was.
    pub fn cancel_frame_change(&mut self) {
        self.state.pending_frame_change = None;
        self.emit(ShellEvent::ImagesChanged);
    }

    /// `Remove`'s own non-destructive footer button: withdraws the pending
    /// removal and excludes that frame instead -- the reversible default,
    /// immediate, no re-fuse. `false` when nothing pending is a removal.
    pub fn exclude_instead(&mut self) -> bool {
        match self.state.pending_frame_change.take() {
            Some(PendingFrameChange::Remove(index)) => {
                self.toggle_frame_excluded(index);
                true
            }
            other => {
                self.state.pending_frame_change = other;
                false
            }
        }
    }

    /// Every frame-set warning's own non-destructive alternative: opens a
    /// new, checkpoint-free tab over the active tab's current frame set and
    /// explicit Fuse/Align settings, withdraws the pending change, and
    /// leaves the active tab exactly as it was. `false` with nothing
    /// pending or no active tab.
    pub fn new_project_instead(&mut self) -> bool {
        if self.state.pending_frame_change.take().is_none() {
            return false;
        }
        let Some(tab) = self.state.active() else {
            return false;
        };
        let dir = match &tab.project {
            GuiProject::Opened(project) => project
                .path()
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_default(),
            GuiProject::Unsaved(group) => group.dir.clone(),
        };
        let name = format!("{} copy", tab.title);
        self.next_tab_id += 1;
        let id = self.next_tab_id;
        let mut new_tab = ProjectTab::new(
            entry::duplicate_as_unsaved(dir, name, tab.frames.clone()),
            id,
            None,
            Some(tab.meta.clone()),
            None,
        );
        new_tab.fuse_id = tab.fuse_id.clone();
        new_tab.align_id = tab.align_id.clone();
        new_tab.fuse_values = tab.fuse_values.clone();
        new_tab.align_values = tab.align_values.clone();
        new_tab.project_values = tab.project_values.clone();
        new_tab.remembered = tab.remembered.clone();
        self.state.projects.push(new_tab);
        let index = self.state.projects.len() - 1;
        self.request_tab_thumbnail(index);
        self.set_active_tab(Some(index));
        self.emit(ShellEvent::ProjectsChanged);
        true
    }

    /// Moves the `Images` list to `offset_px` over `panel`, the current list;
    /// `None` builds it.
    fn set_images_scroll(&mut self, offset_px: f32, panel: Option<&images::ImagesModel>) {
        if self.mirror_images_scroll(offset_px, panel).0 {
            self.emit(ShellEvent::ImagesScrolled);
        }
    }

    /// Mirrors the `Images` list's own scroll offset, clamped. Returns
    /// whether the offset moved; the panel is republished only when the rows
    /// the list draws changed, since those are the rows whose pixels it needs.
    pub fn images_viewport_scrolled(&mut self, offset_px: f32) -> bool {
        let (moved, rows_changed) = self.mirror_images_scroll(offset_px, None);
        if rows_changed {
            self.emit(ShellEvent::ImagesScrolled);
        }
        moved
    }

    /// Stores the clamped `offset_px` and re-queues the previews over
    /// `panel`, the current list (`None` builds it); returns `(offset moved,
    /// visible rows changed)`.
    fn mirror_images_scroll(
        &mut self,
        offset_px: f32,
        panel: Option<&images::ImagesModel>,
    ) -> (bool, bool) {
        let built;
        let panel = match panel {
            Some(panel) => panel,
            None => {
                built = self.images_panel();
                &built
            }
        };
        let before = self.visible_image_rows(panel);
        let offset = settings_panel::clamp_panel_scroll(
            offset_px,
            panel.content_height(),
            self.state.images_viewport_height,
        );
        let moved = offset != self.state.images_scroll_y;
        self.state.images_scroll_y = offset;
        if moved {
            self.refresh_source_previews_in(Some(panel));
        }
        (moved, self.visible_image_rows(panel) != before)
    }

    /// The `Images` panel scrollbar thumb's current `(top, height)` in
    /// track-pixel space -- [`Self::settings_scrollbar_thumb`]'s twin.
    fn images_scrollbar_thumb(&self) -> (f32, f32) {
        let content_height = self.images_content_height();
        let viewport_height = self.state.images_viewport_height;
        if content_height <= 0.0 {
            return (0.0, viewport_height);
        }
        let height = (viewport_height * viewport_height / content_height).max(16.0);
        let top = self.state.images_scroll_y * viewport_height / content_height;
        (top, height)
    }

    /// A press on the `Images` scrollbar -- [`Self::scrollbar_pointer`]'s
    /// twin.
    pub fn images_scrollbar_pointer(&mut self, kind: PointerKind, mouse_y: f32) {
        match kind {
            PointerKind::Down => {
                let (thumb_top, thumb_height) = self.images_scrollbar_thumb();
                if mouse_y >= thumb_top && mouse_y < thumb_top + thumb_height {
                    self.state.images_scrollbar_drag = Some(mouse_y - thumb_top);
                } else {
                    let viewport_height = self.state.images_viewport_height.max(1.0);
                    let content_height = self.images_content_height();
                    let target_top = mouse_y - thumb_height / 2.0;
                    self.set_images_scroll(target_top * content_height / viewport_height, None);
                    self.state.images_scrollbar_drag = Some(thumb_height / 2.0);
                }
            }
            PointerKind::Up => self.state.images_scrollbar_drag = None,
            PointerKind::Move => {}
        }
    }

    /// The live `Images` scrollbar drag, if any -- [`Self::scrollbar_dragged`]'s
    /// twin.
    pub fn images_scrollbar_dragged(&mut self, mouse_y: f32) {
        let Some(grab_offset) = self.state.images_scrollbar_drag else {
            return;
        };
        let viewport_height = self.state.images_viewport_height.max(1.0);
        let content_height = self.images_content_height();
        let target_top = mouse_y - grab_offset;
        self.set_images_scroll(target_top * content_height / viewport_height, None);
    }

    /// A press on the Input map scrollbar, given the table's current
    /// `content_y` (minus the scroll offset) and its content and viewport
    /// heights. A press on the thumb grabs it where it is drawn; a press on
    /// the bare track centres the thumb there and returns the new scroll
    /// offset. A table that fits its viewport draws no thumb and takes no
    /// press.
    pub fn input_map_scrollbar_pointer(
        &mut self,
        kind: PointerKind,
        mouse_y: f32,
        content_y: f32,
        content_height: f32,
        viewport_height: f32,
    ) -> Option<f32> {
        self.flickable_scrollbar_pointer(
            kind,
            mouse_y,
            content_y,
            content_height,
            viewport_height,
            true,
        )
    }

    /// A press on the scrollbar of a pick-a-row dialog's list: the thumb is
    /// grabbed where it is drawn, the bare track centres the thumb there and
    /// returns the new scroll offset.
    pub fn choice_list_scrollbar_pointer(
        &mut self,
        kind: PointerKind,
        mouse_y: f32,
        content_y: f32,
        content_height: f32,
        viewport_height: f32,
    ) -> Option<f32> {
        self.input_map_scrollbar_pointer(kind, mouse_y, content_y, content_height, viewport_height)
    }

    /// A press on a Live stack dock scrollbar: one on the thumb grabs it where
    /// it is drawn, and the bare track takes none.
    pub fn live_settings_scrollbar_pointer(
        &mut self,
        kind: PointerKind,
        mouse_y: f32,
        content_y: f32,
        content_height: f32,
        viewport_height: f32,
    ) {
        self.flickable_scrollbar_pointer(
            kind,
            mouse_y,
            content_y,
            content_height,
            viewport_height,
            false,
        );
    }

    fn flickable_scrollbar_pointer(
        &mut self,
        kind: PointerKind,
        mouse_y: f32,
        content_y: f32,
        content_height: f32,
        viewport_height: f32,
        track_jumps: bool,
    ) -> Option<f32> {
        match kind {
            PointerKind::Down if content_height > viewport_height => {
                let offset = -content_y;
                let thumb_top = offset * viewport_height / content_height;
                let thumb_height = (viewport_height * viewport_height / content_height).max(16.0);
                if mouse_y >= thumb_top && mouse_y < thumb_top + thumb_height {
                    self.state.flickable_scrollbar_drag = Some(mouse_y - thumb_top);
                    return None;
                }
                self.state.flickable_scrollbar_drag = track_jumps.then_some(thumb_height / 2.0);
                let target = flickable_scroll_offset(
                    mouse_y - thumb_height / 2.0,
                    content_height,
                    viewport_height,
                );
                (track_jumps && target != offset).then_some(target)
            }
            PointerKind::Down | PointerKind::Up => {
                self.state.flickable_scrollbar_drag = None;
                None
            }
            PointerKind::Move => None,
        }
    }

    /// The live drag of a scrollbar over a `Flickable`: the scroll offset
    /// that puts the thumb under the pointer at its grab point, or `None`
    /// with no grab.
    pub fn flickable_scrollbar_dragged(
        &mut self,
        mouse_y: f32,
        content_height: f32,
        viewport_height: f32,
    ) -> Option<f32> {
        if content_height <= viewport_height {
            self.state.flickable_scrollbar_drag = None;
        }
        let grab = self.state.flickable_scrollbar_drag?;
        Some(flickable_scroll_offset(
            mouse_y - grab,
            content_height,
            viewport_height,
        ))
    }

    /// The `Images` panel viewport's measured height -- pushed on install
    /// and on every resize; re-clamps the scroll offset.
    pub fn set_images_viewport_height(&mut self, height: f32) {
        self.state.images_viewport_height = height.max(0.0);
        self.mirror_images_scroll(self.state.images_scroll_y, None);
        self.refresh_source_previews();
        self.emit(ShellEvent::ImagesScrolled);
    }

    /// The `Images` list's scroll offset, clamped to the active tab's rows.
    pub fn images_scroll_y(&self) -> f32 {
        self.images_scroll_y_in(self.images_content_height())
    }

    /// [`Self::images_scroll_y`] for a list `content_height` tall, so a caller
    /// holding the model does not build it again.
    pub fn images_scroll_y_in(&self, content_height: f32) -> f32 {
        settings_panel::clamp_panel_scroll(
            self.state.images_scroll_y,
            content_height,
            self.state.images_viewport_height,
        )
    }

    /// Scrolls the `Checkpoints` list by `delta_px`, clamped to its current
    /// content/viewport -- the Images list's own scroll handler's twin.
    pub fn scroll_checkpoints_panel(&mut self, delta_px: f32) {
        self.set_checkpoints_scroll(self.state.checkpoints_scroll_y + delta_px);
    }

    /// [`Self::set_images_scroll`]'s twin.
    fn set_checkpoints_scroll(&mut self, offset_px: f32) {
        let content_height = self.checkpoints_panel().content_height;
        let viewport_height = self.state.checkpoints_viewport_height;
        let offset = settings_panel::clamp_panel_scroll(offset_px, content_height, viewport_height);
        if offset != self.state.checkpoints_scroll_y {
            self.state.checkpoints_scroll_y = offset;
            self.emit(ShellEvent::CheckpointsChanged);
        }
    }

    /// The `Checkpoints` panel scrollbar thumb's current `(top, height)` in
    /// track-pixel space -- [`Self::images_scrollbar_thumb`]'s twin.
    fn checkpoints_scrollbar_thumb(&self) -> (f32, f32) {
        let content_height = self.checkpoints_panel().content_height;
        let viewport_height = self.state.checkpoints_viewport_height;
        if content_height <= 0.0 {
            return (0.0, viewport_height);
        }
        let height = (viewport_height * viewport_height / content_height).max(16.0);
        let top = self.state.checkpoints_scroll_y * viewport_height / content_height;
        (top, height)
    }

    /// A press on the `Checkpoints` scrollbar -- [`Self::images_scrollbar_pointer`]'s
    /// twin.
    pub fn checkpoints_scrollbar_pointer(&mut self, kind: PointerKind, mouse_y: f32) {
        match kind {
            PointerKind::Down => {
                let (thumb_top, thumb_height) = self.checkpoints_scrollbar_thumb();
                if mouse_y >= thumb_top && mouse_y < thumb_top + thumb_height {
                    self.state.checkpoints_scrollbar_drag = Some(mouse_y - thumb_top);
                } else {
                    let viewport_height = self.state.checkpoints_viewport_height.max(1.0);
                    let content_height = self.checkpoints_panel().content_height;
                    let target_top = mouse_y - thumb_height / 2.0;
                    self.set_checkpoints_scroll(target_top * content_height / viewport_height);
                    self.state.checkpoints_scrollbar_drag = Some(thumb_height / 2.0);
                }
            }
            PointerKind::Up => self.state.checkpoints_scrollbar_drag = None,
            PointerKind::Move => {}
        }
    }

    /// The live `Checkpoints` scrollbar drag, if any -- [`Self::images_scrollbar_dragged`]'s
    /// twin.
    pub fn checkpoints_scrollbar_dragged(&mut self, mouse_y: f32) {
        let Some(grab_offset) = self.state.checkpoints_scrollbar_drag else {
            return;
        };
        let viewport_height = self.state.checkpoints_viewport_height.max(1.0);
        let content_height = self.checkpoints_panel().content_height;
        let target_top = mouse_y - grab_offset;
        self.set_checkpoints_scroll(target_top * content_height / viewport_height);
    }

    /// The `Checkpoints` panel viewport's measured height -- pushed on
    /// install and on every resize; re-clamps the scroll offset --
    /// [`Self::set_images_viewport_height`]'s twin.
    pub fn set_checkpoints_viewport_height(&mut self, height: f32) {
        self.state.checkpoints_viewport_height = height.max(0.0);
        let content_height = self.checkpoints_panel().content_height;
        self.state.checkpoints_scroll_y = settings_panel::clamp_panel_scroll(
            self.state.checkpoints_scroll_y,
            content_height,
            self.state.checkpoints_viewport_height,
        );
        self.emit(ShellEvent::CheckpointsChanged);
    }

    /// [`Self::images_scroll_y`]'s twin.
    pub fn checkpoints_scroll_y(&self) -> f32 {
        self.state.checkpoints_scroll_y
    }

    /// The current index of the tab carrying id `id`, if it is still open --
    /// what lets the live-run slot and the queue outlive a close that shifts
    /// every later index down.
    fn tab_index(&self, id: u64) -> Option<usize> {
        self.state.projects.iter().position(|tab| tab.id == id)
    }

    /// The id of the tab currently at tab-strip index `index`, if any --
    /// resolved once, before starting a `Find frames…` verification whose
    /// own worker thread must survive a later close or reorder shifting
    /// that index.
    pub fn tab_id_at(&self, index: usize) -> Option<u64> {
        self.state.projects.get(index).map(|tab| tab.id)
    }

    /// The tab a worker thread is actually running against, if any --
    /// `None` the instant the worker has finished and its outcome not yet
    /// read, and `None` once its own tab has closed.
    fn running_tab(&self) -> Option<usize> {
        if self.job.control.is_some() {
            self.job.tab_id.and_then(|id| self.tab_index(id))
        } else {
            None
        }
    }

    /// Whether the *active* tab's own run is live -- the deferred-capability
    /// pattern `editor_enabled`/`export_enabled` already use. The panel
    /// reads this as a whole-panel disable, scoped to whichever tab is in
    /// front.
    pub fn job_running(&self) -> bool {
        self.state
            .active()
            .is_some_and(|tab| job::is_live(&tab.run))
    }

    /// Whether a fuse worker is live, regardless of which tab it belongs to,
    /// or a capture runs -- what refuses a second concurrent start. Stays
    /// `true` across the gap between a worker finishing and
    /// [`Self::settle_job`] reading its outcome.
    pub fn any_job_running(&self) -> bool {
        self.job.control.is_some() || self.rig.capturing()
    }

    /// Whether tab `index` would join the queue if its primary button
    /// (`Fuse stack` or, on a failed tab, `Retry`) were pressed right now:
    /// another run is live and this tab holds none of it -- neither the
    /// live run, a place in the queue, nor a pause.
    fn would_queue(&self, index: usize) -> bool {
        self.any_job_running()
            && self.state.projects.get(index).is_some_and(|tab| {
                !matches!(tab.run, job::RunState::Running | job::RunState::Paused)
            })
    }

    /// Whether there is work the shell still owes an answer to -- a live
    /// worker or a non-empty queue. Broader than [`Self::any_job_running`]:
    /// a queued tab has no worker of its own, but the poll timer still has
    /// to keep running for it.
    pub fn work_pending(&self) -> bool {
        self.any_job_running() || !self.job.queue.is_empty()
    }

    /// Rewrites every queued tab's [`job::RunState::Queued`] position from
    /// [`JobSlot::queue`]'s current order -- a live fuse holds position 1,
    /// so the queue's head reads `2`; behind a capture it reads `1`. Called
    /// at the end of every push, removal or pop so [`job::stage_word`] stays a
    /// pure function of the state it is handed.
    fn renumber_queue(&mut self) {
        let head = if self.rig.capturing() { 1 } else { 2 };
        let ids: Vec<u64> = self.job.queue.iter().copied().collect();
        for (i, id) in ids.into_iter().enumerate() {
            if let Some(index) = self.tab_index(id)
                && let Some(tab) = self.state.projects.get_mut(index)
            {
                tab.run = job::RunState::Queued { position: head + i };
            }
        }
    }

    /// Assembles the [`job::JobRequest`] tab `index` would run right now,
    /// from its current frames and explicit settings -- what a direct start
    /// and a promotion out of the queue both call, so a queued tab's request
    /// is built at the moment it starts rather than at the moment it was
    /// queued. `None` only if `index` no longer names an open tab.
    pub fn job_request_for(&self, index: usize) -> Option<job::JobRequest> {
        let tab = self.state.projects.get(index)?;
        let frames = tab.included_frames();
        let scratch_root = self.scratch_root();
        let (staging_key, hold_dir) = hold_dir_for(tab, &scratch_root);
        Some(job::JobRequest {
            frames,
            hold_dir,
            scratch_root,
            staging_key,
            fuse_id: tab.fuse_id.clone(),
            fuse_values: tab.fuse_values.clone(),
            align_id: settings_panel::project_flag(&tab.project_values, "align")
                .then(|| tab.align_id.clone()),
            align_values: tab.align_values.clone(),
            align_lax: true,
            crop: settings_panel::project_flag(&tab.project_values, "auto-crop"),
            equalize: settings_panel::equalization_settings(&tab.fuse_id, &tab.project_values),
            defects: settings_panel::defect_settings(&tab.fuse_id, &tab.project_values),
            gpu: self.performance.gpu,
            max_host_memory: self.performance.max_host_memory_bytes(),
            max_vram: self.performance.max_vram_bytes(),
            raw_precision: tab.raw_precision(),
        })
    }

    /// Turns GPU-backed fusion on or off for every run this controller
    /// starts from here on -- never mid-run -- and saves the choice when a
    /// config directory is installed.
    pub fn set_gpu_fusion(&mut self, gpu_fusion: bool) {
        self.performance.gpu = gpu_fusion;
        self.save_performance();
    }

    /// Holds the host-memory number as typed; nothing is stored or saved
    /// until [`Self::commit_cap_drafts`].
    pub fn edit_host_memory_cap(&mut self, number: &str) {
        self.host_cap_draft = Some(number.to_string());
    }

    /// [`Self::edit_host_memory_cap`] for the VRAM cap.
    pub fn edit_vram_cap(&mut self, number: &str) {
        self.vram_cap_draft = Some(number.to_string());
    }

    /// Commits each cap number typed since the last commit, in the unit its
    /// row shows. Runs when a number is confirmed, when the settings section
    /// changes and when the settings window closes; with nothing typed it
    /// does nothing.
    pub fn commit_cap_drafts(&mut self) {
        if let Some(number) = self.host_cap_draft.take() {
            let unit = self.performance_view().host_cap.unit;
            self.commit_host_cap(&number, unit);
        }
        if let Some(number) = self.vram_cap_draft.take() {
            let unit = self.performance_view().vram_cap.unit;
            self.commit_vram_cap(&number, unit);
        }
    }

    /// Commits the host row in `label`'s unit at once, with the number it
    /// shows or, when one was typed and not yet confirmed, that number.
    pub fn set_host_cap_unit(&mut self, label: &str) {
        self.host_unit_open = false;
        if let Some(unit) = CapUnit::from_label(label) {
            let number = match self.host_cap_draft.take() {
                Some(number) => number,
                None => self.performance_view().host_cap.text,
            };
            self.commit_host_cap(&number, unit);
        }
    }

    /// [`Self::set_host_cap_unit`] for the VRAM row.
    pub fn set_vram_cap_unit(&mut self, label: &str) {
        self.vram_unit_open = false;
        if let Some(unit) = CapUnit::from_label(label) {
            let number = match self.vram_cap_draft.take() {
                Some(number) => number,
                None => self.performance_view().vram_cap.text,
            };
            self.commit_vram_cap(&number, unit);
        }
    }

    /// Opens the host row's unit list, or closes it when open.
    pub fn toggle_host_unit_list(&mut self) {
        self.host_unit_open = !self.host_unit_open;
        self.vram_unit_open = false;
    }

    /// [`Self::toggle_host_unit_list`] for the VRAM row.
    pub fn toggle_vram_unit_list(&mut self) {
        self.vram_unit_open = !self.vram_unit_open;
        self.host_unit_open = false;
    }

    /// Closes whichever unit list is open; the key that does it is not the
    /// one that closes Settings.
    pub fn close_unit_lists(&mut self) {
        self.host_unit_open = false;
        self.vram_unit_open = false;
    }

    /// Whether a cap row's unit list is open.
    pub fn unit_list_open(&self) -> bool {
        self.host_unit_open || self.vram_unit_open
    }

    /// Stores the host cap a confirmed `number` in `unit` makes. A number at
    /// or above the host budget is no cap; one above it also sets the line
    /// naming the budget. A number that is not a cap marks the row invalid.
    fn commit_host_cap(&mut self, number: &str, unit: CapUnit) {
        self.host_notes = CapNotes::default();
        let fitted = performance_settings::fit_cap(number, unit, Some(job::host_budget().bytes()));
        match fitted {
            Ok(fitted) => {
                self.set_host_memory_cap(fitted.cap.as_ref().map_or("", |cap| &cap.text));
                self.host_notes.limit = fitted.limit;
            }
            Err(_) => self.set_host_memory_cap(&format!("{}{}", number.trim(), unit.label())),
        }
    }

    /// [`Self::commit_host_cap`] for the VRAM cap, whose maximum is the
    /// probed device budget once a run has probed it.
    fn commit_vram_cap(&mut self, number: &str, unit: CapUnit) {
        self.vram_notes = CapNotes::default();
        let fitted = performance_settings::fit_cap(number, unit, device_state().maximum());
        match fitted {
            Ok(fitted) => {
                self.set_vram_cap(fitted.cap.as_ref().map_or("", |cap| &cap.text));
                self.vram_notes.limit = fitted.limit;
                if number.trim().is_empty() {
                    self.vram_notes.unit = Some(unit);
                }
            }
            Err(_) => self.set_vram_cap(&format!("{}{}", number.trim(), unit.label())),
        }
    }

    /// Applies the host-memory cap text to the next run and saves it. Empty
    /// means no cap; text that does not parse as a size leaves the stored cap
    /// and marks the row invalid.
    pub fn set_host_memory_cap(&mut self, text: &str) {
        match performance_settings::parse_cap(text) {
            Ok(cap) => {
                self.performance.max_host_memory = cap;
                self.host_notes.rejected = None;
                self.save_performance();
                self.refresh_source_previews();
                self.reopen_frame_sets();
            }
            Err(_) => self.host_notes.rejected = Some(text.to_string()),
        }
    }

    /// [`Self::set_host_memory_cap`] for the VRAM cap. Once the session's
    /// device budget has settled an edit is saved but applies only from the
    /// next launch, and the view says so.
    pub fn set_vram_cap(&mut self, text: &str) {
        match performance_settings::parse_cap(text) {
            Ok(cap) => {
                self.performance.max_vram = cap;
                self.vram_notes.rejected = None;
                self.vram_pending |= focusforge_gpu::harness::vram_cap_settled();
                self.save_performance();
            }
            Err(_) => self.vram_notes.rejected = Some(text.to_string()),
        }
    }

    /// The host-memory cap field's cursor moved to `cursor_x`, measured from
    /// the entry's own unscrolled left edge; `viewport_width` is the field's
    /// visible text width. Scrolls the entry by the least amount that keeps
    /// the cursor in view; [`Self::performance_view`] reports the offset.
    pub fn host_memory_cap_cursor_moved(&mut self, cursor_x: f32, viewport_width: f32) {
        self.host_cap_scroll_x =
            clamp_field_scroll(cursor_x, self.host_cap_scroll_x, viewport_width);
    }

    /// [`Self::host_memory_cap_cursor_moved`] for the VRAM cap field.
    pub fn vram_cap_cursor_moved(&mut self, cursor_x: f32, viewport_width: f32) {
        self.vram_cap_scroll_x =
            clamp_field_scroll(cursor_x, self.vram_cap_scroll_x, viewport_width);
    }

    /// Installs the settings loaded at startup.
    pub fn install_performance(&mut self, settings: PerformanceSettings) {
        self.performance = settings;
    }

    /// Installs the `[editor]` settings loaded at startup. `size` is kept as
    /// saved: the active image's ceiling clamps it only where it is read.
    pub fn install_editor(&mut self, settings: EditorSettings) {
        for id in FunctionId::ALL {
            let Some(values) = settings.functions.get(&id.to_string()) else {
                continue;
            };
            for (setting, value) in values {
                self.set_function_value(id, setting, value);
            }
        }
    }

    pub fn install_appearance(&mut self, settings: AppearanceSettings) {
        self.appearance = settings;
        self.appearance_save_error = None;
    }

    /// Installs the `[updates]` settings loaded at startup.
    pub fn install_updates(&mut self, settings: UpdateSettings) {
        self.updates = settings;
        self.updates_save_error = None;
    }

    pub fn update_settings(&self) -> &UpdateSettings {
        &self.updates
    }

    /// Stores the switch for this session and writes `[updates]`.
    pub fn set_update_check_on_start(&mut self, on: bool) {
        self.updates.check_on_start = on;
        self.save_updates();
    }

    /// Skips the newer version Check now shows; does nothing without one.
    pub fn skip_update_version(&mut self) {
        let UpdateStatus::Newer { version, .. } = &self.update_status else {
            return;
        };
        self.updates.skipped_version = Some(version.clone());
        self.save_updates();
    }

    fn save_updates(&mut self) {
        self.updates_save_error = self
            .state
            .config_dir
            .as_deref()
            .and_then(|dir| update_settings::save(dir, &self.updates).err())
            .map(|error| error.to_string());
    }

    /// Follows the link of the newer version Check now shows.
    pub fn open_update_page(&self) {
        if let UpdateStatus::Newer { url, .. } = &self.update_status
            && let Some(opener) = &self.url_opener
        {
            opener(url);
        }
    }

    /// What the About tab's update controls show.
    pub fn update_controls_view(&self) -> UpdateControlsView {
        let checking = self.update_status == UpdateStatus::Checking;
        let (status, status_tone) = match &self.update_status {
            UpdateStatus::Checking => ("Checking for updates…", StorageTone::None),
            UpdateStatus::UpToDate => ("FocusForge is up to date.", StorageTone::Success),
            _ => ("", StorageTone::None),
        };
        let newer_version = match &self.update_status {
            UpdateStatus::Newer { version, .. } => version.clone(),
            _ => String::new(),
        };
        let parse = job::parse_version;
        let skipped = !newer_version.is_empty()
            && self
                .updates
                .skipped_version
                .as_deref()
                .and_then(|skipped| parse(skipped).ok())
                .zip(parse(&newer_version).ok())
                .is_some_and(|(skipped, newer)| skipped.cmp_precedence(&newer).is_eq());
        let result_text = match (newer_version.as_str(), skipped) {
            ("", _) => String::new(),
            (version, false) => format!("FocusForge {version} is available."),
            (version, true) => format!("FocusForge {version} is available (skipped)."),
        };
        let failure = match &self.update_status {
            UpdateStatus::Failed(reason) => format!("Couldn't check for updates: {reason}"),
            _ => String::new(),
        };
        UpdateControlsView {
            check_on_start: self.updates.check_on_start,
            check_enabled: !checking,
            checking,
            status: status.to_owned(),
            status_tone,
            result_visible: !result_text.is_empty() || !failure.is_empty(),
            skip_enabled: !newer_version.is_empty() && !skipped,
            result_text,
            skipped,
            failure,
            save_error: self.updates_save_error.clone().unwrap_or_default(),
        }
    }

    pub fn source_presentation(&self) -> SourcePresentation {
        self.appearance.presentation
    }

    pub fn appearance_save_error(&self) -> Option<&str> {
        self.appearance_save_error.as_deref()
    }

    pub fn set_source_presentation(&mut self, presentation: SourcePresentation) {
        self.appearance.presentation = presentation;
        // A row's pixel geometry changes with its presentation.  A drag is
        // only meaningful in the geometry in which it began.
        self.cancel_frame_drag();
        self.set_images_scroll(self.state.images_scroll_y, None);
        self.keep_selected_image_visible();
        self.save_appearance();
        self.refresh_source_previews();
        self.emit(ShellEvent::ImagesChanged);
    }

    /// Whether the next run shows the sharpness heatmap.
    pub fn sharpness_heatmap(&self) -> bool {
        self.appearance.sharpness_heatmap
    }

    /// The previews a run asks for: the aligned frames and the growing
    /// composite always, the sharpness heat while the setting is on.
    fn preview_kinds(&self) -> job::PreviewKinds {
        job::PreviewKinds {
            aligned_frame: true,
            composite: true,
            heat: self.appearance.sharpness_heatmap,
        }
    }

    /// Takes effect from the next run on.
    pub fn set_sharpness_heatmap(&mut self, on: bool) {
        self.appearance.sharpness_heatmap = on;
        self.save_appearance();
    }

    /// Whether transitions are instant.
    pub fn reduce_motion(&self) -> bool {
        self.appearance.reduce_motion
    }

    pub fn set_reduce_motion(&mut self, on: bool) {
        self.appearance.reduce_motion = on;
        self.save_appearance();
    }

    fn save_appearance(&mut self) {
        self.appearance_save_error = self
            .state
            .config_dir
            .as_deref()
            .and_then(|dir| appearance_settings::save(dir, self.appearance).err())
            .map(|error| error.to_string());
    }

    /// Saves `performance` when a config directory is installed; a failed
    /// save is logged, never an error.
    fn save_performance(&self) {
        if let Some(dir) = &self.state.config_dir
            && let Err(e) = performance_settings::save(dir, &self.performance)
        {
            tracing::warn!(error = %e, "the performance settings could not be saved");
        }
    }

    /// Saves the brush settings when a config directory is installed; a
    /// failed save is logged, never an error.
    fn save_editor(&self) {
        let settings = EditorSettings {
            functions: [(
                FunctionId::BRUSH.to_string(),
                self.function_values(FunctionId::BRUSH),
            )]
            .into(),
        };
        if let Some(dir) = &self.state.config_dir
            && let Err(e) = editor_settings::save(dir, &settings)
        {
            tracing::warn!(error = %e, "the editor settings could not be saved");
        }
    }

    /// Saves the pinned functions when a config directory is installed; a
    /// failed save is logged, never an error.
    fn save_function_pins(&self) {
        if let Some(dir) = &self.state.config_dir
            && let Err(e) = function_bar_settings::save(dir, &self.state.function_bar.pinned)
        {
            tracing::warn!(error = %e, "the pinned functions could not be saved");
        }
    }

    /// What the Performance tab shows. Reads settled state only: the device
    /// budget is `NotProbed` until a run has brought the backend up, and
    /// building the view never opens an adapter.
    pub fn performance_view(&self) -> performance_settings::PerformanceView {
        let backend_line = self
            .fusion_backend()
            .or_else(|| self.last_backend_line.clone());
        let mut view = performance_settings::view(
            &self.performance,
            &self.host_notes,
            &self.vram_notes,
            job::host_budget().bytes(),
            device_state(),
            backend_line.as_deref(),
            self.vram_pending,
        );
        view.host_cap.scroll_offset = self.host_cap_scroll_x;
        view.vram_cap.scroll_offset = self.vram_cap_scroll_x;
        view.host_cap.unit_open = self.host_unit_open;
        view.vram_cap.unit_open = self.vram_unit_open;
        view
    }

    /// What the Storage tab shows: the four locations, whether the clear can
    /// run, and the refusal while a run is live or else the newest result.
    pub fn storage_view(&self) -> StorageView {
        let home = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
        let mut view = storage_view(
            self.state.config_dir.as_deref(),
            self.state.diagnostics.data_dir.as_deref(),
            &self.scratch_root(),
            home.as_deref(),
        );
        if self.any_job_running() {
            view.clear_enabled = false;
            view.status = STORAGE_REFUSAL.to_string();
            view.status_tone = StorageTone::Warning;
        } else if let Some((status, tone)) = &self.storage_result {
            view.status.clone_from(status);
            view.status_tone = *tone;
        }
        view
    }

    /// Opens the folder of the Storage row `row` (`settings-file`, `logs`,
    /// `crashes` or `scratch`) in the file manager; for the settings file,
    /// the folder that holds it. A folder that does not exist opens nothing.
    pub fn open_storage_folder(&self, row: &str) {
        let data_dir = self.state.diagnostics.data_dir.as_deref();
        let folder = match row {
            "settings-file" => self.state.config_dir.clone(),
            "logs" => data_dir.map(focusforge_diagnostics::log_dir),
            "crashes" => data_dir.map(focusforge_diagnostics::crash_dir),
            "scratch" => Some(self.scratch_root()),
            _ => None,
        };
        if let (Some(folder), Some(opener)) = (folder, &self.folder_opener)
            && folder.is_dir()
        {
            opener(&folder);
        }
    }

    /// Empties the stage cache and keeps the outcome for [`Self::storage_view`].
    /// Does nothing while any run is live: a background tab's run reads and
    /// writes the same cache.
    pub fn clear_stage_cache(&mut self) {
        if self.any_job_running() {
            return;
        }
        self.storage_result = Some(match job::clear_stage_cache(&self.scratch_root()) {
            Ok(_) => ("Cache cleared.".to_string(), StorageTone::Success),
            Err(err) => {
                tracing::warn!(error = %err, "the stage cache could not be cleared");
                let cause = match &err {
                    job::StageCacheError::Io { source, .. } => source.to_string(),
                    job::StageCacheError::Json { source, .. } => source.to_string(),
                };
                (
                    format!("Couldn't clear the cache: {}.", plain_cause(&cause)),
                    StorageTone::Failure,
                )
            }
        });
    }

    /// The live run's own [`job::resolve_backend`] account, `None` before it
    /// has resolved or once the run has settled ([`Self::settle_job`] clears
    /// the observer).
    pub fn fusion_backend(&self) -> Option<String> {
        self.job.observer.as_ref().and_then(|o| o.backend_line())
    }

    /// Refuses a run whose recorded frame is no longer on disk, naming it
    /// in the message -- shared by [`Self::start_fuse`] and the queue
    /// promotion [`Self::settle_job`] runs. Every tab holding that frame
    /// shows it unresolved from then on. A saved tab `id` offers to locate
    /// its frames; a never-saved tab has no recorded hashes to check a folder
    /// against, so it offers only `Close`.
    fn refuse_missing_frame(&mut self, id: u64, missing: &Path) {
        let saved = self
            .tab_index(id)
            .and_then(|index| self.state.projects.get(index))
            .is_some_and(|tab| matches!(tab.project, GuiProject::Opened(_)));
        self.refuse_message(
            "Frame missing",
            if saved {
                RefusalAction::LocateTab(id)
            } else {
                RefusalAction::Close
            },
            format!(
                "{} is missing. Put it back to fuse again.",
                missing.file_name().map_or_else(
                    || missing.display().to_string(),
                    |name| name.to_string_lossy().into_owned()
                )
            ),
        );
        for tab in &mut self.state.projects {
            if let Some(meta) = tab.meta.get_mut(missing) {
                meta.unresolved = true;
            }
        }
        self.emit(ShellEvent::ImagesChanged);
    }

    /// Whether tab `id` holds the live run or a place in the queue.
    fn holds_run_slot(&self, id: u64) -> bool {
        self.any_job_running() && (self.job.tab_id == Some(id) || self.job.queue.contains(&id))
    }

    /// Raises the fuse question when a press of `entry` on tab `index` would
    /// start or queue a run over a modified live. `true` when the press is
    /// handled -- asked, or swallowed while another question is open -- and
    /// nothing may start.
    fn ask_before_fuse(&mut self, index: usize, entry: FuseEntry) -> bool {
        let Some(tab) = self.state.projects.get(index) else {
            return false;
        };
        if !tab.live_modified() || self.holds_run_slot(tab.id) {
            return false;
        }
        if !self.modal_open() {
            self.state.pending_fuse = Some((tab.id, entry));
            self.emit(ShellEvent::ProjectsChanged);
        }
        true
    }

    /// If a fuse or a capture runs, enqueues tab `id` unless it already holds
    /// the live run or a queue slot -- the shared tail of [`Self::start_fuse`]
    /// and [`Self::retry_fuse`]. `None` when no run is live, so the caller
    /// falls through to starting immediately.
    fn try_enqueue(&mut self, id: u64) -> Option<bool> {
        if !self.any_job_running() {
            return None;
        }
        if self.holds_run_slot(id) {
            return Some(false);
        }
        self.job.queue.push_back(id);
        self.cancel_frame_drag();
        self.renumber_queue();
        self.emit(ShellEvent::JobChanged);
        self.leave_editor_if_unfit();
        Some(true)
    }

    /// Starts a fuse run on the active tab, off the UI thread -- refuses
    /// while the tab carries a settings violation or a recorded frame is
    /// missing, checked before anything else so an invalid tab is never
    /// queued. A completed run adds a held checkpoint to the tab and writes
    /// no project. While another run is live, a valid press enqueues
    /// the tab instead. A tab whose live holds ops raises
    /// [`Self::pending_fuse_copy`] instead and returns `false`; its answers
    /// start the run. Returns whether a run started or was enqueued.
    pub fn start_fuse(&mut self) -> bool {
        match self.state.active {
            Some(active) => self.start_fuse_at(active, false),
            None => false,
        }
    }

    /// [`Self::start_fuse`] on tab `index`; `confirmed` skips the question
    /// about unsaved ops.
    fn start_fuse_at(&mut self, index: usize, confirmed: bool) -> bool {
        let Some(tab) = self.state.projects.get(index) else {
            return false;
        };
        if !tab.errors.is_empty()
            || settings_panel::has_stored_violation(
                &tab.fuse_id,
                &tab.fuse_values,
                &tab.align_id,
                &tab.align_values,
                tab.ctx.as_ref(),
            )
        {
            return false;
        }
        let id = tab.id;
        let frames = tab.included_frames();
        if let Some(missing) = frames.iter().find(|path| !path.is_file()) {
            self.refuse_missing_frame(id, missing);
            return false;
        }
        if !confirmed && self.ask_before_fuse(index, FuseEntry::Fuse) {
            return false;
        }
        if let Some(enqueued) = self.try_enqueue(id) {
            return enqueued;
        }
        let Some(request) = self.job_request_for(index) else {
            return false;
        };
        self.run_request(index, request)
    }

    /// Pauses a running job, or resumes a paused one -- a no-op while the
    /// active tab is not the one actually running, or that run is
    /// cancelling, failed, idle or fused.
    pub fn pause_or_resume(&mut self) {
        let Some(control) = self.job.control.clone() else {
            return;
        };
        let running = self.running_tab();
        if running.is_none() || running != self.state.active {
            return;
        }
        let Some(tab) = running.and_then(|i| self.state.projects.get_mut(i)) else {
            return;
        };
        match tab.run {
            job::RunState::Running => {
                control.pause();
                tab.run = job::RunState::Paused;
            }
            job::RunState::Paused => {
                control.clear();
                if let Some(observer) = &self.job.observer {
                    observer.resume();
                }
                tab.run = job::RunState::Running;
            }
            _ => return,
        }
        self.emit(ShellEvent::JobChanged);
    }

    /// Requests a cancel, or leaves the queue. A queued active tab is
    /// removed from the queue and returned to `Idle`, never touching the
    /// live run's control. Otherwise the cancel lands at the next frame
    /// boundary during alignment, or the next tile during fusion, showing
    /// `Cancelling` until then. A no-op unless the active tab is queued or
    /// is the one actually running.
    pub fn cancel_fuse(&mut self) {
        if let Some(id) = self.state.active().map(|tab| tab.id)
            && let Some(pos) = self.job.queue.iter().position(|&queued| queued == id)
        {
            self.job.queue.remove(pos);
            if let Some(tab) = self.state.active_mut() {
                tab.run = job::RunState::Idle;
            }
            self.renumber_queue();
            self.emit(ShellEvent::JobChanged);
            return;
        }
        let Some(control) = self.job.control.clone() else {
            return;
        };
        let running = self.running_tab();
        if running.is_none() || running != self.state.active {
            return;
        }
        let Some(tab) = running.and_then(|i| self.state.projects.get_mut(i)) else {
            return;
        };
        control.cancel();
        if let Some(observer) = &self.job.observer {
            observer.resume();
        }
        tab.run = job::RunState::Cancelling;
        self.emit(ShellEvent::JobChanged);
    }

    /// Starts the same work again, from the request the active tab's own
    /// failed run stored -- controller-level only: the engine itself carries
    /// no notion of retry. Enqueues behind another live run rather than
    /// refusing, same as [`Self::start_fuse`]; the stored request is reused
    /// unchanged, since a failed run's own request was valid enough to have
    /// started once. A tab whose live holds ops raises
    /// [`Self::pending_fuse_copy`] instead and returns `false`.
    pub fn retry_fuse(&mut self) -> bool {
        match self.state.active {
            Some(active) => self.retry_fuse_at(active, false),
            None => false,
        }
    }

    /// [`Self::retry_fuse`] on tab `index`; `confirmed` skips the question
    /// about unsaved ops.
    fn retry_fuse_at(&mut self, index: usize, confirmed: bool) -> bool {
        let Some(tab) = self.state.projects.get(index) else {
            return false;
        };
        let Some(request) = tab.request.clone() else {
            return false;
        };
        let id = tab.id;
        if !confirmed && self.ask_before_fuse(index, FuseEntry::Retry) {
            return false;
        }
        if let Some(enqueued) = self.try_enqueue(id) {
            return enqueued;
        }
        self.run_request(index, request)
    }

    /// Starts `request` on tab `tab_index`, off the UI thread, discarding a
    /// run the tab still has parked. Refuses with a message, leaving the tab
    /// as it was, when an algorithm id does not resolve. Returns whether the
    /// run started.
    fn run_request(&mut self, tab_index: usize, request: job::JobRequest) -> bool {
        let algorithms = match job::resolve_request(&request) {
            Ok(algorithms) => algorithms,
            Err(message) => {
                self.refuse_message("Can't start fusing", RefusalAction::Close, message);
                return false;
            }
        };
        self.release_off_window_thumbnails();
        let retained_preview_bytes = self
            .preview_cache_bytes
            .saturating_add(self.published_preview_bytes.load(Ordering::Acquire));
        let processing_budget = job::host_budget()
            .capped_to(request.max_host_memory)
            .bytes()
            .saturating_sub(retained_preview_bytes);
        if processing_budget == 0 {
            self.refuse_message(
                "Can't start fusing",
                RefusalAction::Close,
                "The image previews use all free memory. Close or change them, then try again."
                    .to_string(),
            );
            return false;
        }
        self.cancel_frame_drag();
        let control = job::JobControl::new();
        self.runs_started += 1;
        if let Some((run, floor)) = self.slow_run
            && run == self.runs_started
        {
            control.set_min_running(floor);
        }
        if let Some(units) = self.fuse_hold_for_test {
            control.set_unit_limit(units);
        }
        self.landing = None;
        let observer = Arc::new(job::GuiObserver::with_previews(
            self.preview_kinds(),
            self.heat_ramp,
        ));
        if let Some(hold) = &self.align_hold_for_test {
            observer.set_align_hold(Arc::clone(hold));
        }
        self.job.control = Some(Arc::clone(&control));
        self.opening = None;
        self.apply_analytics_priority();
        self.refresh_result_previews();
        self.job.observer = Some(Arc::clone(&observer));
        self.job.frames = request.frames.clone();
        self.job.tab_id = self.state.projects.get(tab_index).map(|tab| tab.id);
        if let Some(tab) = self.state.projects.get_mut(tab_index) {
            // The new run holds into the same directory the parked one uses.
            if let Some(parked) = tab.parked.take() {
                remove_held(std::slice::from_ref(&parked.held));
            }
        }
        let mut worker_request = request.clone();
        worker_request.max_host_memory = Some(processing_budget);
        self.toolbar_preview = None;
        let preview_barrier = self.previews.as_ref().map(PreviewWorker::quiesce);
        self.job.handle = Some(job::spawn_after(
            worker_request,
            algorithms,
            control,
            observer,
            move || {
                if let Some(barrier) = preview_barrier {
                    barrier.wait();
                }
            },
        ));
        if let Some(tab) = self.state.projects.get_mut(tab_index) {
            tab.run = job::RunState::Running;
            tab.request = Some(request);
        }
        self.emit(ShellEvent::JobChanged);
        self.leave_editor_if_unfit();
        true
    }

    /// The active tab's own failed run message, `None` outside
    /// [`job::RunState::Failed`].
    pub fn job_failure_message(&self) -> Option<&str> {
        match self.state.active().map(|tab| &tab.run) {
            Some(job::RunState::Failed(message)) => Some(message.as_str()),
            _ => None,
        }
    }

    /// Every retained notification since the window opened, oldest first,
    /// kept after its toast has closed.
    pub fn notifications(&self) -> &[Notification] {
        self.notifications.records()
    }

    /// How many retained notifications are unread.
    pub fn unread_notifications(&self) -> usize {
        self.notifications.unread()
    }

    /// The toast on screen, if any.
    pub fn visible_toast(&self) -> Option<&Notification> {
        self.notifications.visible()
    }

    /// When the visible toast closes; `None` with no toast or while paused.
    pub fn toast_deadline(&self) -> Option<Instant> {
        self.notifications.deadline()
    }

    /// The records published so far, the visible toast and its deadline: a
    /// toast or notification view built for one key holds until it changes.
    pub fn toast_key(&self) -> (u64, Option<u64>, Option<Instant>) {
        (
            self.notifications.published(),
            self.notifications.visible().map(|n| n.id),
            self.notifications.deadline(),
        )
    }

    /// Closes the visible toast once its own deadline has passed.
    pub fn expire_toast(&mut self, now: Instant) {
        self.notifications.expire_due(now);
    }

    /// Freezes the visible toast's countdown while `held`, restarts it with
    /// the time it had left once released.
    pub fn hold_toast(&mut self, held: bool) {
        let Some(id) = self.notifications.visible().map(|n| n.id) else {
            return;
        };
        let now = Instant::now();
        if held {
            self.notifications.pause(id, now);
        } else {
            self.notifications.resume(id, now);
        }
    }

    /// Closes the visible toast ahead of its deadline.
    pub fn dismiss_visible_toast(&mut self) {
        if let Some(id) = self.notifications.visible().map(|n| n.id) {
            self.notifications.dismiss(id, Instant::now());
        }
    }

    pub fn notification_center_open(&self) -> bool {
        self.notifications.center_open()
    }

    /// Opens the notification center, closing the Projects overview in the
    /// same call, and marks every record read.
    pub fn open_center(&mut self) {
        self.close_projects_overlay();
        self.close_calculator();
        self.close_analytics();
        self.notifications.open_center();
    }

    pub fn close_center(&mut self) {
        self.notifications.close_center();
    }

    /// Opens the center on record `id`, selected and expanded, closing the
    /// Projects overview as [`open_center`](Self::open_center) does.
    pub fn open_center_at(&mut self, id: u64) {
        self.close_projects_overlay();
        self.close_calculator();
        self.close_analytics();
        self.notifications.open_center_at(id);
    }

    /// Follows a toast's link: a record with a download page hands it to the
    /// URL opener and closes the toast; any other record opens the center on
    /// it.
    pub fn activate_toast(&mut self, id: u64) {
        let Some(url) = self.notifications.get(id).and_then(|n| n.url.clone()) else {
            self.open_center_at(id);
            return;
        };
        if let Some(opener) = &self.url_opener {
            opener(&url);
        }
        self.notifications.dismiss(id, Instant::now());
    }

    /// Selects record `id` and shows its full message.
    pub fn select_notification(&mut self, id: u64) {
        if self.notifications.get(id).is_some() {
            self.notifications.select(id);
            self.notifications.toggle_expanded();
        }
    }

    /// Moves the center's selection `delta` rows down the list, newest first.
    pub fn move_notification_selection(&mut self, delta: isize) {
        self.notifications.move_selection(delta);
    }

    pub fn toggle_notification_expanded(&mut self) {
        self.notifications.toggle_expanded();
    }

    /// The center's selected record and whether it shows its full message.
    pub fn notification_selection(&self) -> (Option<u64>, bool) {
        (self.notifications.selected(), self.notifications.expanded())
    }

    /// Closes the center when it is open, opens it (as
    /// [`open_center`](Self::open_center) does) otherwise.
    pub fn toggle_center(&mut self) {
        if self.notifications.center_open() {
            self.close_center();
        } else {
            self.open_center();
        }
    }

    /// Records whether the app window `window` has focus.
    pub fn set_window_focused(&mut self, window: u64, focused: bool) {
        self.notifications.set_window_focused(window, focused);
        if focused {
            self.refresh_capture_folder();
        }
    }

    /// The native banners due since the last call, each record once.
    pub fn take_native_notifications(&mut self) -> Vec<Banner> {
        self.notifications.take_native()
    }

    /// Stamps `record` with the local time and appends it, returning its id.
    fn publish_notification(&mut self, mut record: Notification) -> u64 {
        record.at = local_now();
        self.notifications.publish(record, Instant::now())
    }

    /// Names the project of tab `index` on `record`.
    fn fill_project(&self, record: &mut Notification, index: Option<usize>) {
        if let Some(tab) = index.and_then(|i| self.state.projects.get(i)) {
            record.project_title = Some(tab.title.clone());
            record.project_path = Some(project_identity_path(&tab.project));
        }
    }

    fn fill_active_project(&self, record: &mut Notification) {
        self.fill_project(record, self.state.active);
    }

    /// One info record for an open that skipped subfolders; its message
    /// names every folder.
    fn publish_skipped(&mut self, skipped: &[PathBuf]) {
        if skipped.is_empty() {
            return;
        }
        let count = format!(
            "{} subfolder{} skipped",
            skipped.len(),
            if skipped.len() == 1 { "" } else { "s" }
        );
        let names: Vec<String> = skipped
            .iter()
            .map(|p| {
                p.file_name().map_or_else(
                    || p.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                )
            })
            .collect();
        let message = format!("{count}: {}", names.join(", "));
        self.publish_notification(Notification::new(
            Kind::Info,
            Source::Import,
            "Some images were skipped",
            message,
        ));
    }

    /// The toolbar/bottom-bar surfaces' current view of the active tab's
    /// run, empty rather than another tab's numbers with no active tab or
    /// with the active tab not the one actually running.
    pub fn job_view(&self) -> JobView {
        self.job_view_with(self.active_progress())
    }

    /// [`Self::job_view`], built only when the active tab's run, its
    /// progress, the fuse control, the toolbar preview or the Live stack tab's
    /// view differ from what the last call built from; `None` when none did.
    pub fn job_view_if_changed(&mut self) -> Option<JobView> {
        let progress = self.active_progress();
        let fuse_enabled = self.fuse_enabled();
        let live = self.state.live_stack_selected.then(|| self.live_job_view());
        let run = self.state.active().map(|tab| &tab.run);
        let unchanged = self.job_view_key.as_ref().is_some_and(|key| {
            key.run.as_ref() == run
                && key.progress == progress
                && key.fuse_enabled == fuse_enabled
                && key.preview == self.toolbar_preview
                && key.live == live
        });
        if unchanged {
            return None;
        }
        self.job_view_key = Some(JobViewKey {
            run: run.cloned(),
            progress,
            fuse_enabled,
            preview: self.toolbar_preview.clone(),
            live,
        });
        Some(self.job_view_with(progress))
    }

    /// The active tab's progress snapshot while its run is the live one.
    fn active_progress(&self) -> Option<job::JobProgress> {
        if self.state.active != self.running_tab() {
            return None;
        }
        let _read = measurement_scope("gui_job_progress_read");
        self.job.observer.as_ref().and_then(|o| o.last_progress())
    }

    fn job_view_with(&self, progress: Option<job::JobProgress>) -> JobView {
        if let Some(preview) = &self.toolbar_preview {
            return JobView {
                fuse_enabled: self.fuse_enabled(),
                ..preview.clone()
            };
        }
        if self.state.live_stack_selected {
            return self.live_job_view();
        }
        let run = self
            .state
            .active()
            .map(|tab| tab.run.clone())
            .unwrap_or_default();
        JobView {
            toolbar_run_state: job::toolbar_run_state(&run).to_string(),
            stage_word: job::stage_word(&run, progress.as_ref()),
            step_text: job::progress_text(&run, progress.as_ref()),
            bar_tone: job::bar_tone(&run).to_string(),
            fraction: job::bar_fraction(progress.as_ref()),
            fuse_enabled: self.fuse_enabled(),
            state: run,
            capture_error: String::new(),
            resume_reason: String::new(),
        }
    }

    /// The Live stack tab's toolbar state and lines and its bottom bar's stage
    /// word, shot count and progress, all of the capture run.
    fn live_job_view(&self) -> JobView {
        let capture = self.capture_view();
        JobView {
            toolbar_run_state: capture.toolbar.to_string(),
            stage_word: capture.stage_word.to_string(),
            step_text: capture.shot,
            bar_tone: capture.bar_tone.to_string(),
            fraction: capture.fraction,
            fuse_enabled: false,
            state: job::RunState::default(),
            capture_error: capture.error,
            resume_reason: capture.resume_reason,
        }
    }

    /// What a run that just landed leaves in the pane at `now`, while the
    /// active tab is the run's.
    fn landing_view(&self, now: Instant) -> Option<job::StageView> {
        self.landing
            .as_ref()
            .filter(|_| self.on_landing_tab())?
            .view(now)
    }

    fn on_landing_tab(&self) -> bool {
        let tab_id = self.landing.as_ref().map(|landing| landing.tab_id);
        self.state.active().map(|tab| tab.id) == tab_id
    }

    /// Records that the Composite pane shows the active tab's landed
    /// composite at `now`, so the mosaic standing in for it can fade out.
    /// While the tab's run waits on Keep or Discard the mosaic stays, however
    /// the pane redraws.
    pub fn composite_drawn(&mut self, now: Instant) {
        let parked = self.state.active().is_some_and(|tab| tab.parked.is_some());
        if !parked
            && self.on_landing_tab()
            && let Some(landing) = self.landing.as_mut()
        {
            landing.drawn.get_or_insert(now);
        }
    }

    /// Whether a landed run still has something to show or take away at
    /// `now`, dropping it once its composite is drawn (or its tab left) and
    /// its fades have run; the poll timer runs until this is false.
    pub fn inset_pending(&mut self, now: Instant) -> bool {
        let on_tab = self.on_landing_tab();
        if self
            .landing
            .as_ref()
            .is_some_and(|landing| landing.finished(now, on_tab))
        {
            self.landing = None;
        }
        self.landing.is_some()
    }

    /// The colours the stage view paints sharpness with, from the next run on.
    pub fn set_heat_ramp(&mut self, ramp: job::HeatRamp) {
        self.heat_ramp = ramp;
    }

    /// What the Composite pane shows for the active tab's live run, `None`
    /// when no run is live on it or the composite it already has stays.
    pub fn stage_view(&self, now: Instant) -> Option<job::StageView> {
        let Some(observer) = self.job.observer.as_ref() else {
            return self.landing_view(now);
        };
        if self.state.active != self.running_tab() {
            return None;
        }
        let has_composite = self.composite_ready();
        let mut view =
            observer.stage_view(observer.last_progress().as_ref(), has_composite, now)?;
        // A refusal's own lines fill the pane; a card would draw over them.
        if matches!(view, job::StageView::Placeholder { .. })
            && !self.composite_message_lines().is_empty()
        {
            return None;
        }
        if let job::StageView::Picture(image) = &mut view {
            if has_composite {
                image.extent.x = 0;
                image.extent.y = 0;
            }
            image.label = match image.frame {
                Some(frame) => {
                    let name = self
                        .job
                        .frames
                        .get(frame)
                        .and_then(|path| path.file_name())
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    format!("Aligned · {name}")
                }
                None => "Composite".to_string(),
            };
        }
        Some(view)
    }

    /// Holds a literal transport view -- `state` is one of `idle`, `running`,
    /// `paused`, `cancelling` or `failed` -- that [`Self::job_view`] returns
    /// until the next run starts; `fuse_enabled` still follows the active
    /// tab. An unknown `state` gets the idle numbers and labels but keeps
    /// its own string as `toolbar_run_state`, so callers validate first.
    pub fn set_toolbar_preview(&mut self, state: &str) {
        let (run, stage_word, step_text, fraction, tone) = match state {
            "running" => (
                job::RunState::Running,
                "Aligning",
                "42 of 61",
                0.62,
                "running",
            ),
            "paused" => (job::RunState::Paused, "Paused", "", 0.62, "held"),
            "cancelling" => (job::RunState::Cancelling, "Cancelling", "", 0.0, "held"),
            "failed" => (
                job::RunState::Failed(String::new()),
                "Failed",
                "",
                0.28,
                "failed",
            ),
            _ => (job::RunState::Idle, "", "", 0.0, "held"),
        };
        self.toolbar_preview = Some(JobView {
            state: run,
            toolbar_run_state: state.to_string(),
            stage_word: stage_word.to_string(),
            step_text: step_text.to_string(),
            bar_tone: tone.to_string(),
            fraction,
            fuse_enabled: self.fuse_enabled(),
            capture_error: String::new(),
            resume_reason: String::new(),
        });
    }

    /// Whether the active tab's fuse control is enabled: a real project tab
    /// holding two or more frames -- `false` with `"+"` selected, with no
    /// tab, or below two frames, `Unsaved` or `Opened` alike.
    pub fn fuse_enabled(&self) -> bool {
        self.state
            .active()
            .is_some_and(|tab| entry::tab_frame_count(&tab.project) >= 2)
    }

    /// The active tab's checkpoint count -- real, incrementing on every
    /// successful run, `None` while no tab is active.
    pub fn checkpoint_count(&self) -> Option<usize> {
        self.state.active().map(ProjectTab::checkpoint_count)
    }

    /// The checkpoints panel's own empty-state line, shown in place of the
    /// row list while no tab is active or it holds no checkpoint yet.
    pub fn checkpoint_panel_line(&self) -> String {
        "None yet — fuse a stack".to_string()
    }

    /// Whether the active tab has a composite to show: at least one
    /// checkpoint. `false` while no tab is active.
    pub fn composite_ready(&self) -> bool {
        self.checkpoint_count().is_some_and(|count| count > 0)
    }

    /// Joins the worker thread if it has finished, moving the shell out of
    /// `Running`/`Cancelling` and, on completion, adding the run's held
    /// checkpoint to its tab. Returns the held composite and Z-Map paths for
    /// the bridge to feed the canvas; `None` while still running or on any
    /// other outcome. Never blocks.
    pub fn settle_job(&mut self) -> Option<(PathBuf, PathBuf)> {
        let handle = self.job.handle.take()?;
        // A run finished on the tab being saved commits once the save settles.
        let saving = self.job.tab_id.is_some_and(|id| self.is_saving(id));
        if saving || !handle.is_finished() {
            self.job.handle = Some(handle);
            return None;
        }
        // Read before the observer is cleared below: the phase this run was
        // on when it stopped is what a failure or cancellation card's own
        // stage line names.
        let progress = self.job.observer.as_ref().and_then(|o| o.last_progress());
        let phase = job::progress_phase(progress.as_ref());
        let run_notices = self
            .job
            .observer
            .as_ref()
            .map(|o| o.notices())
            .unwrap_or_default();
        let run_tab_id = self.job.tab_id;
        let tab_index = self.job.tab_id.take().and_then(|id| self.tab_index(id));
        let owner = tab_index.and_then(|i| self.state.projects.get(i));
        let was_cancelling = owner.is_some_and(|tab| tab.run == job::RunState::Cancelling);
        let observer = self.job.observer.take().unwrap_or_default();
        if let Some(line) = observer.backend_line() {
            self.last_backend_line = Some(line);
        }
        let run_frames = std::mem::take(&mut self.job.frames);
        let settled = job::settle(handle.join(), &run_frames, &observer);
        self.landing = Landing::after(run_tab_id, &settled.state, &observer, Instant::now());
        self.job.control = None;
        self.apply_analytics_priority();
        self.refresh_result_previews();
        // With the owning tab gone (closed mid-run), this writes nothing --
        // no tab gains a checkpoint, and no outcome lands on whichever tab
        // happens to be active now.
        if let Some(tab) = tab_index.and_then(|i| self.state.projects.get_mut(i)) {
            tab.run = settled.state.clone();
            if settled.alignment.is_some() {
                tab.alignment = settled.alignment.clone();
            }
        }
        if tab_index == self.state.active {
            // The run's own tab is the active one -- the canvas must reload
            // even though the owner already matches, since its newest
            // checkpoint just changed.
            self.state.canvas_dirty = true;
        }
        // Preparation finishes before any later failure, so every notice is
        // published, ahead of the failure itself.
        for (frame, text) in run_notices {
            let frame = frame
                .and_then(|i| run_frames.get(i))
                .map(|p| images::file_name(p));
            // The core text, with its numbers, reaches the log through the
            // observer; the record says what happened in plain words.
            let (title, text) = match &frame {
                Some(file) => (
                    "Brightness not fully matched",
                    format!(
                        "{file} could not be brought to the same brightness as the other frames."
                    ),
                ),
                None => ("Processing notice", text),
            };
            let mut record = Notification::new(Kind::Warning, Source::Run, title, text);
            record.frame = frame;
            self.fill_project(&mut record, tab_index);
            self.publish_notification(record);
        }

        match &settled.state {
            job::RunState::Failed(message) => {
                let operation = settled
                    .operation
                    .expect("settle() sets operation exactly when state is Failed");
                let copy = job::failure_copy(operation, phase, settled.failed_file.as_deref());
                let mut record = Notification::new(
                    Kind::Failure,
                    Source::Run,
                    copy.title,
                    format!("{}\n{message}", copy.lead),
                );
                self.fill_project(&mut record, tab_index);
                self.publish_notification(record);
                if let Some(tab) = tab_index.and_then(|i| self.state.projects.get_mut(i)) {
                    tab.failure = Some(TabFailure {
                        kind: FailureKind::Failed,
                        stage: copy.stage,
                        reason: message.clone(),
                    });
                }
            }
            job::RunState::Idle if was_cancelling => {
                if let Some(tab) = tab_index.and_then(|i| self.state.projects.get_mut(i)) {
                    tab.failure = Some(TabFailure {
                        kind: FailureKind::Cancelled,
                        stage: format!("STOPPED WHILE {}", phase.name().to_uppercase()),
                        reason: "Nothing was saved.".to_string(),
                    });
                }
            }
            _ => {}
        }

        let owner = tab_index.filter(|&i| i < self.state.projects.len());
        let planes = match (settled.held, owner) {
            (None, _) => None,
            (Some(held), None) => {
                remove_held(std::slice::from_ref(&held));
                None
            }
            (Some(held), Some(index)) if !settled.diverged.is_empty() => {
                let tab = &mut self.state.projects[index];
                tab.run = job::RunState::Idle;
                tab.parked = Some(ParkedRun {
                    held,
                    diverged: settled.diverged,
                });
                None
            }
            (Some(held), Some(index)) => Some(self.commit_held(index, held)),
        };
        self.promote_queue();
        planes
    }

    /// Starts the next queued fuse once the run slot is free, and refreshes
    /// what waited on it.
    fn promote_queue(&mut self) {
        // Promotes the queue head: an id that no longer resolves (its tab
        // closed) or whose recorded frames are no longer all on disk is
        // dropped and refused, and the next id in line is tried. A popped
        // tab is out of the queue either way, so its run leaves `Queued`
        // here and a promotion overwrites it with `Running` below.
        while let Some(id) = self.job.queue.pop_front() {
            let Some(index) = self.tab_index(id) else {
                continue;
            };
            if let Some(tab) = self.state.projects.get_mut(index) {
                tab.run = job::RunState::Idle;
            }
            let missing = self
                .state
                .projects
                .get(index)
                .and_then(|tab| tab.included_frames().into_iter().find(|p| !p.is_file()));
            if let Some(missing) = missing {
                self.refuse_missing_frame(id, &missing);
                continue;
            }
            let Some(request) = self.job_request_for(index) else {
                continue;
            };
            if self.run_request(index, request) {
                break;
            }
        }
        self.sync_analytics_to_active_tab();
        self.refresh_source_previews();
        self.renumber_queue();
        self.emit(ShellEvent::JobChanged);
    }

    /// Adds `held` to tab `index` as its newest checkpoint, re-seeding the
    /// frame list from the tab's own last request, and returns its composite
    /// and Z-Map paths for the canvas. Switches the shell into Editor mode
    /// when `index` is the tab currently in view.
    fn commit_held(&mut self, index: usize, held: job::HeldCheckpoint) -> (PathBuf, PathBuf) {
        let tab = &mut self.state.projects[index];
        let parent = tab.row_parent();
        if let Some(request) = &tab.request {
            tab.frames = request.frames.clone();
        }
        tab.excluded = vec![false; tab.frames.len()];
        tab.selected = images::first_included(&tab.excluded);
        tab.frame_sort = None;
        tab.read_missing_meta();
        tab.drop_session();
        tab.kept_frames = None;
        tab.failure = None;
        let planes = (held.composite.clone(), held.zmap.clone());
        let clip_source = held
            .sources
            .first()
            .map(|first| (first.clone(), held.registration.gains().to_vec()));
        tab.compressing
            .push((planes.0.clone(), job::spawn_compression(planes.0.clone())));
        tab.selected_checkpoint = Some(checkpoints::held_key(tab.held.len()));
        tab.row_planes = None;
        tab.held.push(job::InMemoryCheckpoint {
            kind: job::InMemoryKind::Fused(held),
            parent,
        });
        tab.free_unneeded_held();
        tab.prune_source_checkpoint();
        // The new checkpoint's own extent may differ from what the viewport
        // was fitted to (a first fuse's crop, a re-fuse over a changed frame
        // set) -- refit on the next `fit_if_unfitted` rather than keep
        // drawing the old extent's zoom/pan.
        tab.viewport = None;
        self.mark_fresh_checkpoint(index);
        self.enter_editor_if_viewing(index);
        let composite = planes.0.clone();
        self.request_thumbnail(index, move || {
            let clip_source = clip_source
                .as_ref()
                .map(|(first, gains)| (first.as_path(), gains.as_slice()));
            overlay::render_thumbnail_from_frame(&composite, clip_source)
        });
        planes
    }

    /// Marks tab `index`'s selected row as just created, with a generation
    /// above every earlier one. Does nothing for a tab not in view, which
    /// then never flashes.
    fn mark_fresh_checkpoint(&mut self, index: usize) {
        if self.state.active != Some(index) {
            return;
        }
        let Some(key) = self.state.projects[index].selected_checkpoint.clone() else {
            return;
        };
        self.checkpoint_generation += 1;
        self.state.projects[index].fresh_checkpoint = Some((key, self.checkpoint_generation));
    }

    /// The generation of the active tab's fresh row when the panel has not
    /// shown it yet, once: every later call returns `None` until a new
    /// checkpoint is created.
    pub fn take_checkpoint_flash(&mut self) -> Option<u64> {
        let (_, generation) = self.state.active()?.fresh_checkpoint.as_ref()?;
        let generation = *generation;
        if generation <= self.checkpoint_flash_played {
            return None;
        }
        self.checkpoint_flash_played = generation;
        Some(generation)
    }

    /// Switches into Editor mode when `index` is the tab currently in view --
    /// a fuse that commits on a tab the user has since navigated away from
    /// leaves the shell where it is.
    fn enter_editor_if_viewing(&mut self, index: usize) {
        if self.state.active == Some(index) {
            self.set_mode(ShellMode::Editor);
        }
    }

    /// The frames the active tab's parked run could not align, by file name;
    /// `None` while it has no parked run.
    pub fn pending_divergence(&self) -> Option<&[String]> {
        let parked = self.state.active()?.parked.as_ref()?;
        Some(parked.diverged.as_slice())
    }

    /// Whether any tab, active or not, holds a parked run waiting for
    /// Keep or Discard.
    pub fn parked_run_waiting(&self) -> bool {
        self.state.projects.iter().any(|tab| tab.parked.is_some())
    }

    /// What the active tab's last completed run's alignment did: its source,
    /// backend and per-status counts.
    pub fn last_alignment(&self) -> Option<&job::AlignSummary> {
        self.state.active()?.alignment.as_ref()
    }

    /// `Keep` on the active tab's parked run: commits it exactly as a run
    /// without divergence commits, returning the planes the canvas reloads
    /// from. `None` with nothing parked.
    pub fn keep_fused(&mut self) -> Option<(PathBuf, PathBuf)> {
        let index = self.state.active?;
        if self.history_frozen(index) {
            return None;
        }
        let parked = self.state.projects.get_mut(index)?.parked.take()?;
        let at = checkpoints::local_hhmm(parked.held.created_at);
        let unaligned = parked.diverged.len();
        let planes = self.commit_held(index, parked.held);
        self.state.projects[index].run = job::RunState::Fused { at, unaligned };
        self.state.canvas_dirty = true;
        if let Some(title) = job::unaligned_notice(unaligned) {
            let mut record = Notification::new(Kind::Warning, Source::Run, title, String::new());
            self.fill_project(&mut record, Some(index));
            self.publish_notification(record);
        }
        self.emit(ShellEvent::JobChanged);
        Some(planes)
    }

    /// `Discard` on the active tab's parked run: deletes its held files, drops
    /// the tab's landed stage mosaic and leaves the tab `Idle` with its
    /// checkpoint count unchanged.
    pub fn discard_fused(&mut self) {
        if self.active_history_frozen() {
            return;
        }
        let Some(tab) = self.state.active_mut() else {
            return;
        };
        let tab_id = tab.id;
        let Some(parked) = tab.parked.take() else {
            return;
        };
        remove_held(std::slice::from_ref(&parked.held));
        if self.landing.as_ref().is_some_and(|l| l.tab_id == tab_id) {
            self.landing = None;
        }
        self.emit(ShellEvent::JobChanged);
    }

    /// Deletes every tab's parked run -- what quitting does with a decision
    /// nobody made.
    fn remove_parked_runs(&mut self) {
        for tab in &mut self.state.projects {
            if let Some(parked) = tab.parked.take() {
                remove_held(std::slice::from_ref(&parked.held));
            }
        }
    }

    /// The active tab's current row's composite and Z-Map paths: a held
    /// row's own files, a saved row's pair in the plane cache. `None` with
    /// no current row, while a saved row's cache is not fresh, once it
    /// refused, or when the row has no readable Z-Map.
    pub fn materialize_active_tab_planes(&mut self) -> Option<(PathBuf, PathBuf)> {
        match self.active_tab_planes() {
            TabPlanes::Ready(composite, Some(zmap)) => Some((composite, zmap)),
            TabPlanes::Ready(_, None) | TabPlanes::Pending | TabPlanes::None => None,
        }
    }

    /// [`Self::materialize_active_tab_planes`], telling a pending render
    /// apart. A saved row whose cache pair is fresh answers at once; any
    /// other starts the one background render, or waits for the running one
    /// to settle first. Never writes a plane.
    fn active_tab_planes(&mut self) -> TabPlanes {
        let scratch_root = self.scratch_root();
        let render_free = self.state.render.in_flight.is_none();
        let origin_rendering = self.state.origin.rendering();
        let Some(tab) = self.state.active_mut() else {
            return TabPlanes::None;
        };
        let Some(mut key) = tab.selected_checkpoint.clone() else {
            return TabPlanes::None;
        };
        if let Some(index) = checkpoints::held_index(&key) {
            let Some(entry) = tab.held.get(index) else {
                return TabPlanes::None;
            };
            if let Some(held) = fused_of(entry) {
                return TabPlanes::Ready(held.composite.clone(), Some(held.zmap.clone()));
            }
            // An op-bearing row shows the planes it was taken
            // from; the session's resident tiles carry its edits.
            if let Some(RowPlanes::Ready(composite, zmap)) = &tab.row_planes {
                return TabPlanes::Ready(composite.clone(), zmap.clone());
            }
            match tab.resolve_row(&key) {
                Some(RowBase::Held(base)) => {
                    return tab
                        .held
                        .get(base)
                        .and_then(fused_of)
                        .map_or(TabPlanes::None, |held| {
                            TabPlanes::Ready(held.composite.clone(), Some(held.zmap.clone()))
                        });
                }
                Some(RowBase::Saved(id)) => key = id,
                None => return TabPlanes::None,
            }
        }
        match &tab.row_planes {
            Some(RowPlanes::Ready(composite, zmap)) => {
                return TabPlanes::Ready(composite.clone(), zmap.clone());
            }
            Some(RowPlanes::Pending) => return TabPlanes::Pending,
            Some(RowPlanes::Refused(_)) => return TabPlanes::None,
            None => {}
        }
        let GuiProject::Opened(project) = &mut tab.project else {
            return TabPlanes::None;
        };
        match job::cached_checkpoint_planes(project, &scratch_root, &key) {
            Ok(job::CheckpointPlanes::Ready(composite, zmap)) => {
                tab.note_viewed(&scratch_root, &key);
                tab.row_planes = Some(RowPlanes::Ready(composite.clone(), zmap.clone()));
                TabPlanes::Ready(composite, zmap)
            }
            Err(err) => {
                tab.row_planes = Some(RowPlanes::Refused(job::render_refusal_lines(&err)));
                TabPlanes::None
            }
            Ok(job::CheckpointPlanes::NeedsRender) => {
                if render_free && !origin_rendering.contains(&key) {
                    let project = project.snapshot();
                    tab.row_planes = Some(RowPlanes::Pending);
                    let tab_id = tab.id;
                    self.start_saved_render(tab_id, key, project, scratch_root);
                }
                TabPlanes::Pending
            }
        }
    }

    /// [`Self::start_checkpoint_render`] of saved row `key` of the project at
    /// `project`, through the plane cache under `scratch_root`.
    fn start_saved_render(
        &mut self,
        tab_id: u64,
        key: String,
        project: ProjectSnapshot,
        scratch_root: PathBuf,
    ) {
        self.start_checkpoint_render(tab_id, key.clone(), move |memory_cap| {
            job::render_checkpoint_planes(&project, &scratch_root, &key, memory_cap)
        });
    }

    /// Runs `render` for row `key` of tab `tab_id` on a spawned worker under
    /// the memory limit, parking the result for
    /// [`Self::settle_checkpoint_render`].
    fn start_checkpoint_render(
        &mut self,
        tab_id: u64,
        key: String,
        render: impl FnOnce(Option<u64>) -> Result<(PathBuf, Option<PathBuf>), job::PlaneCacheError>
        + Send
        + 'static,
    ) {
        self.state.render.in_flight = Some((tab_id, key));
        self.refresh_result_previews();
        self.state.render.started = true;
        let memory_cap = self.performance.max_host_memory_bytes();
        let outcome = Arc::clone(&self.state.render.outcome);
        let wake = completion_wake(&self.wake_sink, ShellEvent::CheckpointRenderReady);
        std::thread::spawn(move || {
            let result = job::render_outcome(std::panic::catch_unwind(
                std::panic::AssertUnwindSafe(|| render(memory_cap)),
            ));
            {
                let _park = measurement_scope("gui_checkpoint_render_park");
                *outcome
                    .lock()
                    .expect("no thread panicked while holding the render outcome") = Some(result);
            }
            wake();
        });
    }

    /// The active tab's fused checkpoints kept in memory since its last
    /// save, oldest first; empty with no active tab.
    pub fn held_checkpoints(&self) -> Vec<job::HeldCheckpoint> {
        self.active_project()
            .and_then(|i| self.state.projects.get(i))
            .map_or_else(Vec::new, |tab| {
                tab.held.iter().filter_map(fused_of).cloned().collect()
            })
    }

    /// Whether the active tab has something a project save would write -- an
    /// in-memory checkpoint, a pending delete or a modified live -- and no
    /// save is running: what enables `Save project` and its `Ctrl+S`.
    pub fn save_enabled(&self) -> bool {
        !self.save_in_flight()
            && self
                .active_project()
                .and_then(|i| self.state.projects.get(i))
                .is_some_and(ProjectTab::has_unsaved_write)
    }

    /// Whether a save worker is running. Saves run one at a time; a second
    /// waits in the queue only for `Save all and quit`.
    pub fn save_in_flight(&self) -> bool {
        self.state.save.running.is_some()
    }

    /// Whether tab `id` has a save running.
    fn is_saving(&self, id: u64) -> bool {
        self.state
            .save
            .running
            .as_ref()
            .is_some_and(|running| running.tab_id == id)
    }

    /// Whether tab `id` is being saved or waits for its save.
    fn saving_tab(&self, id: u64) -> bool {
        self.is_saving(id)
            || self
                .state
                .save
                .queue
                .iter()
                .any(|&(queued, _)| queued == id)
    }

    /// Whether tab `index` is being saved: its checkpoint list, pending
    /// deletes and parked run stay as the worker reads them until the save
    /// settles.
    fn history_frozen(&self, index: usize) -> bool {
        self.state
            .projects
            .get(index)
            .is_some_and(|tab| self.is_saving(tab.id))
    }

    fn active_history_frozen(&self) -> bool {
        self.state
            .active
            .is_some_and(|index| self.history_frozen(index))
    }

    /// Keeps tab `index`'s live -- its origin's Z-Map with the pending ops
    /// -- as an op-bearing checkpoint in memory under the current row. The
    /// pending ops are rebased onto it and it becomes the current row. `false`,
    /// changing nothing, when live is unmodified or the checkpoint cannot be
    /// taken.
    pub fn snapshot_live(&mut self, index: usize) -> bool {
        if self.history_frozen(index) {
            return false;
        }
        let shown = if self.state.active == Some(index) {
            match self.active_tab_planes() {
                TabPlanes::Ready(composite, zmap) => Some(RowPlanes::Ready(composite, zmap)),
                TabPlanes::Pending | TabPlanes::None => None,
            }
        } else {
            None
        };
        let Some(tab) = self.state.projects.get_mut(index) else {
            return false;
        };
        let Some(edit) = tab.edit.as_ref() else {
            return false;
        };
        if edit.op_count() == 0 {
            return false;
        }
        let Some(parent) = tab.row_parent() else {
            return false;
        };
        let kind = job::InMemoryKind::Ops {
            ops: edit.ops().cloned().collect(),
            created_at: job::now_unix(),
        };
        if let Some(edit) = tab.edit.as_mut() {
            edit.rebase();
        }
        tab.held.push(job::InMemoryCheckpoint {
            kind,
            parent: Some(parent),
        });
        tab.selected_checkpoint = Some(checkpoints::held_key(tab.held.len() - 1));
        tab.prune_source_checkpoint();
        tab.row_planes = shown;
        self.mark_fresh_checkpoint(index);
        self.emit(ShellEvent::CheckpointsChanged);
        self.emit(ShellEvent::EditorChanged);
        true
    }

    /// Queues the deletion of listed row `id` (a saved id or `held:<n>`) on
    /// the active tab, removing exactly that row from the list; the next
    /// project save applies it. `false`, changing nothing, for a key the list
    /// does not show (unknown, hidden or already queued) and for the last
    /// listed row.
    pub fn queue_checkpoint_delete(&mut self, id: &str) -> bool {
        if self.active_history_frozen() {
            return false;
        }
        let panel = self.checkpoints_panel();
        if panel.row_count <= 1 || !panel.entries.iter().any(|e| e.id.as_deref() == Some(id)) {
            return false;
        }
        let Some(tab) = self.state.active_mut() else {
            return false;
        };
        tab.pending_deletes.push(match checkpoints::held_index(id) {
            Some(index) => job::ParentRef::Entry(index),
            None => job::ParentRef::Saved(id.to_string()),
        });
        tab.prune_source_checkpoint();
        self.refresh_result_previews();
        self.emit(ShellEvent::CheckpointsChanged);
        true
    }

    /// Opens the delete question for flat entry `index` of
    /// [`Self::checkpoints_panel`]. A no-op on a separator, past the end,
    /// with one row listed and while a dialog is open.
    pub fn request_checkpoint_delete(&mut self, index: usize) {
        if self.modal_open() || self.active_history_frozen() {
            return;
        }
        let panel = self.checkpoints_panel();
        let Some(id) = panel.entries.get(index).and_then(|entry| entry.id.clone()) else {
            return;
        };
        let Some(tab) = self.state.active() else {
            return;
        };
        if panel.row_count <= 1 {
            return;
        }
        self.state.pending_checkpoint_delete = Some((tab.id, id));
        self.emit(ShellEvent::ProjectsChanged);
    }

    /// The delete question still open, if any: the row's `algorithm · time`
    /// and how many brush strokes paint from it.
    pub fn pending_checkpoint_delete_copy(&self) -> Option<(String, String)> {
        let (id, key) = self.state.pending_checkpoint_delete.as_ref()?;
        self.state.active().filter(|tab| tab.id == *id)?;
        let panel = self.checkpoints_panel();
        let row = panel
            .entries
            .iter()
            .find(|entry| entry.id.as_deref() == Some(key.as_str()))?;
        let ((stored, _), live) = self.state.active()?.strokes_using(key);
        let body = used_checkpoint_body(stored + live);
        Some((format!("{} · {}", row.algorithm, row.time_text), body))
    }

    /// Closes the delete question without changing anything.
    pub fn cancel_checkpoint_delete(&mut self) {
        if self.state.pending_checkpoint_delete.take().is_some() {
            self.emit(ShellEvent::ProjectsChanged);
        }
    }

    /// Answers the delete question: queues the row's deletion and frees what
    /// nothing needs any more. While live holds ops the canvas, the edit
    /// session and the render are left alone; otherwise deleting the current
    /// row makes the newest remaining row current.
    pub fn confirm_checkpoint_delete(&mut self) {
        let Some((tab_id, key)) = self.state.pending_checkpoint_delete.take() else {
            return;
        };
        self.emit(ShellEvent::ProjectsChanged);
        if self.state.active().is_none_or(|tab| tab.id != tab_id)
            || !self.queue_checkpoint_delete(&key)
        {
            return;
        }
        let scratch_root = self.scratch_root();
        let tab = self
            .state
            .active_mut()
            .expect("the delete was queued on the active tab");
        tab.free_unneeded_held();
        if checkpoints::held_index(&key).is_none() {
            tab.remove_cached_planes(&scratch_root, &key);
        }
        if tab.selected_checkpoint.as_deref() == Some(key.as_str())
            && !tab.live_modified()
            && let Some(newest) = self
                .checkpoints_panel()
                .entries
                .into_iter()
                .find_map(|entry| entry.id)
        {
            self.restore_row(newest);
        }
    }

    /// [`Self::snapshot_live`] on the active tab; `false` with none active.
    pub fn save_checkpoint(&mut self) -> bool {
        self.active_project()
            .is_some_and(|index| self.snapshot_live(index))
    }

    /// `save_project_at` on the active tab; `false` with none active.
    pub fn start_save_active_project(
        &mut self,
        pick: impl FnOnce(&Path) -> Option<PathBuf>,
    ) -> bool {
        match self.save_active_request() {
            Some(ask) => {
                let (tab_id, path) = ask.answer(pick);
                path.is_some_and(|path| self.save_project_chosen(tab_id, path))
            }
            None => false,
        }
    }

    /// [`Self::save_request`] on the active tab; `None` with none active.
    pub fn save_active_request(&self) -> Option<SaveAsk> {
        self.active_project()
            .and_then(|index| self.save_request(index))
    }

    /// [`Self::start_save_active_project`] run to completion on the calling
    /// thread: the entry for headless runs and tests. Returns whether the
    /// save started and wrote.
    pub fn save_active_project(&mut self, pick: impl FnOnce(&Path) -> Option<PathBuf>) -> bool {
        let started = self.start_save_active_project(pick);
        self.finish_saves() && started
    }

    /// What saving tab `index`'s in-memory checkpoints and pending deletes
    /// into one `.ffp` needs: an opened tab rewrites its own file, a
    /// never-saved one asks where, proposing `<frames dir>/<group name>.ffp`.
    /// `None` with nothing to write, no such tab or another save running.
    pub fn save_request(&self, index: usize) -> Option<SaveAsk> {
        if self.save_in_flight() {
            return None;
        }
        let tab = self.state.projects.get(index)?;
        tab.has_unsaved_write().then(|| save_ask(tab))
    }

    /// Starts writing tab `tab_id` to `path` on a worker, after keeping a
    /// modified live as a checkpoint, once [`Self::save_request`] has named
    /// the destination. [`Self::settle_save`] applies the result. `false`
    /// when the tab is gone or has nothing to write, the snapshot is refused
    /// or another save is running.
    pub fn save_project_chosen(&mut self, tab_id: u64, path: PathBuf) -> bool {
        let _scope = measurement_scope("gui_save_project");
        if self.save_in_flight() {
            return false;
        }
        matches!(self.begin_save(tab_id, path), SaveStart::Started)
    }

    /// Spawns the worker that writes tab `id` to `target` over a snapshot
    /// taken now. The tab counts as saving from here on, so its history
    /// stays as the worker reads it.
    fn begin_save(&mut self, id: u64, target: PathBuf) -> SaveStart {
        let Some(index) = self.tab_index(id) else {
            return SaveStart::Skipped;
        };
        let tab = &self.state.projects[index];
        if !tab.has_unsaved_write() {
            return SaveStart::Skipped;
        }
        if tab.live_modified() && !self.snapshot_live(index) {
            self.report_failed_save(
                index,
                &target,
                "the unsaved edits could not be kept as a checkpoint".to_string(),
            );
            return SaveStart::Failed;
        }
        let tab = &self.state.projects[index];
        let held = tab.held.clone();
        let deletes = tab.pending_deletes.clone();
        let keep = tab.row_parent();
        let onto_existing = matches!(tab.project, GuiProject::Opened(_));
        let compressing = std::mem::take(&mut self.state.projects[index].compressing);
        let outcome = Arc::clone(&self.state.save.outcome);
        let sink = self.sink.clone();
        let (path, worker_keep) = (target.clone(), keep.clone());
        let worker = std::thread::spawn(move || {
            let mut held = held;
            job::attach_compressed(&mut held, compressing);
            let result = {
                let _write = measurement_scope("gui_save_write");
                job::save_in_memory(&path, &held, &deletes, worker_keep.as_ref(), onto_existing)
                    .map_err(|err| err.to_string())
            };
            *outcome
                .lock()
                .expect("no thread panicked while holding the save outcome") = Some(result);
            if let Some(sink) = &sink {
                sink(ShellEvent::SaveReady);
            }
        });
        self.state.save.running = Some(RunningSave {
            tab_id: id,
            target,
            keep,
            worker: Some(worker),
        });
        SaveStart::Started
    }

    /// Starts the next queued save that has something to write; `Skipped`
    /// when none is left.
    fn start_next_save(&mut self) -> SaveStart {
        while let Some((id, target)) = self.state.save.queue.pop_front() {
            match self.begin_save(id, target) {
                SaveStart::Skipped => {}
                started_or_failed => return started_or_failed,
            }
        }
        SaveStart::Skipped
    }

    /// Starts the next queued save or -- with none left -- carries out what
    /// the last save was for. `false` when a queued save could not start; the
    /// rest of the queue and the close or quit that waited are dropped.
    fn advance_saves(&mut self) -> bool {
        match self.start_next_save() {
            SaveStart::Started => return true,
            SaveStart::Failed => {
                self.drop_pending_saves();
                return false;
            }
            SaveStart::Skipped => {}
        }
        match std::mem::take(&mut self.state.save.then) {
            AfterSave::Nothing => {}
            AfterSave::CloseTab(id) => {
                let Some(index) = self.tab_index(id) else {
                    return true;
                };
                if self.state.projects[index].loses_on_close() {
                    if !self.state.pending_quit && !self.state.pending_rail_close {
                        self.state.pending_close = Some(id);
                    }
                    self.emit(ShellEvent::ProjectsChanged);
                } else {
                    self.remove_tab(index, Instant::now());
                }
            }
            AfterSave::Quit => {
                if self.state.projects.iter().any(ProjectTab::loses_on_close) {
                    if self.state.pending_close.is_none() {
                        self.state.pending_quit = true;
                    }
                    self.emit(ShellEvent::ProjectsChanged);
                } else {
                    self.remove_parked_runs();
                    self.request_window_close();
                }
            }
        }
        true
    }

    /// Forgets the queued saves and the close or quit that waited on them.
    fn drop_pending_saves(&mut self) {
        self.state.save.queue.clear();
        self.state.save.then = AfterSave::Nothing;
    }

    /// Waits for the running save's worker to finish, without applying its
    /// result. The event loop never calls it: [`Self::finish_saves`] and
    /// tests do.
    pub fn join_save(&mut self) {
        if let Some(worker) = self
            .state
            .save
            .running
            .as_mut()
            .and_then(|running| running.worker.take())
        {
            worker.join().expect("the save worker did not panic");
        }
    }

    /// Hands the session a background compaction to wait for, as closing a
    /// saved tab does.
    pub fn hold_compaction_for_test(&mut self, handle: std::thread::JoinHandle<()>) {
        self.state
            .compactions
            .lock()
            .expect("no thread panicked while holding the compactions")
            .push(handle);
    }

    /// The frame metadata and thumbnail the tab at `index` holds.
    pub fn tab_reads_for_test(
        &self,
        index: usize,
    ) -> (
        &HashMap<PathBuf, images::FrameMeta>,
        Option<&overlay::Thumbnail>,
    ) {
        let tab = &self.state.projects[index];
        (&tab.meta, tab.thumbnail.as_deref())
    }

    /// The stack context and source-frame size the tab at `index` holds.
    pub fn tab_geometry_for_test(
        &self,
        index: usize,
    ) -> (Option<StackContext>, Option<(u32, u32)>) {
        let tab = &self.state.projects[index];
        (
            tab.ctx,
            tab.image.as_ref().map(|image| (image.width, image.height)),
        )
    }

    /// Waits for the compactions of closed tabs, then compacts every open
    /// project that is mostly dead data. The end of a session calls it, so
    /// the process never exits mid-compaction.
    pub fn finish_compactions(&mut self) {
        join_compactions(&self.state.compactions);
        for tab in &self.state.projects {
            if let GuiProject::Opened(project) = &tab.project {
                job::compact_quietly(project.path());
            }
        }
    }

    /// Waits for every tab's background composite compression and gives each
    /// held checkpoint its finished blob. A save does the same for its own
    /// tab; headless runs and tests call this to look at the result.
    pub fn finish_compressions(&mut self) {
        for tab in &mut self.state.projects {
            let handles = std::mem::take(&mut tab.compressing);
            job::attach_compressed(&mut tab.held, handles);
        }
    }

    /// Joins and settles the running save and every save queued behind it,
    /// then returns whether each one wrote. Blocks: the way headless runs,
    /// tests and the end of a session wait out a write.
    pub fn finish_saves(&mut self) -> bool {
        let mut wrote = true;
        while self.save_in_flight() {
            self.join_save();
            wrote &= self
                .settle_save()
                .expect("a joined save worker parked its outcome")
        }
        wrote
    }

    /// Applies the result a save worker parked, never blocking: a write that
    /// succeeded records the file in `Recent`, opens the tab on it and clears
    /// what it wrote; a failed one leaves everything in memory, notes why, and
    /// drops the saves and the close or quit that waited on it. `None` while
    /// no result is parked; otherwise whether the write succeeded and the save
    /// queued behind it, if any, started.
    pub fn settle_save(&mut self) -> Option<bool> {
        let result = self
            .state
            .save
            .outcome
            .lock()
            .expect("no thread panicked while holding the save outcome")
            .take()?;
        let running = self
            .state
            .save
            .running
            .take()
            .expect("a parked save result belongs to a running save");
        let index = self.tab_index(running.tab_id);
        let (project, ids) = match result {
            Ok(saved) => saved,
            Err(reason) => {
                if let Some(index) = index {
                    self.report_failed_save(index, &running.target, reason);
                    self.emit(ShellEvent::CheckpointsChanged);
                }
                self.drop_pending_saves();
                return Some(false);
            }
        };
        self.record_saved_project(project.path());
        if let Some(index) = index {
            let keep = running.keep;
            let tab = &mut self.state.projects[index];
            // A held row's `held:` key never equals the saved id selected
            // below, so its base's planes are cleared.
            let shown = tab.selected_checkpoint.clone().zip(match &tab.project {
                GuiProject::Opened(opened) => Some(opened.path().to_path_buf()),
                _ => None,
            });
            let next = tab
                .selected_checkpoint
                .as_deref()
                .and_then(|row| tab.saved_row_key(row, &ids, keep.as_ref()));
            if let Some((row, generation)) = tab.fresh_checkpoint.clone()
                && let Some(saved) = tab.saved_row_key(&row, &ids, keep.as_ref())
            {
                tab.fresh_checkpoint = Some((saved, generation));
            }
            tab.source_checkpoint = tab
                .source_checkpoint
                .as_deref()
                .and_then(|row| tab.saved_row_key(row, &ids, keep.as_ref()));
            tab.selected_checkpoint =
                next.or_else(|| project.history().visible().first().map(|c| c.id.clone()));
            let still_shown = shown.is_some_and(|(row, path)| {
                tab.selected_checkpoint.as_ref() == Some(&row) && path == project.path()
            });
            if !still_shown {
                tab.row_planes = None;
            }
            let mut project = project;
            if let GuiProject::Opened(replaced) = &tab.project
                && replaced.path() == project.path()
            {
                project.carry_session_state(replaced);
            }
            tab.project = GuiProject::Opened(Box::new(project));
            tab.title = entry::tab_title(&tab.project);
            let saved: Vec<Option<String>> = (0..tab.held.len())
                .map(|entry| tab.saved_row_key(&checkpoints::held_key(entry), &ids, keep.as_ref()))
                .collect();
            if let Some(edit) = tab.edit.as_mut() {
                edit.rewrite_checkpoint_sources(|source| {
                    let written = saved.get(checkpoints::held_index(source)?);
                    Some(
                        written
                            .cloned()
                            .flatten()
                            .unwrap_or_else(|| job::GONE_KEY.to_string()),
                    )
                });
            }
            tab.kept_sources.retain_mut(|kept| {
                let Some(entry) = checkpoints::held_index(&kept.key) else {
                    return true;
                };
                // A fused row's composite goes with the save; the next visit
                // of its saved id renders once.
                match saved.get(entry).cloned().flatten() {
                    Some(id) if kept.source.owned_bytes() > 0 => {
                        kept.key = id;
                        kept.stamp = None;
                        true
                    }
                    _ => false,
                }
            });
            tab.result_previews.retain_mut(|preview| {
                let Some(entry) = checkpoints::held_index(&preview.key) else {
                    return true;
                };
                match saved.get(entry).cloned().flatten() {
                    Some(id) => {
                        preview.key = id;
                        preview.stamp = None;
                        true
                    }
                    None => false,
                }
            });
            tab.preview_failed.clear();
            remove_in_memory(&tab.held);
            tab.held.clear();
            self.ensure_checkpoint_sources(index);
            let tab = &mut self.state.projects[index];
            tab.compressing.clear();
            tab.pending_deletes.clear();
            if tab.edit.is_none() {
                self.state.canvas_dirty = true;
            }
            // A session still opening read held files this save removed.
            let reopen = self.state.edits.opening(tab.id, tab.session_generation);
            if reopen {
                tab.session_generation += 1;
            }
            self.emit(ShellEvent::ProjectsChanged);
            if reopen && self.state.active == Some(index) {
                self.leave_editor_if_unfit();
            }
        }
        Some(self.advance_saves())
    }

    /// Records a failed save of tab `index` to `target` as a notification.
    fn report_failed_save(&mut self, index: usize, target: &Path, cause: String) {
        let mut record = Notification::new(
            Kind::Failure,
            Source::Save,
            job::FailedOperation::Save.summary(),
            format!(
                "Couldn't save {}: {cause}",
                target.file_name().map_or_else(
                    || target.display().to_string(),
                    |name| name.to_string_lossy().into_owned()
                )
            ),
        );
        self.fill_project(&mut record, Some(index));
        record.target = Some(target.to_path_buf());
        self.publish_notification(record);
    }

    /// What the open renderer cell should do for the frame about to draw,
    /// given which tab it currently holds (`None` before anything has
    /// loaded). `Keep` when the owner already matches the active tab and
    /// nothing changed underneath it since; otherwise `Load` at once when
    /// the active row's cached planes are fresh. A saved row not cached yet
    /// renders on the `RenderSlot` worker meanwhile, and an op-bearing row
    /// waits for its session the same way: `Keep` over that tab's previous
    /// image, or `Clear` when it has none (no tab active, `+` selected,
    /// nothing fused yet, or its current row refused). The feed never writes
    /// planes.
    pub fn canvas_feed(&mut self, loaded: Option<usize>) -> crate::canvas::CanvasFeed {
        let _scope = measurement_scope("gui_canvas_feed");
        if loaded == self.state.active && !self.state.canvas_dirty {
            return crate::canvas::CanvasFeed::Keep;
        }
        self.state.canvas_dirty = false;
        let Some(tab) = self.state.active else {
            return crate::canvas::CanvasFeed::Clear;
        };
        // An op-bearing row's pane waits for its session, so the base
        // pictures never show under the edited row's label.
        let opening_ops_row = self.state.active().is_some_and(|tab| {
            tab.on_ops_row() && self.state.edits.opening(tab.id, tab.session_generation)
        });
        let planes = if opening_ops_row {
            TabPlanes::Pending
        } else {
            self.active_tab_planes()
        };
        match planes {
            TabPlanes::Ready(composite, zmap) => {
                let clip_source = self.state.active().and_then(ProjectTab::fused).and_then(
                    |(sources, registration)| {
                        Some((sources.into_iter().next()?, registration.gains().to_vec()))
                    },
                );
                crate::canvas::CanvasFeed::Load {
                    tab,
                    composite,
                    zmap,
                    clip_source,
                }
            }
            TabPlanes::Pending if loaded == Some(tab) => crate::canvas::CanvasFeed::Keep,
            TabPlanes::Pending | TabPlanes::None => crate::canvas::CanvasFeed::Clear,
        }
    }

    /// Re-clamps the settings scroll offset against the now-active tab's
    /// own panel content, and pushes it -- called by every place the active
    /// tab changes.
    fn settle_settings_scroll(&mut self) {
        let content_height = self.settings_panel().content_height;
        self.state.settings_scroll_y = settings_panel::clamp_panel_scroll(
            self.state.settings_scroll_y,
            content_height,
            self.state.settings_viewport_height,
        );
    }

    // -- The scrolling tab strip. The arithmetic is the free functions
    // below `impl AppController` ([`tabs_overflow`],
    // [`tab_viewport_width`], [`clamp_tab_scroll`],
    // [`tab_scroll_into_view`]); `.slint` only reads the results. --

    /// `tabs-region`'s width at `ShellGeometry.base-width`: 1440 minus the
    /// 47 px projects slot, the 105 px window-glyph cluster (`base-width -
    /// glyph-first-x`) and the 32 px
    /// `strip-cluster-gap` -- see [`AppController::new`] for why the region
    /// starts here rather than at zero.
    const BASE_TAB_REGION_WIDTH: f32 = 1256.0;

    /// The tabs-region's measured width, pushed from `FFTabStrip`'s
    /// `tabs-region-width` (at install, and on every change). Re-clamps the
    /// offset, so a wider window never leaves an empty gap at the right, and
    /// always pushes on a real change: a narrower strip can leave the offset
    /// where it was yet light the right arrow or switch to the overflow layout.
    pub fn set_tab_region_width(&mut self, width: f32) {
        let width = width.max(0.0);
        if width == self.state.tab_region_width {
            return;
        }
        self.state.tab_region_width = width;
        self.state.tab_scroll_x = self.clamped_tab_scroll(self.state.tab_scroll_x);
        self.emit(ShellEvent::TabScrollChanged);
    }

    fn clamped_tab_scroll(&self, offset: f32) -> f32 {
        let count = self.tab_count();
        let viewport = tab_viewport_width(count, self.state.tab_region_width);
        clamp_tab_scroll(offset, tab_content_width(count), viewport)
    }

    /// Re-clamps after the tab set changed, then brings the active tab into
    /// view. Emits nothing: every caller emits `ProjectsChanged`, which
    /// pushes the scroll state too.
    fn settle_tab_scroll(&mut self) {
        let count = self.tab_count();
        let clamped = self.clamped_tab_scroll(self.state.tab_scroll_x);
        let selected = self.state.active.or(self
            .state
            .live_stack_selected
            .then_some(self.state.projects.len()));
        self.state.tab_scroll_x = match selected {
            Some(index) => tab_scroll_into_view(
                clamped,
                index,
                count,
                tab_viewport_width(count, self.state.tab_region_width),
            ),
            None => clamped,
        };
    }

    /// Scrolls by `steps` whole tab-pitches -- negative is left, positive is
    /// right -- clamped by [`clamp_tab_scroll`]. Pushes only when it moved.
    pub fn scroll_tabs(&mut self, steps: i32) {
        let offset = self.clamped_tab_scroll(self.state.tab_scroll_x + steps as f32 * TAB_PITCH);
        if offset != self.state.tab_scroll_x {
            self.state.tab_scroll_x = offset;
            self.emit(ShellEvent::TabScrollChanged);
        }
    }

    pub fn tab_scroll_x(&self) -> f32 {
        self.state.tab_scroll_x
    }

    /// Whether the strip is in its overflow layout: arrows shown, "+" pinned.
    pub fn tabs_overflow(&self) -> bool {
        tabs_overflow(self.tab_count(), self.state.tab_region_width)
    }

    pub fn can_scroll_left(&self) -> bool {
        self.state.tab_scroll_x > 0.0
    }

    pub fn can_scroll_right(&self) -> bool {
        self.state.tab_scroll_x < self.clamped_tab_scroll(f32::MAX)
    }

    pub fn settings_section(&self) -> SettingsSection {
        self.state.settings_section
    }

    pub fn select_settings_section(&mut self, section: SettingsSection) {
        self.leave_cap_rows();
        self.state.settings_section = section;
    }

    /// Commits a number typed in a cap row, then clears the limit lines and
    /// closes the unit lists: the rows are being left.
    fn leave_cap_rows(&mut self) {
        self.commit_cap_drafts();
        self.host_notes.limit = None;
        self.vram_notes.limit = None;
        self.close_unit_lists();
    }

    /// Feeds the diagnostics panel its data directory and derives the
    /// default destination from it: `<data_dir>/diagnostics/<default file
    /// name>`, or the file name alone when no data directory resolves. A
    /// bundle's configuration entry reads the settings file under the
    /// directory `install_recent` installed.
    pub fn set_diagnostics_dirs(&mut self, data_dir: Option<PathBuf>) {
        self.state.diagnostics.data_dir = data_dir;
        let destination = self.default_destination();
        self.set_diagnostics_destination(destination);
    }

    /// `<data_dir>/diagnostics/<a freshly timestamped file name>`, or the
    /// file name alone when no data directory resolves -- never the same
    /// path twice in the same second, so a destination this builds is never
    /// found existing by the write that follows it.
    fn default_destination(&self) -> PathBuf {
        let file_name = focusforge_diagnostics::bundle::default_file_name();
        match &self.state.diagnostics.data_dir {
            Some(dir) => dir.join("diagnostics").join(file_name),
            None => PathBuf::from(file_name),
        }
    }

    /// `bundle::write` refuses an existing path unless forced, so every
    /// destination change asks again whether it exists. A spawned thread
    /// answers through the sink, since a stat can block on a network path.
    /// Until the answer lands the status is `Idle`, and a write started in
    /// that gap is refused instead of overwriting an existing file.
    fn set_diagnostics_destination(&mut self, path: PathBuf) -> std::thread::JoinHandle<()> {
        self.state.diagnostics.status = DiagnosticsStatus::Idle;
        self.state.diagnostics.destination_generation += 1;
        let generation = self.state.diagnostics.destination_generation;
        let sink = self.sink.clone();
        let checked = path.clone();
        self.state.diagnostics.destination = path;
        std::thread::spawn(move || {
            let exists = checked.exists();
            if let Some(sink) = sink {
                sink(ShellEvent::DiagnosticsDestinationChecked { generation, exists });
            }
        })
    }

    pub fn set_destination(&mut self, text: &str) -> std::thread::JoinHandle<()> {
        self.set_diagnostics_destination(PathBuf::from(text))
    }

    /// Stores an existence check's answer, called once
    /// [`ShellEvent::DiagnosticsDestinationChecked`] arrives. Drops an
    /// answer for an earlier destination, and one landing after a write
    /// started.
    pub fn finish_destination_check(&mut self, generation: u64, exists: bool) {
        if generation != self.state.diagnostics.destination_generation
            || self.state.diagnostics.status != DiagnosticsStatus::Idle
        {
            return;
        }
        if exists {
            self.state.diagnostics.status = DiagnosticsStatus::ExistingFile;
        }
    }

    /// Sets the choice and starts the rescan its new value needs, so no
    /// caller can change it without one.
    pub fn set_include_minidumps(&mut self, include: bool) -> std::thread::JoinHandle<()> {
        self.state.diagnostics.include_minidumps = include;
        self.start_manifest_scan()
    }

    /// Where a write attempt currently stands -- what the footer's one
    /// button does on a click depends on it (`bridge.rs`'s
    /// `on_diagnostics_primary_clicked`).
    pub fn diagnostics_status(&self) -> DiagnosticsStatus {
        self.state.diagnostics.status
    }

    /// Starts a bundle write in the background: marks the view `Writing`
    /// synchronously, then writes on a thread that creates the
    /// destination's parent directory, forces an overwrite exactly when the
    /// destination already existed, and reports its outcome through the
    /// cloned sink.
    pub fn start_bundle_write(&mut self) -> std::thread::JoinHandle<()> {
        let force = self.state.diagnostics.status == DiagnosticsStatus::ExistingFile;
        self.state.diagnostics.status = DiagnosticsStatus::Writing;
        let sink = self.sink.clone();
        let options = focusforge_diagnostics::bundle::Options {
            data_dir: self.state.diagnostics.data_dir.clone(),
            config_dir: self.state.config_dir.clone(),
            include_minidumps: self.state.diagnostics.include_minidumps,
        };
        let destination = self.state.diagnostics.destination.clone();

        std::thread::spawn(move || {
            let manifest = focusforge_diagnostics::bundle::manifest(&options);
            if let Some(parent) = destination.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let redaction = focusforge_diagnostics::bundle::Redaction::from_env();
            let status = match focusforge_diagnostics::bundle::write(
                &manifest,
                &destination,
                force,
                &redaction,
            ) {
                Ok(written) => {
                    if let Some(data_dir) = options.data_dir.as_deref() {
                        let bundled = focusforge_diagnostics::crash_notice::crash_ids(
                            data_dir,
                            &written.sources,
                        );
                        // Best effort: the bundle is written either way.
                        if let Err(e) =
                            focusforge_diagnostics::crash_notice::mark_reported(data_dir, &bundled)
                        {
                            tracing::warn!(
                                error = %e,
                                "the packaged crashes could not be marked as reported"
                            );
                        }
                    }
                    DiagnosticsStatus::Written
                }
                Err(e) => {
                    tracing::warn!(error = %e, "diagnostics bundle write failed");
                    DiagnosticsStatus::Failed
                }
            };
            if let Some(sink) = sink {
                sink(ShellEvent::DiagnosticsWriteFinished(status));
            }
        })
    }

    /// Starts a manifest scan in the background: bumps the generation so a
    /// superseded report is discarded, then on a spawned thread builds the
    /// manifest and resolves every entry's byte size (`text.len()` /
    /// `fs::metadata`) into a [`DiagnosticsScan`] snapshot. Reports through
    /// the cloned sink; no directory I/O happens on the main thread.
    pub fn start_manifest_scan(&mut self) -> std::thread::JoinHandle<()> {
        self.state.diagnostics.scan_generation += 1;
        let generation = self.state.diagnostics.scan_generation;
        let sink = self.sink.clone();
        let options = focusforge_diagnostics::bundle::Options {
            data_dir: self.state.diagnostics.data_dir.clone(),
            config_dir: self.state.config_dir.clone(),
            include_minidumps: self.state.diagnostics.include_minidumps,
        };

        std::thread::spawn(move || {
            let manifest = focusforge_diagnostics::bundle::manifest(&options);
            let entries: Vec<DiagnosticsScanEntry> = manifest
                .entries
                .iter()
                .map(|entry| {
                    let bytes = match &entry.source {
                        focusforge_diagnostics::bundle::EntrySource::Generated(text) => {
                            text.len() as u64
                        }
                        focusforge_diagnostics::bundle::EntrySource::File(path) => {
                            fs::metadata(path).map(|m| m.len()).unwrap_or(0)
                        }
                    };
                    DiagnosticsScanEntry {
                        name: entry.name.clone(),
                        bytes,
                        redacted: entry.redacted,
                    }
                })
                .collect();
            let scan = DiagnosticsScan {
                entries,
                has_logs: manifest.has_logs(),
                has_crash_evidence: manifest.has_crash_evidence(),
            };
            if let Some(sink) = sink {
                sink(ShellEvent::DiagnosticsScanFinished { generation, scan });
            }
        })
    }

    /// Asks the release source once, on a background thread, whether a newer
    /// release than the running version exists, then reports through the
    /// sink. Returns `None` and makes no request when `settings` switch the
    /// check off.
    pub fn start_update_check(
        &self,
        settings: &UpdateSettings,
        source: Box<dyn job::ReleaseSource + Send>,
    ) -> Option<std::thread::JoinHandle<()>> {
        if !settings.check_on_start {
            return None;
        }
        let sink = self.sink.clone();
        let skipped = settings.skipped_version.clone();
        let spawned = std::thread::Builder::new()
            .name("update-check".into())
            .spawn(move || {
                let outcome =
                    job::check_for_update(&*source, env!("CARGO_PKG_VERSION"), skipped.as_deref());
                if let Some(sink) = sink {
                    sink(ShellEvent::UpdateChecked(outcome));
                }
            });
        match spawned {
            Ok(handle) => Some(handle),
            Err(err) => {
                tracing::debug!("update check not started: {err}");
                None
            }
        }
    }

    /// Asks the installed release source once, on a background thread, for
    /// the newest release, whatever the start-up switch says and without
    /// skipping any version; reports through the sink as
    /// [`ShellEvent::UpdateCheckedNow`]. Returns `None` and asks nothing
    /// while a check runs or without a source.
    pub fn check_for_updates_now(&mut self) -> Option<std::thread::JoinHandle<()>> {
        if self.update_status == UpdateStatus::Checking {
            return None;
        }
        let source = (self.release_source.as_ref()?)();
        let sink = self.sink.clone();
        self.update_status = UpdateStatus::Checking;
        let spawned = std::thread::Builder::new()
            .name("update-check-now".into())
            .spawn(move || {
                let outcome = job::check_for_update(&*source, env!("CARGO_PKG_VERSION"), None);
                if let Some(sink) = sink {
                    sink(ShellEvent::UpdateCheckedNow(outcome));
                }
            });
        match spawned {
            Ok(handle) => Some(handle),
            Err(err) => {
                self.update_status = UpdateStatus::Failed(err.to_string());
                None
            }
        }
    }

    /// Stores a Check now result as the status; publishes nothing.
    pub fn finish_check_now(&mut self, outcome: job::UpdateCheck) {
        use job::CheckFailure;
        self.update_status = match outcome {
            job::UpdateCheck::UpToDate => UpdateStatus::UpToDate,
            job::UpdateCheck::Newer { version, url } => UpdateStatus::Newer {
                version: version.to_string(),
                url,
            },
            job::UpdateCheck::Failed(CheckFailure::Source(reason)) => UpdateStatus::Failed(reason),
            job::UpdateCheck::Failed(other) => UpdateStatus::Failed(other.to_string()),
        };
    }

    /// Puts the About tab's update controls into one literal state -- `idle`,
    /// `checking`, `up-to-date`, `newer`, `skipped`, `failed` or `save-error`
    /// -- without a network request, running Check now against a canned
    /// release source for the states that show a result. Callers validate the
    /// name first; an unknown one leaves the controls idle.
    pub fn set_about_preview(&mut self, state: &str) -> Option<std::thread::JoinHandle<()>> {
        let make: fn() -> PreviewRelease = match state {
            "newer" | "skipped" => || PreviewRelease::new("999.0.0"),
            "up-to-date" => || PreviewRelease::new("0.0.1"),
            "checking" => PreviewRelease::slow,
            "failed" => PreviewRelease::failing,
            "save-error" => {
                self.updates_save_error = Some(
                    crate::settings::WriteError::CreateDir {
                        path: self.state.config_dir.clone().unwrap_or_default(),
                        source: std::io::ErrorKind::PermissionDenied.into(),
                    }
                    .to_string(),
                );
                return None;
            }
            _ => return None,
        };
        if state == "skipped" {
            self.updates.skipped_version = Some("999.0.0".to_owned());
        }
        self.set_release_source(Arc::new(move || Box::new(make())));
        self.check_for_updates_now()
    }

    /// Publishes the notice for a newer release; every other outcome is
    /// logged and dropped.
    pub fn finish_update_check(&mut self, outcome: job::UpdateCheck) {
        use job::UpdateCheck;
        match outcome {
            UpdateCheck::Newer { version, url } => {
                let mut record = Notification::new(
                    Kind::Info,
                    Source::Startup,
                    format!("FocusForge {version} is available"),
                    url.clone(),
                );
                record.url = Some(url);
                self.publish_notification(record);
            }
            UpdateCheck::UpToDate => tracing::debug!("update check: up to date"),
            UpdateCheck::Failed(reason) => tracing::debug!("update check failed: {reason}"),
        }
    }

    /// Stores a background write's outcome -- called once
    /// [`ShellEvent::DiagnosticsWriteFinished`] reaches the event loop,
    /// since the thread that produced it holds no lock on `self`.
    pub fn finish_bundle_write(&mut self, status: DiagnosticsStatus) {
        self.state.diagnostics.status = status;
        if status != DiagnosticsStatus::Written {
            return;
        }
        // A fresh destination for the next export, so a second click needs
        // no extra step. `default_file_name` is timestamped to the second,
        // so two writes started within the same second can still collide --
        // rare enough that landing on the ordinary existing-file state
        // (rather than keeping `Written`) is the whole answer.
        let fresh = self.default_destination();
        if fresh.exists() {
            self.state.diagnostics.status = DiagnosticsStatus::ExistingFile;
        }
        self.state.diagnostics.destination = fresh;
        // A bundle written from the window already marks the crashes it
        // packaged; dropping the notice's own snapshot means a user who
        // only ever bundles never sees it return for that evidence.
        for record in self.notifications.records_mut() {
            if let Some(crash) = record.crash.as_mut() {
                crash.ids.clear();
                crash.acknowledged = true;
                crash.error = None;
            }
        }
    }

    /// Stores a background scan's outcome, called once
    /// [`ShellEvent::DiagnosticsScanFinished`] arrives. Drops a report whose
    /// generation a later rescan has already superseded; otherwise refreshes
    /// the cached content height and scroll clamp via [`Self::diagnostics_view`].
    pub fn finish_manifest_scan(&mut self, generation: u64, scan: DiagnosticsScan) {
        if generation != self.state.diagnostics.scan_generation {
            return;
        }
        self.state.diagnostics.scan = Some((generation, scan));
        self.diagnostics_view();
    }

    /// Publishes one crash record for the unreported crash evidence in
    /// `data_dir`, or for crash reports that cannot be located or read (no
    /// data directory, or an unreadable crash directory); nothing for a clean
    /// start. Never fails the window's start-up. Called once at start;
    /// nothing re-scans mid-session.
    pub fn scan_crash_notice(&mut self) {
        let (ids, unavailable) = match &self.state.diagnostics.data_dir {
            Some(dir) => {
                let unreadable = focusforge_diagnostics::crash_dir(dir)
                    .read_dir()
                    .is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound);
                (
                    focusforge_diagnostics::crash_notice::unreported(dir),
                    unreadable,
                )
            }
            None => (Vec::new(), true),
        };
        let mut record = if unavailable {
            Notification::new(
                Kind::Crash,
                Source::Startup,
                "Crash reports unavailable",
                "Earlier crash reports can't be read.",
            )
        } else if ids.is_empty() {
            return;
        } else {
            Notification::new(
                Kind::Crash,
                Source::Startup,
                "Last session crashed",
                "FocusForge stopped unexpectedly last time.",
            )
        };
        record.crash = Some(CrashEvidence {
            reports: ids.len(),
            ids,
            unavailable,
            ..CrashEvidence::default()
        });
        self.publish_notification(record);
    }

    /// Marks the crash evidence of record `id` reported. A failed write
    /// keeps the evidence unreported and stores its error on the record.
    /// Viewing or timing out a record never calls this.
    pub fn acknowledge_crash(&mut self, id: u64) -> Result<(), String> {
        let data_dir = self.state.diagnostics.data_dir.clone();
        let Some(crash) = self
            .notifications
            .get_mut(id)
            .and_then(|record| record.crash.as_mut())
        else {
            return Ok(());
        };
        if crash.acknowledged || crash.ids.is_empty() {
            return Ok(());
        }
        let outcome = match data_dir {
            Some(dir) => focusforge_diagnostics::crash_notice::mark_reported(&dir, &crash.ids)
                .map_err(|e| e.to_string()),
            None => Err("no data directory is available".to_string()),
        };
        match outcome {
            Ok(()) => {
                crash.ids.clear();
                crash.acknowledged = true;
                crash.error = None;
                Ok(())
            }
            Err(error) => {
                crash.error = Some(error.clone());
                Err(error)
            }
        }
    }

    /// Acknowledges record `id` the way [`Self::acknowledge_crash`] does, then
    /// opens the settings modal on the diagnostics section, whether or not
    /// the mark succeeded. Returns the settings-open state the way
    /// [`Self::open_settings`] does, so a caller pushes it without a second
    /// lock.
    pub fn crash_diagnostics(&mut self, id: u64) -> bool {
        let _ = self.acknowledge_crash(id);
        let open = self.open_settings();
        self.select_settings_section(SettingsSection::Diagnostics);
        open
    }

    /// A press on the manifest scrollbar: on the thumb itself, grabs it at
    /// that point so a following drag tracks the pointer with no jump; on
    /// the bare track, jumps there, centring the thumb on the press and
    /// grabbing its centre for the drag that follows. `PointerKind::Move`
    /// is ignored -- it carries no motion, and ending the drag here would
    /// end it on its own first movement.
    pub fn manifest_scrollbar_pointer(&mut self, kind: PointerKind, mouse_y: f32) {
        match kind {
            PointerKind::Down => {
                let (thumb_top, thumb_height) = self.manifest_scrollbar_thumb();
                if mouse_y >= thumb_top && mouse_y < thumb_top + thumb_height {
                    self.state.diagnostics.manifest_scrollbar_drag = Some(mouse_y - thumb_top);
                } else {
                    let viewport_height = self.state.diagnostics.manifest_viewport_height.max(1.0);
                    let content_height = self.state.diagnostics.manifest_content_height;
                    let target_top = mouse_y - thumb_height / 2.0;
                    self.set_manifest_scroll(target_top * content_height / viewport_height);
                    self.state.diagnostics.manifest_scrollbar_drag = Some(thumb_height / 2.0);
                }
            }
            PointerKind::Up => self.state.diagnostics.manifest_scrollbar_drag = None,
            PointerKind::Move => {}
        }
    }

    /// The live manifest-scrollbar drag, if any: `mouse_y` minus the grab
    /// offset is the thumb's new top edge, converted back to a
    /// content-space offset the same way `manifest_scrollbar_thumb`
    /// converts the other way.
    pub fn manifest_scrollbar_dragged(&mut self, mouse_y: f32) {
        let Some(grab_offset) = self.state.diagnostics.manifest_scrollbar_drag else {
            return;
        };
        let viewport_height = self.state.diagnostics.manifest_viewport_height.max(1.0);
        let content_height = self.state.diagnostics.manifest_content_height;
        let target_top = mouse_y - grab_offset;
        self.set_manifest_scroll(target_top * content_height / viewport_height);
    }

    fn set_manifest_scroll(&mut self, offset_px: f32) {
        let content_height = self.state.diagnostics.manifest_content_height;
        let viewport_height = self.state.diagnostics.manifest_viewport_height;
        self.state.diagnostics.manifest_scroll_y =
            clamp_manifest_scroll(offset_px, content_height, viewport_height);
    }

    /// The manifest scrollbar thumb's current `(top, height)` in
    /// track-pixel space -- the same two formulas the scrollbar itself
    /// draws it with, so a press can tell the thumb from the bare track.
    fn manifest_scrollbar_thumb(&self) -> (f32, f32) {
        let content_height = self.state.diagnostics.manifest_content_height;
        let viewport_height = self.state.diagnostics.manifest_viewport_height;
        if content_height <= 0.0 {
            return (0.0, viewport_height);
        }
        let height = (viewport_height * viewport_height / content_height).max(16.0);
        let top = self.state.diagnostics.manifest_scroll_y * viewport_height / content_height;
        (top, height)
    }

    /// The manifest list's measured viewport height -- pushed once, when
    /// the panel is first constructed; re-clamps the scroll offset.
    pub fn set_manifest_viewport_height(&mut self, height: f32) {
        self.state.diagnostics.manifest_viewport_height = height.max(0.0);
        self.set_manifest_scroll(self.state.diagnostics.manifest_scroll_y);
    }

    /// Scrolls the manifest list by `delta_px`, clamped to its current
    /// content/viewport -- the wheel's own path, alongside the scrollbar's.
    pub fn manifest_scrolled(&mut self, delta_px: f32) {
        self.set_manifest_scroll(self.state.diagnostics.manifest_scroll_y + delta_px);
    }

    /// The manifest list's current scroll offset -- cheap to read after any
    /// of the methods above, since none of them touch the stored scan
    /// (unlike [`Self::diagnostics_view`], which re-clamps against it).
    pub fn manifest_scroll_offset(&self) -> f32 {
        self.state.diagnostics.manifest_scroll_y
    }

    /// The destination field's cursor moved to `cursor_x`, measured from
    /// the field's own unscrolled left edge; `viewport_width` is the
    /// field's currently visible width. Scrolls the field by the least
    /// amount needed to keep the cursor inside that width, the way a
    /// native single-line text input does.
    pub fn diagnostics_destination_cursor_moved(&mut self, cursor_x: f32, viewport_width: f32) {
        self.state.diagnostics.destination_scroll_x = clamp_field_scroll(
            cursor_x,
            self.state.diagnostics.destination_scroll_x,
            viewport_width,
        );
    }

    /// The destination field's current horizontal scroll offset -- cheap to
    /// read after [`Self::diagnostics_destination_cursor_moved`].
    pub fn diagnostics_destination_scroll_offset(&self) -> f32 {
        self.state.diagnostics.destination_scroll_x
    }

    /// Builds the diagnostics panel's whole view from the last completed
    /// scan and the destination state above -- a pure read that touches no
    /// directory, so it costs nothing on the main thread. Yields no rows and
    /// the loading note while no scan has reported for the current
    /// generation. Also refreshes the cached content height the scrollbar
    /// methods read, re-clamping the scroll offset against it.
    pub fn diagnostics_view(&mut self) -> DiagnosticsView {
        let current_generation = self.state.diagnostics.scan_generation;
        let loading = !matches!(
            &self.state.diagnostics.scan,
            Some((generation, _)) if *generation == current_generation
        );

        let (entries, note): (Vec<DiagnosticsEntryView>, Option<String>) = if loading {
            (Vec::new(), Some("Collecting…".to_string()))
        } else {
            let scan = &self
                .state
                .diagnostics
                .scan
                .as_ref()
                .expect("loading is false only when a scan is stored")
                .1;
            let note = (!scan.has_logs && !scan.has_crash_evidence)
                .then(|| "Nothing to include.".to_string());
            let entries = scan
                .entries
                .iter()
                .map(|entry| {
                    let not_redacted = !entry.redacted;
                    let value = if not_redacted {
                        format!("{} · private data", size_text(entry.bytes))
                    } else {
                        size_text(entry.bytes)
                    };
                    DiagnosticsEntryView {
                        name: entry.name.clone(),
                        value,
                        not_redacted,
                    }
                })
                .collect();
            (entries, note)
        };

        let (primary_label, message) = match self.state.diagnostics.status {
            DiagnosticsStatus::Idle => ("Create support file", String::new()),
            DiagnosticsStatus::ExistingFile => {
                ("Replace", "Replaces the existing file.".to_string())
            }
            DiagnosticsStatus::Writing => ("Writing…", String::new()),
            DiagnosticsStatus::Written => ("Create support file", "Saved.".to_string()),
            DiagnosticsStatus::Failed => (
                "Create support file",
                "Couldn't save the support file.".to_string(),
            ),
        };

        let content_height = manifest_content_height(entries.len(), note.is_some());
        self.state.diagnostics.manifest_content_height = content_height;
        self.set_manifest_scroll(self.state.diagnostics.manifest_scroll_y);

        DiagnosticsView {
            entries,
            note,
            include_minidumps: self.state.diagnostics.include_minidumps,
            destination: self.state.diagnostics.destination.display().to_string(),
            status: self.state.diagnostics.status,
            message,
            primary_label: primary_label.to_string(),
            busy: self.state.diagnostics.status == DiagnosticsStatus::Writing,
            loading,
            manifest_scroll_offset: self.state.diagnostics.manifest_scroll_y,
            manifest_content_height: content_height,
            destination_scroll_offset: self.state.diagnostics.destination_scroll_x,
        }
    }
}

/// `ShellGeometry.tab-pitch` (`crates/ui/ui/geometry.slint`): one tab plus its gap.
pub const TAB_PITCH: f32 = 228.0;
/// `ShellGeometry.tab-width` (`crates/ui/ui/geometry.slint`).
pub const TAB_WIDTH: f32 = 224.0;
/// `ShellGeometry.strip-box-width` (`crates/ui/ui/geometry.slint`): each scroll arrow
/// and "+".
pub const STRIP_BOX_WIDTH: f32 = 30.0;
/// `ShellGeometry.strip-box-gap` (`crates/ui/ui/geometry.slint`, `Theme.space-1`).
pub const STRIP_BOX_GAP: f32 = 4.0;

/// Whether `tab_count` tabs plus the trailing "+" outrun a tabs-region
/// `region_width` wide. The overflow layout reserves more room than this
/// (arrows beside the viewport), so the decision is taken against the
/// no-arrow layout alone and cannot flicker at the threshold.
pub fn tabs_overflow(tab_count: usize, region_width: f32) -> bool {
    tab_count as f32 * TAB_PITCH + STRIP_BOX_WIDTH > region_width
}

/// The scrolling viewport's width inside a tabs-region `region_width` wide:
/// the whole region without overflow; on overflow, the region less the left
/// arrow, the right arrow and the pinned "+", each with its box gap
/// (`crates/ui/ui/shell/tab_strip.slint`'s `tabs-viewport`).
pub fn tab_viewport_width(tab_count: usize, region_width: f32) -> f32 {
    if tabs_overflow(tab_count, region_width) {
        (region_width - 3.0 * (STRIP_BOX_WIDTH + STRIP_BOX_GAP)).max(0.0)
    } else {
        region_width
    }
}

/// The scrolling content's width: the tabs alone, first tab's left edge to
/// last tab's right edge -- "+" is pinned outside the viewport on overflow.
pub fn tab_content_width(tab_count: usize) -> f32 {
    (tab_count as f32 * TAB_PITCH - STRIP_BOX_GAP).max(0.0)
}

/// The largest offset that still fills the viewport: `content - viewport`,
/// or 0 when the content fits.
pub fn max_tab_scroll(content_width: f32, viewport_width: f32) -> f32 {
    (content_width - viewport_width).max(0.0)
}

/// `offset` clamped to `0 ..= max_tab_scroll(content, viewport)`.
pub fn clamp_tab_scroll(offset: f32, content_width: f32, viewport_width: f32) -> f32 {
    offset.clamp(0.0, max_tab_scroll(content_width, viewport_width))
}

/// The smallest change to `offset` that shows tab `index` whole in a
/// viewport `viewport_width` wide. Returns a clamped offset.
pub fn tab_scroll_into_view(
    offset: f32,
    index: usize,
    tab_count: usize,
    viewport_width: f32,
) -> f32 {
    let max = max_tab_scroll(tab_content_width(tab_count), viewport_width);
    let left = index as f32 * TAB_PITCH;
    let right = left + TAB_WIDTH;
    let mut s = offset.clamp(0.0, max);
    if right > s + viewport_width {
        s = right - viewport_width;
    }
    if left < s {
        s = left;
    }
    s.clamp(0.0, max)
}

/// The `ParamValues` map `section` mutates on this tab, `None` for a section
/// the panel does not have.
fn tab_values_mut<'a>(tab: &'a mut ProjectTab, section: &str) -> Option<&'a mut ParamValues> {
    match section {
        "prepare" | "finish" | settings_panel::ALIGN_SWITCH_SECTION => {
            Some(&mut tab.project_values)
        }
        "fuse" => Some(&mut tab.fuse_values),
        "align" => Some(&mut tab.align_values),
        _ => None,
    }
}

/// `"frame"` for exactly one, `"frames"` otherwise -- every card meta line's
/// own pluralization.
fn frame_word(count: usize) -> &'static str {
    if count == 1 { "frame" } else { "frames" }
}

/// `"1 checkpoint"` / `"N checkpoints"` -- the open card's meta line's own
/// wording for a non-zero count.
fn checkpoint_phrase(count: usize) -> String {
    let word = if count == 1 {
        "checkpoint"
    } else {
        "checkpoints"
    };
    format!("{count} {word}")
}

/// The local `HH:MM` a notification is stamped with.
fn local_now() -> String {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    checkpoints::local_hhmm(unix)
}

/// The staging key and the directory under `scratch_root` where the next
/// fused in-memory checkpoint on `tab` holds its files.
fn hold_dir_for(tab: &ProjectTab, scratch_root: &Path) -> (String, PathBuf) {
    let project_path = match &tab.project {
        GuiProject::Unsaved(group) => group.dir.join(format!("{}.ffp", group.name)),
        GuiProject::Opened(project) => project.path().to_path_buf(),
    };
    let staging_key = format!("{}-{:x}", tab.title, path_digest(&project_path));
    let hold_dir = scratch_root
        .join("held")
        .join(&staging_key)
        .join(format!("fused-{}", tab.checkpoint_count()));
    (staging_key, hold_dir)
}

/// Removes the directory `file` sits in, and the tab's directory above it
/// once that is empty.
fn remove_hold_dir_of(file: &Path) {
    if let Some(dir) = file.parent() {
        let _ = std::fs::remove_dir_all(dir);
        if let Some(tab_dir) = dir.parent() {
            // Fails, and so keeps the directory, while anything is left.
            let _ = std::fs::remove_dir(tab_dir);
        }
    }
}

/// Removes each held checkpoint's own directory.
fn remove_held(held: &[job::HeldCheckpoint]) {
    for checkpoint in held {
        remove_hold_dir_of(&checkpoint.composite);
    }
}

/// [`remove_held`] for every in-memory entry that keeps files: a fused
/// entry's planes.
fn remove_in_memory(entries: &[job::InMemoryCheckpoint]) {
    for entry in entries {
        match &entry.kind {
            job::InMemoryKind::Fused(held) => remove_hold_dir_of(&held.composite),
            job::InMemoryKind::Ops { .. } => {}
        }
    }
}

/// The selected row's own kind, algorithm, created-at, EXIF/ICC reference
/// index and composite description -- everything [`export_dialog_for`] and
/// [`export_source_for`] both need before either branches on whether the
/// tab has unsealed edits on top of it.
struct RowExportInfo {
    held: bool,
    /// An op-bearing in-memory row: exported from the edit
    /// session, never from a file.
    live: bool,
    algorithm: String,
    created_at: i64,
    reference: usize,
    description: String,
}

fn row_export_info(tab: &ProjectTab) -> Option<RowExportInfo> {
    let key = tab.selected_checkpoint.as_deref()?;
    let Some(index) = checkpoints::held_index(key) else {
        return saved_row_export_info(tab, key);
    };
    let entry = tab.held.get(index)?;
    let created_at = entry.created_at();
    if let Some(held) = fused_of(entry) {
        return Some(RowExportInfo {
            held: true,
            live: false,
            algorithm: held.algorithm.clone(),
            created_at,
            reference: held.align.as_ref().map_or(0, |a| a.reference),
            description: held.composite_description.clone(),
        });
    }
    let live = |algorithm: String, reference: usize, description: String| RowExportInfo {
        held: false,
        live: true,
        algorithm,
        created_at,
        reference,
        description,
    };
    match tab.resolve_row(key)? {
        RowBase::Held(base) => {
            let held = fused_of(tab.held.get(base)?)?;
            Some(live(
                held.algorithm.clone(),
                held.align.as_ref().map_or(0, |a| a.reference),
                held.composite_description.clone(),
            ))
        }
        RowBase::Saved(id) => {
            let info = saved_row_export_info(tab, &id)?;
            Some(live(info.algorithm, info.reference, info.description))
        }
    }
}

fn saved_row_export_info(tab: &ProjectTab, id: &str) -> Option<RowExportInfo> {
    let GuiProject::Opened(project) = &tab.project else {
        return None;
    };
    let checkpoint = project.history().get(id).ok()?;
    let record = project.fuse_state(id).ok()?;
    Some(RowExportInfo {
        held: false,
        live: false,
        algorithm: checkpoint.algorithm.clone(),
        created_at: checkpoint.created_at,
        reference: record.align.as_ref().map_or(0, |a| a.reference),
        description: record.composite.description.clone(),
    })
}

/// The export modal's own state for `tab`'s current position, `None` when
/// it has none.
fn export_dialog_for(tab: &ProjectTab, choice: &ExportChoice) -> Option<ExportDialog> {
    let editing = tab.edit.as_ref().is_some_and(|edit| edit.op_count() > 0);
    let info = row_export_info(tab)?;
    let kind = if editing {
        ExportKind::Live
    } else if info.live {
        ExportKind::HeldRetouch
    } else if info.held {
        ExportKind::Held
    } else {
        ExportKind::Saved
    };
    let algorithm = checkpoints::algorithm_label(&info.algorithm);
    let timestamp = checkpoints::local_date_and_time(info.created_at);
    Some(ExportDialog {
        tab_id: tab.id,
        context: export_copy_for(kind, &algorithm, &timestamp),
        stage: ExportStage::Ready,
        destination: None,
        choice: choice.clone(),
        open_menu: None,
    })
}

/// The worker's own export source for `tab`'s current position -- the
/// strokes not yet saved over the selected row's composite when the edit
/// session holds any op, otherwise the row itself, held or saved.
fn export_source_for(tab: &ProjectTab) -> Option<job::ExportSource> {
    let info = row_export_info(tab)?;
    if let Some(edit) = tab
        .edit
        .as_ref()
        .filter(|edit| edit.op_count() > 0 || info.live)
    {
        let (sources, registration) = tab.fused()?;
        let ops = edit.stack_ops();
        let names_checkpoint = ops.iter().any(|op| {
            matches!(
                op,
                job::Op::BrushStroke {
                    source: job::StrokeSource::Checkpoint(_),
                    ..
                }
            )
        });
        let project = match &tab.project {
            GuiProject::Opened(project) if names_checkpoint => Some(project.snapshot()),
            _ => None,
        };
        return Some(job::ExportSource::Pending {
            state: job::PendingState {
                composite: edit.composite.clone(),
                ops,
                sources,
                registration,
                reference: info.reference,
                description: info.description,
                held: tab.held.clone(),
                raw_precision: tab.raw_precision(),
            },
            project,
        });
    }
    if info.live {
        return None;
    }
    let key = tab.selected_checkpoint.as_deref()?;
    if info.held {
        let index = checkpoints::held_index(key)?;
        return Some(job::ExportSource::Held(
            fused_of(tab.held.get(index)?)?.clone(),
        ));
    }
    let GuiProject::Opened(project) = &tab.project else {
        return None;
    };
    Some(job::ExportSource::Saved {
        project: project.snapshot(),
        id: key.to_string(),
    })
}

/// The export save dialog's own starting point: `<project dir>/<tab
/// title>.<format's extension>` -- built from the tab's own title, not the
/// project file's name, so no extension of the identity path is ever
/// touched.
fn export_proposed_path(tab: &ProjectTab, format: ExportFormat) -> PathBuf {
    let dir = match &tab.project {
        GuiProject::Unsaved(group) => group.dir.clone(),
        GuiProject::Opened(project) => project
            .path()
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf),
    };
    dir.join(format!(
        "{}.{}",
        tab.title,
        crate::picker::default_extension(format)
    ))
}

/// Where saving a tab goes: straight to a file, or through the save dialog.
#[derive(Debug, Clone, PartialEq)]
pub enum SaveAsk {
    /// The tab's id and the file it rewrites -- an opened project's own.
    Write(u64, PathBuf),
    /// The tab's id and the path to propose for a never-saved tab.
    Ask(u64, PathBuf),
}

impl SaveAsk {
    /// The tab's id and its destination: `Write`'s file, or whatever `pick`
    /// answers to `Ask`'s proposal.
    fn answer(self, pick: impl FnOnce(&Path) -> Option<PathBuf>) -> (u64, Option<PathBuf>) {
        match self {
            Self::Write(id, path) => (id, Some(path)),
            Self::Ask(id, proposed) => (id, pick(&proposed)),
        }
    }
}

/// What the close guard's secondary answer needs next.
#[derive(Debug)]
pub enum GuardSecondary {
    /// Answered without a dialog; whether a run started.
    Done(bool),
    /// The close question: where the asking tab saves.
    Close(SaveAsk),
    /// The quit question: the proposed destination of each never-saved tab.
    Quit(Vec<(u64, PathBuf)>),
}

fn save_ask(tab: &ProjectTab) -> SaveAsk {
    match &tab.project {
        GuiProject::Opened(project) => SaveAsk::Write(tab.id, project.path().to_path_buf()),
        GuiProject::Unsaved(group) => {
            SaveAsk::Ask(tab.id, group.dir.join(format!("{}.ffp", group.name)))
        }
    }
}

/// `requests` answered in order by `pick`, up to the first decline.
fn answer_all(
    requests: Vec<(u64, PathBuf)>,
    pick: impl Fn(&Path) -> Option<PathBuf>,
) -> Vec<(u64, PathBuf)> {
    let mut chosen = Vec::new();
    for (id, proposed) in requests {
        match pick(&proposed) {
            Some(path) => chosen.push((id, path)),
            None => break,
        }
    }
    chosen
}

/// A path's own identity for a project or a card: an `Unsaved` tab's own
/// source folder, a sealed one's `.ffp` file -- what a later successful open
/// of the same path clears a failure card by.
fn project_identity_path(project: &GuiProject) -> PathBuf {
    match project {
        GuiProject::Unsaved(group) => group.dir.clone(),
        GuiProject::Opened(project) => project.path().to_path_buf(),
    }
}

/// The `Not a project` card for `path`: a skipped subfolder, or an
/// `Unreadable`/`NoReadableFrames` refusal.
fn not_a_project_card(path: PathBuf) -> FailureCard {
    let title = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    FailureCard {
        kind: FailureKind::NotAProject,
        path,
        title,
        stage: String::new(),
        reason: "No stack images in this folder.".to_string(),
        meta: String::new(),
    }
}

/// [`checkpoints::op_summary`] with "unsaved" after the first count:
/// "2 unsaved brush strokes".
fn unsaved_ops<'a>(ops: impl IntoIterator<Item = &'a job::Op>) -> String {
    let summary = checkpoints::op_summary(ops);
    match summary.split_once(' ') {
        Some((count, rest)) => format!("{count} unsaved {rest}"),
        None => summary,
    }
}

/// An open card's second meta line: `phase_line` (already rendered, e.g.
/// `"aligning, 3 of 8"` or `"fusing, 12 of 64 tiles"`) while a run is live
/// against this tab, otherwise the checkpoint count -- `"no checkpoint yet"`
/// at zero.
fn open_card_meta(frame_count: u32, checkpoints: usize, phase_line: Option<&str>) -> String {
    let frames = frame_word(frame_count as usize);
    if let Some(phase) = phase_line {
        return format!("{frame_count} {frames} · {phase}");
    }
    if checkpoints == 0 {
        return format!("{frame_count} {frames} · no checkpoint yet");
    }
    format!(
        "{frame_count} {frames} · {}",
        checkpoint_phrase(checkpoints)
    )
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use focusforge_core::io::test_frames::write_frame_with_capture_time;

    use super::{AppController, OpenOutcome, plain_cause};
    use crate::appearance_settings::{AppearanceSettings, SourcePresentation};
    use crate::source_previews::{
        PreviewError, PreviewPixels, PreviewRequest, PreviewReservation, PreviewSource,
        PreviewWorker,
    };

    fn frame_source(path: &Path) -> PreviewSource {
        PreviewSource::Frame(path.to_path_buf())
    }

    fn frame_path(request: &PreviewRequest) -> &Path {
        match &request.source {
            PreviewSource::Frame(path) => path,
            PreviewSource::Checkpoint { key, .. } => panic!("checkpoint request {key}"),
        }
    }

    fn install_blocked_preview_worker(
        controller: &mut AppController,
        blocked_path: PathBuf,
    ) -> (
        mpsc::Receiver<PathBuf>,
        mpsc::Sender<()>,
        mpsc::Receiver<PathBuf>,
    ) {
        controller.preview_requests.clear();
        controller.preview_budget_bytes = 0;
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let (completed_tx, completed_rx) = mpsc::channel();
        controller.previews = Some(PreviewWorker::new_with_renderer(Arc::new(
            move |source, _, _| {
                let PreviewSource::Frame(path) = source else {
                    return Err(PreviewError::Cancelled);
                };
                if *path != blocked_path {
                    return Err(PreviewError::Cancelled);
                }
                started_tx.send(path.to_path_buf()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
                completed_tx.send(path.to_path_buf()).unwrap();
                Ok((
                    PreviewPixels {
                        width: 1,
                        height: 1,
                        rgba: vec![0, 0, 0, 255],
                    },
                    PreviewReservation {
                        decoder_cache: 0,
                        read_scratch: 0,
                        band: 0,
                        accumulator: 0,
                        reduced_samples: 0,
                        result: 4,
                        resident_and_conversion: 8,
                        total: 12,
                        band_rows: 1,
                        step: 1,
                    },
                ))
            },
        )));
        (started_rx, release_tx, completed_rx)
    }

    fn wait_for_preview_quiescence(controller: &mut AppController) {
        while controller
            .previews
            .as_ref()
            .expect("controlled preview worker remains installed")
            .metrics()
            .active_workers
            != 0
        {
            controller.poll_source_previews();
            std::thread::yield_now();
        }
        controller.poll_source_previews();
    }

    fn cache_has_source(controller: &AppController, source: &Path) -> bool {
        controller
            .preview_cache
            .keys()
            .any(|request| frame_path(request) == source)
    }

    fn seal_project_with_sources(dir: &Path, sources: &[PathBuf]) -> PathBuf {
        use focusforge_core::io::{Rect, TiffSpec, TiffWriter};
        use focusforge_core::params::ParamValues;
        use focusforge_core::project::{Metrics, SealRequest, seal};
        use focusforge_core::zmap::{ZMapInfo, ZMapWriter};

        std::fs::create_dir_all(dir).unwrap();
        let composite = dir.join("composite.tif");
        let zmap = dir.join("zmap.tif");
        let full = Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        };
        let mut writer = TiffWriter::create(
            &composite,
            TiffSpec {
                width: 4,
                height: 4,
                samples_per_pixel: 3,
                description: Some("staged".to_string()),
            },
        )
        .unwrap();
        writer.write_tile(full, &[0u16; 4 * 4 * 3]).unwrap();
        writer.finish().unwrap();

        let mut map =
            ZMapWriter::create(&zmap, ZMapInfo::new(4, 4, sources.len() as u32).unwrap()).unwrap();
        map.write_tile(full, &[0u16; 4 * 4]).unwrap();
        map.finish().unwrap();

        let project_path = dir.join("test.ffp");
        seal(SealRequest {
            project_path: &project_path,
            staged_composite: &composite,
            staged_zmap: &zmap,
            sources,
            algorithm: "laplacian",
            params: &ParamValues::new(),
            align: None,
            registration: focusforge_core::align::Registration::default(),
            composite_description: "staged".to_string(),
            label: None,
            metrics: Metrics::default(),
        })
        .unwrap();
        project_path
    }

    #[test]
    fn plain_cause_drops_the_os_error_tail_and_a_closing_period() {
        assert_eq!(
            plain_cause("Permission denied (os error 13)"),
            "Permission denied"
        );
        assert_eq!(
            plain_cause("Access is denied. (os error 5)"),
            "Access is denied"
        );
        assert_eq!(
            plain_cause("expected value at line 1 column 1"),
            "expected value at line 1 column 1"
        );
        assert_eq!(
            plain_cause("unexpected end of file."),
            "unexpected end of file"
        );
        assert_eq!(plain_cause("odd (os error x)"), "odd (os error x)");
        assert_eq!(plain_cause("odd (os error )"), "odd (os error )");
    }

    #[test]
    fn a_removed_source_drops_its_blocked_preview_before_it_can_publish() {
        let root = std::env::temp_dir().join(format!(
            "focusforge-controller-preview-stale-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("source.tif");
        write_frame_with_capture_time(&source, 4, 4, Some("2026:08:29 10:00:00")).unwrap();
        let mut controller = AppController::new();
        controller
            .open_paths(std::slice::from_ref(&root))
            .expect("the source opens")
            .join()
            .expect("the open worker does not panic");
        assert!(matches!(
            controller.settle_open(),
            Some(OpenOutcome::Opened(_))
        ));
        controller.install_appearance(AppearanceSettings {
            presentation: SourcePresentation::ImageList,
            ..AppearanceSettings::default()
        });
        controller.set_images_viewport_height(120.0);

        let (started_rx, release_tx, completed_rx) =
            install_blocked_preview_worker(&mut controller, source.clone());
        controller.refresh_source_previews();
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            source,
            "the controlled worker owns the old source identity"
        );

        controller.remove_frame(0);
        release_tx.send(()).unwrap();
        assert_eq!(
            completed_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("the blocked renderer finishes before stale outcome polling"),
            source
        );
        wait_for_preview_quiescence(&mut controller);
        assert_eq!(controller.source_preview_snapshot().cache_entries, 0);
        assert!(controller.source_preview(&frame_source(&source)).is_none());
        assert!(!cache_has_source(&controller, &source));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn refresh_keeps_the_batch_in_flight_when_only_finished_rows_leave() {
        let root = std::env::temp_dir().join(format!(
            "focusforge-controller-preview-batch-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for index in 0..8 {
            write_frame_with_capture_time(
                &root.join(format!("{index:02}.tif")),
                4,
                4,
                Some("2026:08:29 10:00:00"),
            )
            .unwrap();
        }
        let mut controller = AppController::new();
        controller
            .open_paths(std::slice::from_ref(&root))
            .expect("the sources open")
            .join()
            .expect("the open worker does not panic");
        assert!(matches!(
            controller.settle_open(),
            Some(OpenOutcome::Opened(_))
        ));
        controller.install_appearance(AppearanceSettings {
            presentation: SourcePresentation::ImageList,
            ..AppearanceSettings::default()
        });
        controller.set_images_viewport_height(120.0);
        controller.images_viewport_scrolled(360.0);
        let (tab_id, frames) = {
            let tab = controller.state.active().expect("a tab is open");
            (tab.id, tab.frames.clone())
        };

        let (started_rx, release_tx, completed_rx) =
            install_blocked_preview_worker(&mut controller, frames[1].clone());
        controller.refresh_source_previews();
        assert_eq!(
            controller
                .preview_requests
                .iter()
                .map(|request| frame_path(request).to_path_buf())
                .collect::<Vec<_>>(),
            [3, 1, 2, 4, 5].map(|index| frames[index].clone()),
            "the visible row is first, then the rows above, then the rows below"
        );
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            frames[1],
            "the controlled worker reached the second row of the batch"
        );

        let request = |index: usize| super::PreviewRequest {
            tab_id,
            source: frame_source(&frames[index]),
        };
        let finished = request(3);
        controller.preview_cache.insert(
            finished,
            Arc::new(PreviewPixels {
                width: 1,
                height: 1,
                rgba: vec![0, 0, 0, 255],
            }),
        );
        controller.refresh_source_previews();
        assert_eq!(
            controller.preview_requests.len(),
            4,
            "the finished row leaves the pending list"
        );
        assert!(
            started_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "a refresh that only lost finished rows does not restart the batch"
        );
        release_tx.send(()).unwrap();
        completed_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the in-flight render completes");
        let worker = controller.previews.as_ref().unwrap();
        while worker.metrics().active_workers != 0 {
            std::thread::yield_now();
        }
        assert!(
            worker
                .drain()
                .iter()
                .any(|outcome| frame_path(&outcome.request) == frames[1] && outcome.result.is_ok()),
            "the render that was in flight is published, not cancelled"
        );

        // A window change cancels the batch again.
        let (started_rx, release_tx, completed_rx) =
            install_blocked_preview_worker(&mut controller, frames[1].clone());
        controller.refresh_source_previews();
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        controller.images_viewport_scrolled(720.0);
        release_tx.send(()).unwrap();
        completed_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the blocked render completes");
        let worker = controller.previews.as_ref().unwrap();
        while worker.metrics().active_workers != 0 {
            std::thread::yield_now();
        }
        assert!(
            worker
                .drain()
                .iter()
                .all(|outcome| frame_path(&outcome.request) != frames[1]),
            "a scroll that leaves the row cancels its render"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_tab_switch_drops_its_blocked_preview_before_it_can_publish() {
        let first = std::env::temp_dir().join(format!(
            "focusforge-controller-preview-tab-first-{}",
            std::process::id()
        ));
        let second = std::env::temp_dir().join(format!(
            "focusforge-controller-preview-tab-second-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&first);
        let _ = std::fs::remove_dir_all(&second);
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let source = first.join("first.tif");
        write_frame_with_capture_time(&source, 4, 4, Some("2026:08:29 10:00:00")).unwrap();
        write_frame_with_capture_time(
            &second.join("second.tif"),
            4,
            4,
            Some("2026:08:29 10:00:00"),
        )
        .unwrap();
        let mut controller = AppController::new();
        controller
            .open_paths(std::slice::from_ref(&first))
            .unwrap()
            .join()
            .unwrap();
        assert!(matches!(
            controller.settle_open(),
            Some(OpenOutcome::Opened(_))
        ));
        controller.install_appearance(AppearanceSettings {
            presentation: SourcePresentation::ImageList,
            ..AppearanceSettings::default()
        });
        controller.set_images_viewport_height(120.0);
        let (started_rx, release_tx, completed_rx) =
            install_blocked_preview_worker(&mut controller, source.clone());
        controller.refresh_source_previews();
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            source
        );

        controller
            .open_paths(std::slice::from_ref(&second))
            .unwrap()
            .join()
            .unwrap();
        assert!(matches!(
            controller.settle_open(),
            Some(OpenOutcome::Opened(_))
        ));
        controller.select_project(1);
        release_tx.send(()).unwrap();
        completed_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the switched-away renderer completes");
        wait_for_preview_quiescence(&mut controller);

        assert!(!cache_has_source(&controller, &source));
        assert!(controller.source_preview(&frame_source(&source)).is_none());
        let _ = std::fs::remove_dir_all(&first);
        let _ = std::fs::remove_dir_all(&second);
    }

    #[test]
    fn a_relink_drops_its_blocked_preview_before_it_can_publish() {
        let root = std::env::temp_dir().join(format!(
            "focusforge-controller-preview-relink-{}",
            std::process::id()
        ));
        let old_sources = root.join("old-sources");
        let new_sources = root.join("new-sources");
        let project_dir = root.join("project");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&old_sources).unwrap();
        std::fs::create_dir_all(&new_sources).unwrap();
        let old_source = old_sources.join("source.tif");
        write_frame_with_capture_time(&old_source, 4, 4, Some("2026:08:29 10:00:00")).unwrap();
        let project = seal_project_with_sources(&project_dir, std::slice::from_ref(&old_source));
        let new_source = new_sources.join("source.tif");
        std::fs::copy(&old_source, &new_source).unwrap();

        let mut controller = AppController::new();
        controller
            .open_paths(std::slice::from_ref(&project))
            .unwrap()
            .join()
            .unwrap();
        assert!(matches!(
            controller.settle_open(),
            Some(OpenOutcome::Opened(_))
        ));
        controller.install_appearance(AppearanceSettings {
            presentation: SourcePresentation::ImageList,
            ..AppearanceSettings::default()
        });
        controller.set_images_viewport_height(120.0);
        let (started_rx, release_tx, completed_rx) =
            install_blocked_preview_worker(&mut controller, old_source.clone());
        controller.refresh_source_previews();
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            old_source
        );

        std::fs::remove_dir_all(&old_sources).unwrap();
        let tab_id = controller.tab_id_at(0).unwrap();
        controller
            .locate_frames(crate::entry::LocateTarget::Tab(tab_id), new_sources.clone())
            .unwrap()
            .join()
            .unwrap();
        controller.settle_locate();
        release_tx.send(()).unwrap();
        completed_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the relinked-away renderer completes");
        wait_for_preview_quiescence(&mut controller);

        assert!(!cache_has_source(&controller, &old_source));
        assert!(
            controller
                .source_preview(&frame_source(&old_source))
                .is_none()
        );
        let panel = controller.images_panel();
        let row = panel.row_of_frame(0).expect("frame 0 is listed");
        assert_eq!(panel.rows[row].path, new_source);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn retry_keeps_the_original_host_cap_after_preview_reservation() {
        let root = std::env::temp_dir().join(format!(
            "focusforge-controller-retry-host-cap-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let first = root.join("first.tif");
        let second = root.join("second.tif");
        write_frame_with_capture_time(&first, 4, 4, Some("2026:08:29 10:00:00")).unwrap();
        write_frame_with_capture_time(&second, 4, 4, Some("2026:08:29 10:00:01")).unwrap();
        let mut controller = AppController::new();
        controller.set_scratch_root_for_test(root.join("scratch"));
        controller
            .open_paths(std::slice::from_ref(&root))
            .unwrap()
            .join()
            .unwrap();
        assert!(matches!(
            controller.settle_open(),
            Some(OpenOutcome::Opened(_))
        ));
        controller.set_align_algorithm("dummy-align");
        controller.set_host_memory_cap("1MiB");
        controller.set_published_preview_bytes(512 * 1024);
        std::fs::write(&second, b"not a tiff").unwrap();

        assert!(controller.start_fuse());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while controller.job_running() {
            controller.settle_job();
            assert!(
                std::time::Instant::now() < deadline,
                "the intentionally unreadable source must fail"
            );
            std::thread::yield_now();
        }
        assert!(matches!(
            controller.job_view().state,
            crate::job::RunState::Failed(_)
        ));
        assert_eq!(
            controller
                .state
                .active()
                .unwrap()
                .request
                .as_ref()
                .unwrap()
                .max_host_memory,
            Some(1024 * 1024),
            "the failed tab keeps its user-selected cap, not the first reduced worker allowance"
        );

        assert!(
            controller.retry_fuse(),
            "the retry subtracts retained previews from the original cap exactly once"
        );
        assert_eq!(
            controller
                .state
                .active()
                .unwrap()
                .request
                .as_ref()
                .unwrap()
                .max_host_memory,
            Some(1024 * 1024)
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while controller.job_running() {
            controller.settle_job();
            assert!(
                std::time::Instant::now() < deadline,
                "the retry must settle its same unreadable-source failure"
            );
            std::thread::yield_now();
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_preview_notice_without_a_rig_event_counts_as_a_change() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut controller = AppController::new();
        controller.take_live_stack();
        assert!(!controller.poll_rig());
        let before = controller.notifications().len();

        let live = controller.state.live_stack.as_mut().expect("the tab is on");
        live.hold_diverged_preview(&dir.path().join("live"), "b.tif");
        assert!(
            controller.poll_rig(),
            "the window has to hear of the notice"
        );
        assert_eq!(controller.notifications().len(), before + 1);
        assert!(!controller.poll_rig(), "told once");
    }

    #[test]
    fn rejected_drop_files_raise_one_notice_per_run() {
        use focusforge_capture::folder_watch::Rejected;
        use focusforge_capture::sequencer::Event;

        use crate::notifications::{Kind, Source};

        let folder = std::env::temp_dir();
        let entry = |name: &str, reason: &str| {
            Event::Rejected(Rejected {
                path: if name.is_empty() {
                    folder.clone()
                } else {
                    folder.join(name)
                },
                reason: reason.to_string(),
            })
        };
        let summary = "2 files were already in the folder and are ignored";
        let mut controller = AppController::new();
        let before = controller.notifications().len();

        // The files already there are expected: they raise nothing by themselves.
        controller.rig_run_event_for_test(entry("", summary));
        assert_eq!(controller.notifications().len(), before);
        controller.end_rejection_notice();
        assert_eq!(controller.notifications().len(), before);

        controller.rig_run_event_for_test(entry("", summary));
        controller.rig_run_event_for_test(entry(
            "IMG_1.CR3",
            "captured at 14:02:11.300, outside 14:05:00.000 \u{b1} 1.500 s",
        ));
        assert_eq!(controller.notifications().len(), before + 1);
        let first = &controller.notifications()[before];
        assert_eq!((first.kind, first.source), (Kind::Warning, Source::Run));
        assert_eq!(first.title, "Some frames were not used");
        assert_eq!(
            first.message,
            format!(
                "IMG_1.CR3: captured at 14:02:11.300, outside 14:05:00.000 \u{b1} 1.500 s. \
                 2 older files are ignored."
            )
        );
        let unread = controller.unread_notifications();

        controller.rig_run_event_for_test(entry("IMG_2.CR3", "no capture time"));
        controller.rig_run_event_for_test(entry("IMG_3.CR3", "no capture time"));
        assert_eq!(
            controller.notifications().len(),
            before + 1,
            "one record per run"
        );
        assert_eq!(controller.unread_notifications(), unread);
        let message = &controller.notifications()[before].message;
        assert!(message.starts_with("IMG_1.CR3: "), "{message}");
        assert!(message.contains("2 older files are ignored."), "{message}");
        assert!(
            message.ends_with(" 3 files so far."),
            "the files already there are not counted: {message}"
        );

        controller.end_rejection_notice();
        controller.rig_run_event_for_test(entry("IMG_4.CR3", "no capture time"));
        assert_eq!(
            controller.notifications().len(),
            before + 2,
            "a second run, a second record"
        );
        assert_eq!(
            controller.notifications()[before + 1].message,
            "IMG_4.CR3: no capture time."
        );
    }
}

#[cfg(test)]
mod landing_tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use focusforge_core::display::{PreviewKind, PreviewKinds, StagePreview};
    use focusforge_core::io::test_frames::write_frame_with_capture_time;
    use focusforge_core::pipeline::StageObserver;

    use super::{AppController, Landing, OpenOutcome, RowPlanes};
    use crate::job::{GuiObserver, HeatRamp, JobControl, Rect, RunState, StageImage, StageView};

    const FADE: Duration = Duration::from_millis(400);

    fn observer(heat: bool) -> GuiObserver {
        let observer = GuiObserver::with_previews(
            PreviewKinds {
                aligned_frame: false,
                composite: true,
                heat,
            },
            HeatRamp::default(),
        );
        let extent = Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 2,
        };
        let tiles: Arc<[Rect]> = Arc::from(vec![
            Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
            Rect {
                x: 2,
                y: 0,
                width: 2,
                height: 2,
            },
        ]);
        for (kind, value) in [(PreviewKind::Composite, 90), (PreviewKind::Heat, 200)] {
            observer.preview(&StagePreview {
                kind,
                width: 4,
                height: 2,
                rgba: [value, value, value, 255].repeat(8),
                extent,
                tiles: Arc::clone(&tiles),
            });
        }
        observer.previews_delivered();
        observer
    }

    fn fused() -> RunState {
        RunState::Fused {
            at: "10:00".into(),
            unaligned: 0,
        }
    }

    /// A landing at `t0` whose last tile fused at `t0`.
    fn landing(heat: bool, t0: Instant) -> Landing {
        Landing::after(Some(7), &fused(), &observer(heat), t0).expect("a fused run with a mosaic")
    }

    fn image(view: Option<StageView>) -> StageImage {
        match view {
            Some(StageView::Picture(image)) => image,
            other => panic!("expected the mosaic, got {other:?}"),
        }
    }

    #[test]
    fn the_mosaic_stays_until_the_composite_is_drawn_then_fades() {
        for heat in [true, false] {
            let t0 = Instant::now();
            let mut landing = landing(heat, t0);
            for later in [Duration::ZERO, Duration::from_secs(10)] {
                let shown = image(landing.view(t0 + later));
                assert!(!shown.fading, "heat {heat}: undrawn composite, {later:?}");
            }
            let drawn = t0 + Duration::from_millis(100);
            landing.drawn = Some(drawn);
            assert!(image(landing.view(drawn)).fading);
            assert!(image(landing.view(drawn + FADE - Duration::from_millis(1))).fading);
            let gone = landing.view(drawn + FADE);
            if heat {
                assert!(matches!(gone, Some(StageView::Inset { fading: false, .. })));
            } else {
                assert_eq!(gone, None, "no heat leaves nothing once the mosaic is gone");
            }
        }
    }

    #[test]
    fn the_inset_fades_from_its_deadline_and_is_gone_a_fade_later() {
        let t0 = Instant::now();
        let mut landing = landing(true, t0);
        landing.drawn = Some(t0 + Duration::from_millis(100));
        let until = landing.until;
        assert_eq!(until, t0 + crate::job::INSET_AFTER_FUSION);

        assert!(matches!(
            landing.view(until - Duration::from_millis(1)),
            Some(StageView::Inset { fading: false, .. })
        ));
        assert!(matches!(
            landing.view(until),
            Some(StageView::Inset { fading: true, .. })
        ));
        assert!(matches!(
            landing.view(until + FADE - Duration::from_millis(1)),
            Some(StageView::Inset { fading: true, .. })
        ));
        assert_eq!(landing.view(until + FADE), None);

        // The composite not drawn yet: the mosaic stays, the inset is gone.
        landing.drawn = None;
        let late = image(landing.view(until + FADE));
        assert!(late.inset.is_none() && late.inset_fading && !late.fading);
    }

    #[test]
    fn the_landing_ends_when_both_fades_have_run() {
        let t0 = Instant::now();
        let mut landing = landing(true, t0);
        let end = landing.until + FADE;
        assert!(!landing.finished(end, true), "the composite is not drawn");
        assert!(landing.finished(end, false), "the pane's tab was left");
        landing.drawn = Some(t0 + Duration::from_millis(100));
        assert!(!landing.finished(end - Duration::from_millis(1), true));
        assert!(landing.finished(end, true));
    }

    #[test]
    fn cancel_failure_and_a_run_without_a_mosaic_leave_no_landing() {
        let t0 = Instant::now();
        let observer = observer(true);
        for state in [
            RunState::Idle,
            RunState::Cancelling,
            RunState::Failed("unreadable frame".into()),
        ] {
            assert!(Landing::after(Some(7), &state, &observer, t0).is_none());
        }
        assert!(Landing::after(None, &fused(), &observer, t0).is_none());
        assert!(Landing::after(Some(7), &fused(), &GuiObserver::new(), t0).is_none());
    }

    #[test]
    fn a_run_subscribes_to_heat_only_while_the_setting_is_on() {
        let mut controller = AppController::new();
        assert!(controller.preview_kinds().heat);
        controller.set_sharpness_heatmap(false);
        let kinds = controller.preview_kinds();
        assert!(!kinds.heat);
        assert!(kinds.aligned_frame && kinds.composite);
    }

    #[test]
    fn a_refused_composite_row_keeps_the_stage_card_off_the_pane() {
        let root = std::env::temp_dir().join(format!(
            "focusforge-controller-stage-card-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for name in ["first.tif", "second.tif"] {
            write_frame_with_capture_time(&root.join(name), 4, 4, Some("2026:08:29 10:00:00"))
                .unwrap();
        }
        let mut controller = AppController::new();
        controller.set_scratch_root_for_test(root.join("scratch"));
        controller
            .open_paths(std::slice::from_ref(&root))
            .unwrap()
            .join()
            .unwrap();
        assert!(matches!(
            controller.settle_open(),
            Some(OpenOutcome::Opened(_))
        ));
        let id = controller.state.active().unwrap().id;
        controller.job.control = Some(JobControl::new());
        controller.job.observer = Some(Arc::new(GuiObserver::new()));
        controller.job.tab_id = Some(id);

        let now = Instant::now();
        assert!(matches!(
            controller.stage_view(now),
            Some(StageView::Placeholder { .. })
        ));
        controller.state.active_mut().unwrap().row_planes = Some(RowPlanes::Refused(vec![
            "Cannot show this position.".into(),
        ]));
        assert_eq!(controller.stage_view(now), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
