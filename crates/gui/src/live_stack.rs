// SPDX-License-Identifier: GPL-3.0-only

//! The Live stack tab: a capture tab kept beside the project tabs, at most
//! one per window.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use focusforge_capture::AxisCapabilities;
use focusforge_capture::coverage::FocusGap;
use focusforge_capture::reshoot::{self, PassReport, RESHOOT_PARAMS};
use focusforge_capture::run_folder::{RunScan, UnfinishedRun};
use focusforge_capture::search::NoRange;
use focusforge_capture::second_axis::{
    COUNT_ID, Plan, PlanError, SECOND_AXIS_PARAMS, STEP_ID, check_plan,
};
use focusforge_capture::sequencer::{self, SEQUENCER_PARAMS, Start};
use focusforge_capture::setup::JogError;
use focusforge_core::algorithm::AlgorithmError;
use focusforge_core::algorithm::AlignStatus;
use focusforge_core::align::{DivergenceReason, Transform};
use focusforge_core::fuse::{FoldAlignment, FoldReport, LiveDepthMap, LiveFold};
use focusforge_core::gpu::AlignBackend;
use focusforge_core::io::{FrameError, open_frame_set};
use focusforge_core::params::{ParamDesc, ParamKind, ParamValue, ParamValues, ParamViolation};
use focusforge_core::project::capture_log::ShotRecord;
use focusforge_core::registry;
use focusforge_core::step_plan::frame_count;
use focusforge_core::tile::plan::DEFAULT_TILE_SIZE;
use focusforge_core::tile::{HostBudget, Rect, ScratchDir};
use focusforge_core::zmap::source_color;

use crate::calculator::{FieldView, decimal_point, duration, trimmed};
use crate::diagnostics::measurement_scope;
use crate::notifications::{Kind, Notification, Source};
use crate::rig::{
    self, CaptureDelivery, CaptureRequest, CaptureRun, CaptureState, MoveReport, RigStatus, Sweep,
    SweepState,
};
use crate::settings_panel::violation_text;
use crate::texts::{Text, TextKey};
use crate::viewport::{PaneDraw, PaneRect, Viewport};

/// The tab strip title of the Live stack tab.
pub(crate) const TAB_TITLE: TextKey = TextKey::LiveStackTitle;

/// The TIMING fields, in display order.
const TIMING_IDS: [&str; 3] = ["settle_s", "post_shot_s", "frame_timeout_s"];

/// One of the three RANGE fields, or of the search card's From (`Start`),
/// To (`End`) and Step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeField {
    Start,
    End,
    Step,
}

/// A RANGE or search card field as typed.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RangeFieldView {
    pub text: String,
    /// Holds text that is not a finite number, or a step that is not
    /// positive.
    pub invalid: bool,
}

/// The Find range row and its search card.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FindRangeView {
    /// Why the row is greyed: the connected rig has no frame source; `None`
    /// otherwise.
    pub refusal: Option<Text>,
    /// The connected rig has a frame source: the row takes input.
    pub available: bool,
    /// The card stands in the row's place: it was opened, and the rig can
    /// sweep or its last sweep failed.
    pub open: bool,
    /// `idle`, `running`, `proposed` or `refused`.
    pub state: &'static str,
    pub from: RangeFieldView,
    pub to: RangeFieldView,
    pub step: RangeFieldView,
    /// All three fields parse and the connected rig is free to sweep.
    pub search_enabled: bool,
    /// `Searching <k> of <n>`; `None` while idle, and for a sweep refused before
    /// it had positions.
    pub swept: Option<Text>,
    /// `k / n`.
    pub fraction: f32,
    /// `subject in <m> positions`; `None` unless a range is proposed.
    pub subject: Option<Text>,
    /// `<a> → <b> mm`, in sweep direction; empty unless a range is proposed.
    pub proposal: String,
    /// Why the sweep was refused, failed or proposes no range.
    pub error: Option<Text>,
}

/// One TURNTABLE field.
#[derive(Debug, Clone, PartialEq)]
pub struct TurntableFieldView {
    pub id: String,
    pub label: String,
    pub text: String,
    /// Holds a refused entry, or a value the plan is refused for.
    pub invalid: bool,
}

/// The TURNTABLE section.
#[derive(Debug, Clone, PartialEq)]
pub struct TurntableView {
    /// `Travel <lo> to <hi> <unit>`, or that the travel is unknown.
    pub caption: Text,
    /// The unit name the second axis reports.
    pub unit: String,
    /// Start, step and positions.
    pub fields: Vec<TurntableFieldView>,
    /// Up to four second-axis values, otherwise `<first> … <last> <unit>`;
    /// empty for a count of 0.
    pub stacks_at: String,
    /// Why an entry or the plan is refused; `None` otherwise.
    pub error: Option<Text>,
    /// How many stacks the plan shoots; `None` for a count of 0 or a refusal.
    pub stacks: Option<u32>,
}

/// The rig status block at the bottom of the dock.
#[derive(Debug, Clone, PartialEq)]
pub struct InfoView {
    /// `0.000 mm`; `— mm` while no rig is connected or the read failed. While
    /// the rail moves it is the position read before the move.
    pub position: String,
    /// `Counted` for a rail that counts its steps, empty words for one that
    /// reports its position; `None` without a rig.
    pub chip: Option<Text>,
    pub connected: bool,
    /// `<n>`, or `<m> × <n>` with a second-axis plan of `m` stacks.
    pub frames: String,
    /// `≈ <d> s` over all stacks.
    pub duration: String,
    /// `|End − Start|` as `0.000 mm`; `— mm` until both parse.
    pub depth_range: String,
    /// Why the plan has no frames: an empty or invalid entry, or an end
    /// outside the rig's reported travel; `None` while it has frames.
    pub plan_error: Option<Text>,
}

/// Everything the Settings tab, the toolbar and the Next run card show.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveSettingsView {
    pub start: RangeFieldView,
    pub end: RangeFieldView,
    pub step: RangeFieldView,
    /// The muted line under Step; `None` unless the connected rig reports no
    /// travel.
    pub step_caption: Option<Text>,
    pub info: InfoView,
    pub find_range: FindRangeView,
    /// `None` unless the connected rig reports a second axis.
    pub turntable: Option<TurntableView>,
    /// The TIMING fields as (parameter id, field).
    pub timing: Vec<(String, FieldView)>,
    pub reshoot_label: String,
    pub reshoot_passes: i64,
    pub reshoot_can_decrement: bool,
    pub reshoot_can_increment: bool,
    /// The Align frames switch.
    pub align_frames: bool,
    /// The output folder's path as chosen or typed.
    pub output_folder: String,
    /// Why no capture can save into it; `None` when one can.
    pub output_folder_refusal: Option<Text>,
    /// A capture can save into it and it does not exist yet.
    pub output_folder_missing: bool,
    /// Next run as (label, value); empty while no rig is connected and the
    /// range is not valid.
    pub summary: Vec<(Text, Text)>,
}

/// The Live stack tab's per-shoot state.
#[derive(Debug, Default)]
pub struct LiveStack {
    start: String,
    end: String,
    step: String,
    timing: Entries,
    second_axis: Entries,
    find_range_open: bool,
    /// The search card's From, To and Step as typed.
    find_from: String,
    find_to: String,
    find_step: String,
    reshoot_passes: i64,
    /// A preview started from here on aligns its frames.
    align_frames: bool,
    output_folder: PathBuf,
    /// The unfinished runs under the output folder, as read at the last
    /// [`Self::refresh_folder`].
    unfinished: Vec<UnfinishedRun>,
    /// What the last scan of the output folder read, so an unchanged run's
    /// log is not parsed again.
    scan: RunScan,
    /// The output folder passes its refusal check and does not exist yet, as
    /// read at the last [`Self::refresh_folder`].
    folder_missing: bool,
    /// The jog bar's Fine choice.
    jog_fine: bool,
    /// The jog bar's Go to mode; Set otherwise.
    jog_goto: bool,
    /// The ends whose go-to was refused, each with the travel it was refused
    /// against; a RANGE edit clears them.
    goto_refused: Vec<(RangeField, (i64, i64))>,
    /// The latest refusal on the bar's row, with its travel; a later move
    /// replaces it.
    goto_refusal: Option<(Text, (i64, i64))>,
    /// The last move the bar sent.
    jog_motion: Option<JogMotion>,
    /// Stop was pressed during the last move.
    jog_stopping: bool,
    /// The canvas's view of the preview.
    pub(crate) viewport: Option<Viewport>,
    /// The live stack of the run's frames; `None` before a run, and for a rig
    /// without a frame source.
    preview: Option<LivePreview>,
    /// The last frame handed to the preview.
    latest_frame: Option<PathBuf>,
    /// The preview's [`LivePlanes::writes`] and whether it had stopped, as
    /// last reported.
    seen: (u64, bool),
    /// Whether this run's diverged-frame and lost-device notices were taken.
    told: (bool, bool),
}

impl LiveStack {
    /// Starts a capture run's preview: [`Self::start_preview`], with this
    /// run's notices not told yet.
    pub(crate) fn start_run(&mut self, preview: Option<LivePreview>) {
        self.told = (false, false);
        self.start_preview(preview);
    }

    /// Replaces the preview and its latest frame.
    pub(crate) fn start_preview(&mut self, preview: Option<LivePreview>) {
        self.preview = preview;
        self.latest_frame = None;
        self.seen = (0, false);
    }

    /// Hands the preview `frames` a stack logged earlier, as one batch, the
    /// last of them becoming the latest frame. Without a preview nothing
    /// happens.
    pub(crate) fn fold_logged(&mut self, frames: Vec<PathBuf>) {
        if let Some(preview) = &self.preview {
            self.latest_frame = frames.last().cloned();
            preview.push(frames);
        }
    }

    pub(crate) fn preview(&self) -> Option<&LivePreview> {
        self.preview.as_ref()
    }

    pub(crate) fn latest_frame(&self) -> Option<&Path> {
        self.latest_frame.as_deref()
    }

    /// The notices the preview's folds earned that this run has not told yet:
    /// the first frame that did not register, and a lost GPU device. Each comes
    /// once until [`Self::start_run`].
    pub(crate) fn take_notices(&mut self) -> Vec<Notification> {
        let Some(preview) = &self.preview else {
            return Vec::new();
        };
        let (first_diverged, device_lost) = {
            let state = lock(&preview.state);
            (state.first_diverged.clone(), state.device_lost)
        };
        let mut notices = Vec::new();
        if let (false, Some(frame)) = (self.told.0, first_diverged) {
            self.told.0 = true;
            let frame = frame.to_string_lossy();
            let mut notice = Notification::new(
                Kind::Warning,
                Source::Run,
                Text::new(TextKey::PreviewFrameNotAligned),
                Text::new(TextKey::PreviewShowsUnaligned),
            );
            notice.frame = Some(frame.into_owned());
            notices.push(notice);
        }
        if device_lost && !self.told.1 {
            self.told.1 = true;
            notices.push(Notification::new(
                Kind::Warning,
                Source::Run,
                Text::new(TextKey::PreviewSlower),
                Text::new(TextKey::GraphicsCardStopped),
            ));
        }
        for notice in &mut notices {
            notice.project_title = Some(Text::new(TAB_TITLE));
        }
        notices
    }

    /// The cells of `run`'s latest check where `draw` shows them in `pane`;
    /// none while the preview is stopped or absent. When `labelled`, each gap
    /// with a cell in the pane is named at the first such cell.
    pub(crate) fn gap_marks(
        &self,
        run: &CaptureRun,
        pane: PaneRect,
        draw: PaneDraw,
        labelled: bool,
    ) -> GapMarks {
        let mut marks = GapMarks::default();
        let preview = self.preview.as_ref().filter(|preview| !preview.stopped());
        let (Some(preview), Some(report)) = (preview, &run.report) else {
            return marks;
        };
        let (left, top, width, height) = draw.src;
        let (x, y, w, h) = draw.dst;
        let (sx, sy) = (
            f64::from(w) / f64::from(width),
            f64::from(h) / f64::from(height),
        );
        let place = |(l, t, r, b): (f64, f64, f64, f64)| {
            (
                x + ((l - f64::from(left)) * sx) as f32,
                y + ((t - f64::from(top)) * sy) as f32,
                ((r - l) * sx) as f32,
                ((b - t) * sy) as f32,
            )
        };
        for (index, gap) in report.gaps.iter().enumerate() {
            let Some(map) = preview.gap_map(gap, &run.shots) else {
                continue;
            };
            let color = gap_color(index, report.gaps.len());
            let first = marks.cells.len();
            let cells = gap.cells.iter();
            marks.cells.extend(
                cells
                    .filter_map(|&cell| mapped_bounds(&map, cell))
                    .map(|bounds| GapCell {
                        rect: place(bounds),
                        color,
                    }),
            );
            let shown = marks.cells[first..].iter().find(|cell| {
                let (x, y, width, height) = cell.rect;
                x < pane.width && y < pane.height && x + width > 0.0 && y + height > 0.0
            });
            if let (true, Some(&anchor)) = (labelled, shown) {
                marks.labels.push(GapLabel {
                    anchor,
                    top: 0.0,
                    number: index + 1,
                    words: gap_words(gap, true),
                });
            }
        }
        place_chips(&mut marks.labels, pane.width);
        marks
    }

    /// Hands what the run delivered to the preview, each stack's frames in
    /// one batch, a new stack getting a `fresh` preview, told whether to
    /// align. True when the latest frame or the written planes changed, or the
    /// preview stopped. Without a preview nothing is taken.
    pub(crate) fn take_deliveries(
        &mut self,
        delivered: Vec<CaptureDelivery>,
        fresh: impl Fn(bool) -> LivePreview,
    ) -> bool {
        let mut changed = false;
        let mut batch = Vec::new();
        for delivery in delivered {
            if self.preview.is_none() {
                break;
            }
            match delivery {
                CaptureDelivery::Frame(path) => {
                    self.latest_frame = Some(path.clone());
                    batch.push(path);
                    changed = true;
                }
                CaptureDelivery::NewStack => {
                    batch.clear();
                    self.start_preview(Some(fresh(self.align_frames)));
                    changed = true;
                }
            }
        }
        if let Some(preview) = &mut self.preview {
            preview.push(batch);
        }
        let now = (
            self.preview()
                .and_then(LivePreview::planes)
                .map_or(0, |planes| planes.writes),
            self.preview().is_some_and(LivePreview::stopped),
        );
        changed |= now != self.seen;
        self.seen = now;
        changed
    }
}

/// The composite and Z-Map a live preview wrote last.
#[derive(Debug, Clone, PartialEq)]
pub struct LivePlanes {
    pub composite: PathBuf,
    pub zmap: PathBuf,
    /// How many frames are folded into the pair.
    pub frames: usize,
    /// How many pairs the preview has written, this one included.
    pub writes: u64,
    pub width: u32,
    pub height: u32,
}

/// What a preview's worker thread shares with the window.
#[derive(Debug, Default)]
struct PreviewState {
    planes: Option<LivePlanes>,
    /// Batches pushed that no write covers yet.
    unwritten: usize,
    /// Why a failure ended the preview; the last planes stay.
    failed: Option<String>,
    /// Each folded frame's `FoldReport::transform` and `alignment`, by file
    /// name.
    warps: HashMap<OsString, (Transform, FoldAlignment)>,
    /// The first folded frame that failed to register.
    first_diverged: Option<OsString>,
    /// Alignment lost its GPU device and went on on the CPU.
    device_lost: bool,
}

impl PreviewState {
    /// Keeps what `report`, the fold of the frame file `name`, says about it.
    fn record(&mut self, name: &OsStr, report: &FoldReport) {
        self.warps
            .insert(name.to_owned(), (report.transform, report.alignment));
        if matches!(
            report.alignment,
            FoldAlignment::Solved(AlignStatus::Diverged(_))
        ) && self.first_diverged.is_none()
        {
            self.first_diverged = Some(name.to_owned());
        }
        self.device_lost |= report.device_lost.is_some();
    }
}

/// Why a live preview ended.
#[derive(Debug, thiserror::Error)]
enum PreviewError {
    #[error("{}: {source}", .path.display())]
    Frame {
        path: PathBuf,
        source: Box<FrameError>,
    },
    #[error(
        "{}: {width} x {height} with {samples} samples per pixel, unlike the stack",
        .path.display()
    )]
    Unlike {
        path: PathBuf,
        width: u32,
        height: u32,
        samples: u32,
    },
    #[error(transparent)]
    Fold(#[from] AlgorithmError),
}

fn lock(state: &Mutex<PreviewState>) -> MutexGuard<'_, PreviewState> {
    // Every update is a single assignment, so a poisoned state is still whole.
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The gap cells over the Composite pane and the labels naming their gaps.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GapMarks {
    pub cells: Vec<GapCell>,
    pub labels: Vec<GapLabel>,
}

/// One cell of a gap.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GapCell {
    /// `(x, y, width, height)` in the pane's logical px.
    pub rect: (f32, f32, f32, f32),
    pub color: [u8; 3],
}

/// A gap's number and words at one of its cells.
#[derive(Debug, Clone, PartialEq)]
pub struct GapLabel {
    pub anchor: GapCell,
    /// The chip's top edge in the pane's logical px.
    pub top: f32,
    /// The gap's place in the report, from 1.
    pub number: usize,
    pub words: Text,
}

/// What the capture run has shot of its current stack.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameList {
    /// `n of N` of a run still short of its end, `n` of a finished one.
    pub count: Text,
    /// `Pass p`: the pass under way, or the last frame's; none before the
    /// first shot.
    pub note: Option<Text>,
    /// In shot order.
    pub rows: Vec<FrameRow>,
}

/// One shot of the list.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameRow {
    pub name: Text,
    /// The rail position the shot reported.
    pub rail: String,
    /// The shot's palette colour along the planned frames.
    pub color: [u8; 3],
    /// One per gap of the latest check that this position ends.
    pub flags: Vec<GapFlag>,
    /// Why no frame arrived, or that the preview shows it unaligned; none for
    /// any other frame.
    pub warning: Option<Text>,
}

/// The number and colour of one gap.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GapFlag {
    /// The gap's place in the report, from 1.
    pub number: usize,
    pub color: [u8; 3],
}

/// The card over the dock's tabs: the running pass or plan position, or what
/// the run ended with.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RunCard {
    pub heading: Option<Text>,
    /// `""`, `"check"` or `"flag"`.
    pub icon: &'static str,
    pub title: Option<Text>,
    /// The title reports progress.
    pub progress: bool,
    /// A finished plan's line per position, over `lines`, in a scroll area of
    /// their own.
    pub positions: Vec<Text>,
    /// Paragraphs over the rows.
    pub lines: Vec<Text>,
    pub rows: Vec<CardRow>,
    /// How many of `rows` show without scrolling.
    pub rows_shown: usize,
    /// Paragraphs under the rows.
    pub closing: Vec<Text>,
}

/// A one-line row of a run card.
#[derive(Debug, Clone, PartialEq)]
pub enum CardRow {
    /// Names the plan position whose open gaps follow.
    Heading(Text),
    /// Why one of the gaps above cannot be shot.
    Note(Text),
    /// An open gap: its number and colour, and its rail interval.
    Gap { flag: GapFlag, range: Text },
}

/// Gap rows a card shows before it scrolls.
const CARD_GAPS: usize = 4;

/// `run`'s card; `None` before a run, in a single stack's main pass and once a
/// setting changed after the run. A stopped or failed run's card names Resume
/// when `resumable`, that is when the toolbar offers it.
pub(crate) fn run_card(run: &CaptureRun, resumable: bool) -> Option<RunCard> {
    if run.card_retired {
        return None;
    }
    match run.state {
        CaptureState::Idle | CaptureState::Refused => None,
        CaptureState::Running | CaptureState::Paused => progress_card(run),
        CaptureState::Stopped | CaptureState::Failed => Some(kept_card(run, resumable)),
        CaptureState::Finished => Some(finished_card(run)),
    }
}

/// The rail positions in millimetres, comma-separated.
fn positions_mm(positions_nm: &[i64]) -> String {
    let at: Vec<_> = positions_nm
        .iter()
        .map(|&nm| reshoot::exact_mm(nm))
        .collect();
    at.join(", ")
}

/// A re-shoot pass in words: what its check found, then what the pass shot.
/// A check that only missed frames says nothing about gaps.
fn pass_text(report: &PassReport) -> Text {
    let found = report.gaps.len();
    let missed = report.missing_nm.len();
    let gaps = (found > 0 || missed == 0).then(|| Text::new(TextKey::LivePassGaps).count(found));
    let found = match (gaps, missed) {
        (Some(gaps), 0) => gaps,
        (Some(gaps), n) => Text::new(TextKey::LivePassGapsMissing).text(gaps).count(n),
        (None, n) => Text::new(TextKey::LivePassMissing).count(n),
    };
    let pass = |key| Text::new(key).value(report.pass.to_string()).text(found);
    if report.targets_nm.is_empty() {
        pass(TextKey::LivePassNothingToShoot)
    } else {
        pass(TextKey::LivePassReshot).value(positions_mm(&report.targets_nm))
    }
}

/// How the coverage check ended, in words.
fn verdict_text(coverage: &reshoot::Coverage) -> Text {
    if coverage.complete() {
        return Text::new(if coverage.passes.is_empty() {
            TextKey::LiveNoGaps
        } else if coverage.passes.iter().all(|pass| pass.gaps.is_empty()) {
            TextKey::LiveAllFrames
        } else {
            TextKey::LiveGapsClosed
        });
    }
    let shot = coverage
        .passes
        .iter()
        .filter(|pass| !pass.targets_nm.is_empty())
        .count();
    match coverage.missing_nm.len() {
        0 => Text::new(TextKey::LiveGapsRemainAfter).count(shot),
        n => {
            let after = Text::new(TextKey::LiveAfterPasses).count(shot);
            let key = if coverage.remaining.is_empty() {
                TextKey::LivePositionsMissing
            } else {
                TextKey::LiveGapsRemainMissing
            };
            Text::new(key).text(after).count(n)
        }
    }
}

/// The positions still without a frame; `None` when there is none.
fn missing_text(coverage: &reshoot::Coverage) -> Option<Text> {
    (!coverage.missing_nm.is_empty())
        .then(|| Text::new(TextKey::LiveStillMissing).value(positions_mm(&coverage.missing_nm)))
}

fn progress_card(run: &CaptureRun) -> Option<RunCard> {
    if let (Some(_), Some(report)) = (run.reshoot_pass(), &run.report) {
        return Some(RunCard {
            heading: Some(Text::new(TextKey::Reshoot)),
            icon: "flag",
            title: Some(pass_text(report)),
            progress: true,
            ..RunCard::default()
        });
    }
    let (index, count) = run.position?;
    let (value, unit) = &run.axis_value;
    let title = Text::new(TextKey::LiveStackAt)
        .value((index + 1).to_string())
        .value(count.to_string())
        .value(value.to_string())
        .value(unit);
    Some(RunCard {
        heading: Some(Text::new(TextKey::Turntable)),
        title: Some(title),
        ..RunCard::default()
    })
}

/// A stopped or failed run; a second-axis plan counts all its positions.
fn kept_card(run: &CaptureRun, resumable: bool) -> RunCard {
    let (kept, planned) =
        plan_frames(run).unwrap_or_else(|| (run.shots.len(), planned_frames(run)));
    let title = Text::new(TextKey::LiveFramesKept)
        .value(kept.to_string())
        .count(planned);
    RunCard {
        heading: Some(Text::new(TextKey::LiveLastRun)),
        title: Some(title),
        lines: resumable
            .then(|| Text::new(TextKey::LiveResumeNote))
            .into_iter()
            .collect(),
        ..RunCard::default()
    }
}

/// That gap `number` is too narrow for the rail to shoot into.
fn too_narrow_note(number: usize) -> Text {
    Text::new(TextKey::LiveGapTooNarrow).value(number.to_string())
}

fn finished_card(run: &CaptureRun) -> RunCard {
    let mut card = RunCard {
        heading: Some(Text::new(TextKey::LiveLastRun)),
        ..RunCard::default()
    };
    // Whether a check left gaps open that no pass was allowed to shoot.
    let mut unshot = false;
    if let Some((_, count)) = run.position {
        for index in 0..count {
            // Whether a re-shoot pass ran and whether any check flagged a
            // gap, then the gaps and the number of positions left open.
            let check = match run.stacks.iter().find(|stack| stack.0 == index) {
                Some((_, _, outcome)) => outcome.coverage.as_ref().map(|c| {
                    let flagged = c.passes.iter().any(|pass| !pass.gaps.is_empty());
                    let missing = c.missing_nm.len();
                    (!c.passes.is_empty(), flagged, &c.remaining[..], missing)
                }),
                None => run.earlier_checks.get(&index).map(|(report, flagged)| {
                    let missing = report.missing_nm.len();
                    (report.pass > 1, *flagged, &report.gaps[..], missing)
                }),
            };
            let (outcome, gaps, missing) = match check {
                None => (TextKey::LiveStackCompleted, &[][..], 0),
                Some((reshot, flagged, gaps, missing)) => {
                    let open = !gaps.is_empty();
                    let outcome = position_outcome(run.passes, reshot, flagged, open, missing);
                    (outcome, gaps, missing)
                }
            };
            unshot |= run.passes == 0 && (!gaps.is_empty() || missing > 0);
            let number = (index + 1).to_string();
            let line = Text::new(outcome)
                .value(number.as_str())
                .value(count.to_string())
                .count(missing);
            card.positions.push(line);
            if !gaps.is_empty() {
                let heading = Text::new(TextKey::LiveStackHeading).value(number);
                card.rows.push(CardRow::Heading(heading));
                card.rows.extend(gap_rows(gaps));
                let notes =
                    too_narrow(gaps, run.min_step_nm).map(|n| CardRow::Note(too_narrow_note(n)));
                card.rows.extend(notes);
            }
        }
    } else if let Some((_, _, outcome)) = run.stacks.first() {
        let done = Text::new(TextKey::LiveShotsDone).count(outcome.summary.total);
        card.closing.push(done);
        if let Some(coverage) = &outcome.coverage {
            let open = !coverage.remaining.is_empty();
            let missing = missing_text(coverage);
            unshot = run.passes == 0 && !coverage.complete();
            card.icon = if coverage.complete() { "check" } else { "flag" };
            let none_shot = coverage
                .passes
                .iter()
                .all(|pass| pass.targets_nm.is_empty());
            card.title = Some(if missing.is_none() && unshot {
                Text::new(TextKey::LiveGapsFound)
            } else if missing.is_none() && open && none_shot {
                Text::new(TextKey::LiveGapsRemain)
            } else {
                verdict_text(coverage)
            });
            if let Some(pass) = coverage.passes.last() {
                card.closing.push(pass_text(pass));
                let notes = too_narrow(&coverage.remaining, run.min_step_nm).map(too_narrow_note);
                card.closing.extend(notes);
            }
            card.closing.extend(missing);
            card.rows.extend(gap_rows(&coverage.remaining));
        }
    }
    if unshot {
        card.lines.push(Text::new(TextKey::LiveNothingReshot));
    }
    let fourth_gap = card
        .rows
        .iter()
        .enumerate()
        .filter(|(_, row)| matches!(row, CardRow::Gap { .. }))
        .nth(CARD_GAPS - 1);
    card.rows_shown = fourth_gap.map_or(card.rows.len(), |(index, _)| index + 1);
    card
}

/// How one position of a second-axis plan ended, with `passes` re-shoot passes
/// allowed; short enough for a one-line card row.
fn position_outcome(
    passes: u32,
    reshot: bool,
    flagged: bool,
    open: bool,
    missing: usize,
) -> TextKey {
    match (open, missing) {
        (true, 0) if passes == 0 => TextKey::LiveStackGapsReported,
        (true, 0) => TextKey::LiveStackGapsRemain,
        (true, _) => TextKey::LiveStackGapsMissing,
        (false, 0) if !reshot => TextKey::LiveStackNoGaps,
        (false, 0) if flagged => TextKey::LiveStackGapsClosed,
        (false, 0) => TextKey::LiveStackAllFrames,
        (false, _) => TextKey::LiveStackFramesMissing,
    }
}

/// The numbers, from 1 in report order, of the `gaps` the rail cannot move
/// into.
fn too_narrow(gaps: &[FocusGap], min_step_nm: Option<u64>) -> impl Iterator<Item = usize> + '_ {
    let narrow = move |gap| {
        let gap = std::slice::from_ref(gap);
        !reshoot::plan_pass(gap, &[], min_step_nm, 1).1.is_empty()
    };
    let numbered = gaps.iter().enumerate();
    numbered
        .filter(move |&(_, gap)| narrow(gap))
        .map(|(index, _)| index + 1)
}

/// One row per gap, numbered and coloured in report order.
fn gap_rows(gaps: &[FocusGap]) -> impl Iterator<Item = CardRow> + '_ {
    gaps.iter().enumerate().map(|(index, gap)| CardRow::Gap {
        flag: GapFlag {
            number: index + 1,
            color: gap_color(index, gaps.len()),
        },
        range: gap_words(gap, false),
    })
}

/// The frame of the first of `shots` at `position_nm` that has one.
fn frame_at<'a>(
    mut shots: impl Iterator<Item = &'a ShotRecord>,
    position_nm: i64,
) -> Option<&'a str> {
    shots.find_map(|shot| {
        shot.frame
            .as_deref()
            .filter(|_| shot.reported_nm == position_nm)
    })
}

/// The frames of a run short of its end: those shot, and the targets the pass
/// under way has still to shoot.
fn planned_frames(run: &CaptureRun) -> usize {
    run.shots.len().saturating_sub(run.done) + run.total
}

/// The frames a second-axis plan has behind it and holds in all; `None`
/// outside a plan. A position's stack counts whole once its first check is in,
/// whatever its re-shoot passes shoot.
fn plan_frames(run: &CaptureRun) -> Option<(usize, usize)> {
    let (index, count) = run.position?;
    let stack = run.report.as_ref().map_or(run.done, |_| run.per_stack);
    Some((index * run.per_stack + stack, count * run.per_stack))
}

/// `run`'s shots; one without a frame file is named by its place, from 1.
pub(crate) fn frame_list(
    run: &CaptureRun,
    diverged: impl Fn(&str) -> Option<DivergenceReason>,
) -> FrameList {
    let gaps = run.report.as_ref().map_or(&[][..], |report| &report.gaps);
    let planned = planned_frames(run);
    let rows: Vec<FrameRow> = run
        .shots
        .iter()
        .enumerate()
        .map(|(index, shot)| {
            let ends = |(a, b): (i64, i64)| a == shot.reported_nm || b == shot.reported_nm;
            let flags = gaps
                .iter()
                .enumerate()
                .filter(|(_, gap)| gap.positions_nm.is_some_and(ends))
                .map(|(index, _)| GapFlag {
                    number: index + 1,
                    color: gap_color(index, gaps.len()),
                })
                .collect();
            let unnamed = || Text::new(TextKey::LiveShotName).value((index + 1).to_string());
            let unaligned = || {
                shot.frame
                    .as_deref()
                    .and_then(&diverged)
                    .map(|_| Text::new(TextKey::LiveNotAligned))
            };
            let warning = run
                .missed
                .get(&index)
                .map(|detail| Text::new(TextKey::LiveNoFrameArrived).value(detail))
                .or_else(unaligned);
            FrameRow {
                name: shot.frame.as_deref().map_or_else(unnamed, Text::plain),
                rail: format!("{} mm", millimetres(shot.reported_nm as f64 / 1_000_000.0)),
                color: crate::job::source_color(index as u16, planned as u32),
                flags,
                warning,
            }
        })
        .collect();
    let shot = run.shots.len();
    let count = if run.state == CaptureState::Finished {
        Text::plain(shot.to_string())
    } else {
        Text::new(TextKey::StepOf)
            .value(shot.to_string())
            .value(planned.to_string())
    };
    let pass = run.reshoot_pass().or_else(|| Some(run.shots.last()?.pass));
    let note = pass.map(|pass| Text::new(TextKey::LivePass).value(pass.to_string()));
    FrameList { count, note, rows }
}

/// A gap label chip's height, as the pane draws it.
const CHIP_HEIGHT: f32 = 20.0;
/// The gap between a chip and what lies above or below it, and between a chip
/// and the pane's side edges.
const CHIP_GAP: f32 = 4.0;
const CHIP_EDGE: f32 = 8.0;
/// The lower edge of the pane's name label.
const PANE_LABEL_BOTTOM: f32 = 32.0;

/// Sets each label's top: above its cell, never above the pane's name label,
/// and moved down by a chip's height while it would cover an earlier one.
fn place_chips(labels: &mut [GapLabel], pane_width: f32) {
    let mut placed: Vec<(f32, f32, f32)> = Vec::new();
    for label in labels {
        // The width is estimated at 7 px a character of the English words,
        // which errs wide, so a chip moves down rather than overlaps.
        let digits = label.number.to_string().len();
        let fixed = if label.words.key == TextKey::LiveGapFrames {
            "frames  to ".len()
        } else {
            " to  mm".len()
        };
        let values = label.words.values.iter().map(|value| value.chars().count());
        let width = 28.0 + 7.0 * (digits + fixed + values.sum::<usize>()) as f32;
        let (x, y, ..) = label.anchor.rect;
        let left = x.min(pane_width - width - CHIP_EDGE).max(CHIP_EDGE);
        let mut top = (y - CHIP_HEIGHT - CHIP_GAP).max(PANE_LABEL_BOTTOM + CHIP_GAP);
        while placed
            .iter()
            .any(|&(l, r, t)| left < r && left + width > l && (top - t).abs() < CHIP_HEIGHT)
        {
            top += CHIP_HEIGHT;
        }
        placed.push((left, left + width, top));
        label.top = top;
    }
}

/// The colour of gap `gap` (from 0, in report order) among `gaps`: the source
/// palette handed out from its two halves in turn, so that neighbouring gaps
/// lie far apart on the hue wheel.
pub fn gap_color(gap: usize, gaps: usize) -> [u8; 3] {
    let slot = gap / 2 + gap % 2 * gaps.div_ceil(2);
    source_color(u16::try_from(slot).unwrap_or(u16::MAX), gaps as u32)
}

/// The bounds of `cell`'s corners mapped through `map`, as `(left, top, right,
/// bottom)`; `None` for a corner past the map's horizon.
fn mapped_bounds(map: &Transform, cell: Rect) -> Option<(f64, f64, f64, f64)> {
    let (left, top) = (f64::from(cell.x), f64::from(cell.y));
    let (right, bottom) = (left + f64::from(cell.width), top + f64::from(cell.height));
    let corners = [(left, top), (right, top), (left, bottom), (right, bottom)];
    let start = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    corners.into_iter().try_fold(start, |bounds, (x, y)| {
        let (x, y) = map.map_point(x, y)?;
        Some((
            bounds.0.min(x),
            bounds.1.min(y),
            bounds.2.max(x),
            bounds.3.max(y),
        ))
    })
}

/// A gap's rail interval, or its frames where the rail's positions are unknown,
/// worded for a pane's `label` or for a run card's row.
fn gap_words(gap: &FocusGap, label: bool) -> Text {
    let mm = |nm: i64| millimetres(nm as f64 / 1_000_000.0);
    let frames = |key| {
        Text::new(key)
            .value(gap.frames.0.to_string())
            .value(gap.frames.1.to_string())
    };
    match gap.positions_nm {
        Some((a, b)) if label => Text::new(TextKey::LiveGapSpan).value(mm(a)).value(mm(b)),
        Some((a, b)) => Text::plain(format!("{} \u{2013} {} mm", mm(a), mm(b))),
        None if label => frames(TextKey::LiveGapFrames),
        None => frames(TextKey::LiveGapFrameRange),
    }
}

/// A live focus-map stack grown on its own thread and written to a scratch
/// folder that lasts as long as this value.
#[derive(Debug)]
pub(crate) struct LivePreview {
    batches: mpsc::Sender<Vec<PathBuf>>,
    state: Arc<Mutex<PreviewState>>,
    worker: thread::JoinHandle<()>,
    align: bool,
}

/// The accelerator an aligning preview offers its registrations to: what a
/// job's align stage gets under the same GPU setting, and none when the
/// preview does not align.
pub(crate) fn preview_align_backend(
    align: bool,
    gpu: bool,
    max_vram: Option<u64>,
) -> Option<&'static dyn AlignBackend> {
    let aligner = registry::default_align().expect("an aligner is registered");
    crate::job::align_accelerator(aligner.id(), align && gpu, max_vram)
        .map(|lazy| lazy as &'static dyn AlignBackend)
}

/// The time after a write at which the next folded frame is written even while
/// frames still wait. A write takes at most about 15 % of the worker's time at
/// 45 MP on an Intel UHD 620 (1.6 s write, 4.7 s fold).
const LIVE_WRITE_INTERVAL: Duration = Duration::from_secs(5);

impl LivePreview {
    /// A preview over a new folder under `root`, opening frames within
    /// `budget` and, with `align`, aligning each to the first, offering the
    /// registration's large solves to `align_backend`.
    pub(crate) fn new(
        root: PathBuf,
        budget: HostBudget,
        align: bool,
        align_backend: Option<&'static dyn AlignBackend>,
    ) -> Self {
        Self::spawn(
            root,
            budget,
            align,
            align_backend,
            LIVE_WRITE_INTERVAL,
            || {},
        )
    }

    /// A preview whose worker folds nothing before the returned sender sends,
    /// and writes `interval` after each write.
    #[cfg(test)]
    fn held(root: PathBuf, budget: HostBudget, interval: Duration) -> (Self, mpsc::Sender<()>) {
        let (release, gate) = mpsc::channel();
        let wait = move || gate.recv().expect("the test releases the worker");
        (
            Self::spawn(root, budget, false, None, interval, wait),
            release,
        )
    }

    /// [`Self::new`] with `start` run on the worker before its first fold.
    fn spawn(
        root: PathBuf,
        budget: HostBudget,
        align: bool,
        align_backend: Option<&'static dyn AlignBackend>,
        interval: Duration,
        start: impl FnOnce() + Send + 'static,
    ) -> Self {
        let (batches, inbox) = mpsc::channel();
        let state = Arc::new(Mutex::new(PreviewState::default()));
        let shared = Arc::clone(&state);
        let worker = thread::Builder::new()
            .name("live-preview".to_string())
            .spawn(move || {
                // Dropped, and so removed, only once the channel closes: the
                // window may hold the planes of a failed preview open.
                let folder = ScratchDir::create_in(&root);
                start();
                let result = match &folder {
                    Ok(folder) => fold_batches(
                        folder.path(),
                        budget,
                        align,
                        align_backend,
                        interval,
                        &inbox,
                        &shared,
                    )
                    .map_err(|err| err.to_string()),
                    Err(err) => Err(err.to_string()),
                };
                if let Err(error) = result {
                    tracing::error!("the live preview stopped: {error}");
                    lock(&shared).failed = Some(error);
                    inbox.iter().for_each(drop);
                }
            })
            .expect("the live preview thread spawns");
        Self {
            batches,
            state,
            worker,
            align,
        }
    }

    pub(crate) fn aligns(&self) -> bool {
        self.align
    }

    /// Queues `frames` to be folded in order; returns at once.
    pub(crate) fn push(&self, frames: Vec<PathBuf>) {
        if frames.is_empty() {
            return;
        }
        lock(&self.state).unwritten += 1;
        // A send fails only once the worker is gone, which `busy` sees.
        let _ = self.batches.send(frames);
    }

    pub(crate) fn planes(&self) -> Option<LivePlanes> {
        lock(&self.state).planes.clone()
    }

    /// Why the folded frame `frame` failed to register; `None` for any other
    /// outcome and for a frame not folded yet.
    pub(crate) fn diverged(&self, frame: &str) -> Option<DivergenceReason> {
        match lock(&self.state).warps.get(OsStr::new(frame))?.1 {
            FoldAlignment::Solved(AlignStatus::Diverged(reason)) => Some(reason),
            _ => None,
        }
    }

    /// The map from `gap`'s cells, which are in its frames' own pixels, to the
    /// preview's: the inverse of the earlier frame's alignment, `None` until
    /// that frame of `shots` is folded.
    fn gap_map(&self, gap: &FocusGap, shots: &[ShotRecord]) -> Option<Transform> {
        if !self.align {
            return Some(Transform::identity());
        }
        let (earlier, _) = gap.positions_nm?;
        // Of several shots at one position, the last is next to the gap.
        let frame = frame_at(shots.iter().rev(), earlier)?;
        lock(&self.state)
            .warps
            .get(OsStr::new(frame))?
            .0
            .inverse()
            .ok()
    }

    /// Whether a failure ended the preview; its last planes stay.
    pub(crate) fn stopped(&self) -> bool {
        lock(&self.state).failed.is_some() || self.worker.is_finished()
    }

    /// Whether a pushed batch still waits for its write.
    pub(crate) fn busy(&self) -> bool {
        let state = lock(&self.state);
        state.unwritten > 0 && state.failed.is_none() && !self.worker.is_finished()
    }
}

/// Folds every batch of `batches` into one live stack and writes it into
/// `folder` after the first frame, `interval` after each write and once no
/// frame waits. Each write takes new file names, since the window maps the
/// planes it shows. A frame that does not open or does not match the first
/// one's size is an error.
fn fold_batches(
    folder: &Path,
    budget: HostBudget,
    align: bool,
    align_backend: Option<&'static dyn AlignBackend>,
    interval: Duration,
    batches: &mpsc::Receiver<Vec<PathBuf>>,
    state: &Mutex<PreviewState>,
) -> Result<(), PreviewError> {
    // Unset values fold with the method's defaults.
    let values = ParamValues::new();
    let pair = |n: u64| {
        (
            folder.join(format!("composite-{n}.tif")),
            folder.join(format!("zmap-{n}.tif")),
        )
    };
    let mut stack: Option<LiveFold> = None;
    let mut writes = 0;
    let mut last_write: Option<Instant> = None;
    let mut waiting: VecDeque<PathBuf> = VecDeque::new();
    while let Ok(first) = batches.recv() {
        let mut taken = 1;
        waiting.extend(first);
        while let Some(path) = waiting.pop_front() {
            let opened = match open_frame_set(std::slice::from_ref(&path), budget) {
                Ok(opened) => opened,
                Err(source) => {
                    let source = Box::new(source);
                    return Err(PreviewError::Frame { path, source });
                }
            };
            let (width, height) = opened.reader.dimensions();
            let samples = opened.reader.frame(0).samples_per_pixel;
            let fold = match &mut stack {
                Some(fold) => fold,
                empty => {
                    let live =
                        LiveDepthMap::new(width, height, samples, &values, DEFAULT_TILE_SIZE)?;
                    empty.insert(LiveFold::new(live, align).with_align_backend(align_backend))
                }
            };
            let live = fold.live();
            if (live.dimensions(), live.samples_per_pixel()) != ((width, height), samples) {
                return Err(PreviewError::Unlike {
                    path,
                    width,
                    height,
                    samples,
                });
            }
            let report = {
                let _fold = measurement_scope("gui_live_fold");
                fold.fold(opened.reader)?
            };
            if let Some(name) = path.file_name() {
                lock(state).record(name, &report);
            }
            if waiting.is_empty() {
                for batch in batches.try_iter() {
                    taken += 1;
                    waiting.extend(batch);
                }
            }
            let dry = waiting.is_empty();
            if !dry && last_write.is_some_and(|at| at.elapsed() < interval) {
                continue;
            }
            let live = fold.live();
            writes += 1;
            let (composite, zmap) = pair(writes);
            {
                let _write = measurement_scope("gui_live_write");
                live.write(&composite, Some(&zmap))?;
            }
            last_write = Some(Instant::now());
            let (width, height) = live.dimensions();
            let planes = LivePlanes {
                composite,
                zmap,
                frames: live.frame_count(),
                writes,
                width,
                height,
            };
            remove_stale_planes(folder, writes);
            let mut state = lock(state);
            state.planes = Some(planes);
            if dry {
                state.unwritten -= taken;
            }
        }
    }
    Ok(())
}

/// Removes every plane pair older than the two newest of `writes` made, best
/// effort: a pair still mapped stays until a later write.
fn remove_stale_planes(folder: &Path, writes: u64) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let number = name
            .to_str()
            .and_then(|name| {
                name.strip_prefix("composite-")
                    .or_else(|| name.strip_prefix("zmap-"))
            })
            .and_then(|name| name.strip_suffix(".tif"))
            .and_then(|number| number.parse::<u64>().ok());
        if number.is_some_and(|number| number + 1 < writes) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// A move the jog bar sends to the rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JogMotion {
    /// −1 for Back, 1 for Forward.
    Jog {
        direction: i64,
        step_nm: u64,
    },
    GoTo(RangeField, i64),
}

/// The connected rig as the tab shows it.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct AxisState {
    pub position_nm: Option<i64>,
    /// The chip beside the position, as [`InfoView::chip`] shows it.
    pub provenance: Option<Text>,
    pub travel_nm: Option<(i64, i64)>,
    pub moving: bool,
    pub last_move: MoveReport,
    pub frame_source: bool,
    pub second_axis: Option<AxisCapabilities>,
    /// A sweep for the capture range or a capture run, a paused one included,
    /// holds the rail.
    pub sweeping: bool,
}

/// Everything the jog bar shows.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct JogBarView {
    /// A rig is connected and no move, sweep or capture runs: Back, Forward,
    /// Coarse | Fine and the mode menu take input.
    pub idle: bool,
    /// A sweep or a capture runs: every control but Stop is greyed.
    pub sweeping: bool,
    /// A move runs: Stop takes input.
    pub moving: bool,
    /// The running move, `Moving back 100 µm` or `Stopping…` after Stop, or
    /// the running sweep, `Searching, swept 3 of 6` or `Stopping…`; `None`
    /// while idle.
    pub motion: Option<Text>,
    /// `Coarse 100 µm` and `Fine 2 µm`; `None` while the tab is not open.
    pub coarse_label: Option<Text>,
    pub fine_label: Option<Text>,
    pub fine: bool,
    pub goto_mode: bool,
    /// Go to can be chosen: Start or End parses.
    pub goto_available: bool,
    pub start_enabled: bool,
    pub end_enabled: bool,
    /// The axis stands on that end in Go to mode.
    pub start_current: bool,
    pub end_current: bool,
    /// The raised-step note.
    pub note: Option<Text>,
    /// The refused go-to or the refused or failed move.
    pub error: Option<Text>,
}

impl JogBarView {
    /// The one message the bottom bar draws for the rail, with its tone: the
    /// running move or sweep, else the refusal, else the note; `None` without
    /// any.
    pub(crate) fn message(&self) -> (Option<&Text>, &'static str) {
        if let Some(motion) = &self.motion {
            (Some(motion), "busy")
        } else if let Some(error) = &self.error {
            (Some(error), "failure")
        } else {
            (self.note.as_ref(), "info")
        }
    }
}

/// The capture run as the toolbar, the Live stack tab's badge and the bottom
/// bar show it.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureView {
    /// Which buttons the toolbar holds: `idle` (Start capture), `running`,
    /// `paused`, `stopping` or `resumable` (Resume).
    pub toolbar: &'static str,
    /// `Shot n of N` of a running, paused, stopped or failed run, with the
    /// re-shoot pass and the second axis's position it is in.
    pub shot: Option<Text>,
    /// Why Resume is greyed in `resumable`; empty while it takes input.
    pub resume_reason: Option<Text>,
    /// Why the last start was refused.
    pub error: Option<Text>,
    /// The tab badge, `n / N`, over every position of a second axis plan;
    /// empty where `shot` is.
    pub badge: String,
    /// The run behind the badge is running or paused.
    pub badge_live: bool,
    pub stage_word: Text,
    pub bar_tone: &'static str,
    pub fraction: f32,
}

/// Where a run stands: the second axis's position first, then the frames
/// `scoring` counts, or the shots with the re-shoot pass under way.
fn progress_line(run: &CaptureRun, scoring: Option<(usize, usize)>) -> Text {
    let pass = run.reshoot_pass().filter(|_| scoring.is_none());
    let key = match (scoring, pass, run.position) {
        (Some(_), _, None) => TextKey::LiveFrame,
        (Some(_), _, Some(_)) => TextKey::LivePositionFrame,
        (None, None, None) => TextKey::LiveShot,
        (None, Some(_), None) => TextKey::LiveReshootShot,
        (None, None, Some(_)) => TextKey::LivePositionShot,
        (None, Some(_), Some(_)) => TextKey::LivePositionReshootShot,
    };
    let (done, total) = scoring.unwrap_or((run.done, run.total));
    let position = run.position.into_iter();
    position
        .flat_map(|(index, count)| [index + 1, count])
        .chain(pass.map(|pass| pass as usize))
        .chain([done, total])
        .fold(Text::new(key), |text, value| text.value(value.to_string()))
}

/// `run` as the tab shows it; `ready` says a capture can start and
/// `unfinished` counts the runs the output folder holds that a Resume could
/// continue.
pub(crate) fn capture_view(run: &CaptureRun, ready: bool, unfinished: usize) -> CaptureView {
    use CaptureState as State;
    let idle_word = if ready {
        TextKey::LiveReady
    } else {
        TextKey::LiveNotReady
    };
    let (stage_word, bar_tone) = match run.state {
        State::Running => (TextKey::LiveCapturing, "running"),
        State::Paused => (TextKey::RunPaused, "held"),
        State::Stopped => (TextKey::CauseStopped, "held"),
        State::Failed => (TextKey::RunFailed, "failed"),
        State::Idle | State::Refused | State::Finished => (idle_word, "held"),
    };
    let toolbar = match run.state {
        _ if run.stopping => "stopping",
        State::Running => "running",
        State::Paused => "paused",
        _ if unfinished > 0 => "resumable",
        _ => "idle",
    };
    let mut view = CaptureView {
        toolbar,
        shot: None,
        resume_reason: None,
        error: None,
        badge: String::new(),
        badge_live: false,
        stage_word: Text::new(stage_word),
        bar_tone,
        fraction: 0.0,
    };
    if run.state == State::Refused {
        view.error.clone_from(&run.message);
    }
    // A refused run took no shot, and a finished one leaves none to count.
    if matches!(
        run.state,
        State::Running | State::Paused | State::Stopped | State::Failed
    ) {
        let (done, total) = plan_frames(run).unwrap_or((run.done, run.total));
        view.badge = format!("{done} / {total}");
        view.badge_live = matches!(run.state, State::Running | State::Paused);
        view.fraction = run.done as f32 / run.total.max(1) as f32;
        let scoring = run.scoring.filter(|_| run.state == State::Running);
        if let Some((done, total)) = scoring {
            view.stage_word = Text::new(TextKey::LiveChecking);
            view.fraction = done as f32 / total.max(1) as f32;
        }
        view.shot = Some(progress_line(run, scoring));
    }
    view
}

fn timing_desc(id: &str) -> &'static ParamDesc {
    SEQUENCER_PARAMS
        .iter()
        .find(|d| d.id == id)
        .expect("TIMING reads ids declared in SEQUENCER_PARAMS")
}

/// What the user typed into one schema's fields.
#[derive(Debug, Default)]
struct Entries {
    /// The last valid entry of each field.
    values: BTreeMap<&'static str, ParamValue>,
    typed: BTreeMap<&'static str, String>,
    /// The fields whose last entry was refused.
    errors: BTreeMap<&'static str, ParamViolation>,
}

impl Entries {
    /// A valid entry replaces the value, a refused one records its violation
    /// and keeps the last value.
    fn edit(&mut self, desc: &'static ParamDesc, text: &str) {
        let id = desc.id.as_str();
        let text = decimal_point(text);
        match ParamValue::parse(desc, &text) {
            Ok(value) => {
                self.errors.remove(id);
                self.values.insert(id, value);
            }
            Err(err) => {
                let violation = err
                    .into_violations()
                    .into_iter()
                    .next()
                    .expect("ParamValue::parse returns exactly one violation");
                self.errors.insert(id, violation);
            }
        }
        self.typed.insert(id, text);
    }

    /// The last valid entry, else the rig `profile`'s value, else the schema
    /// default.
    fn value<'a>(&'a self, desc: &'a ParamDesc, profile: &'a ParamValues) -> &'a ParamValue {
        let id = desc.id.as_str();
        self.values
            .get(id)
            .or_else(|| profile.get(id))
            .unwrap_or(&desc.default)
    }

    /// The field as typed, with its violation line.
    fn field(&self, desc: &ParamDesc, profile: &ParamValues) -> FieldView {
        let id = desc.id.as_str();
        let value = self.value(desc, profile);
        FieldView {
            label: desc.label.clone(),
            help: desc.help.clone(),
            text: self
                .typed
                .get(id)
                .cloned()
                .unwrap_or_else(|| rig::param_text(value)),
            error: self.errors.get(id).map(violation_text),
        }
    }
}

/// A second-axis value, negative with a minus sign.
fn whole(value: i64) -> String {
    value.to_string().replace('-', "\u{2212}")
}

fn reshoot_bounds() -> (i64, i64) {
    match RESHOOT_PARAMS[0].kind {
        ParamKind::Int { min, max } => (min, max),
        _ => unreachable!("re-shoot passes is an int parameter"),
    }
}

/// A finite number, one comma read as the decimal point and U+2212 as the
/// minus sign.
fn number(text: &str) -> Option<f64> {
    decimal_point(text)
        .replace('\u{2212}', "-")
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
}

/// Millimetres at three decimals, negative with a minus sign.
pub(crate) fn millimetres(value: f64) -> String {
    format!("{value:.3}").replace('-', "\u{2212}")
}

/// Why the move `key` names is refused: its target lies outside the travel.
/// Whole millimetres read bare (`100`), others to the micrometre (`−10.100`).
fn travel_refusal(key: TextKey, target_nm: i64, (lo_nm, hi_nm): (i64, i64)) -> Text {
    let mm = |nm: i64| {
        if nm % 1_000_000 == 0 {
            rig::millimetres(nm)
        } else {
            millimetres(nm as f64 / 1e6)
        }
    };
    Text::new(key)
        .value(mm(target_nm))
        .value(mm(lo_nm))
        .value(mm(hi_nm))
}

/// `<Pictures>/FocusForge`, the folder every run's own subfolder lands in; the
/// home folder stands in for a missing Pictures folder.
pub(crate) fn default_output_folder() -> PathBuf {
    let base = directories::UserDirs::new()
        .map(|dirs| {
            dirs.picture_dir()
                .unwrap_or_else(|| dirs.home_dir())
                .to_path_buf()
        })
        .unwrap_or_default();
    base.join("FocusForge")
}

/// Why no capture can save into `folder`; `None` when it can be used or made.
fn output_folder_refusal(folder: &Path) -> Option<Text> {
    let key = if folder.as_os_str().is_empty() {
        TextKey::OutputFolderUnset
    } else if !folder.is_absolute() {
        TextKey::OutputFolderRelative
    } else if folder
        .ancestors()
        .find(|path| path.exists())
        .is_some_and(|path| !path.is_dir())
    {
        TextKey::OutputFolderThroughFile
    } else {
        return None;
    };
    Some(Text::new(key))
}

impl LiveStack {
    pub(crate) fn new(output_folder: PathBuf) -> Self {
        Self {
            reshoot_passes: RESHOOT_PARAMS[0]
                .default
                .as_i64()
                .expect("re-shoot passes defaults to an int"),
            align_frames: true,
            output_folder,
            ..Self::default()
        }
    }

    pub(crate) fn edit_range(&mut self, field: RangeField, text: &str) {
        let slot = match field {
            RangeField::Start => &mut self.start,
            RangeField::End => &mut self.end,
            RangeField::Step => &mut self.step,
        };
        *slot = text.to_string();
        self.goto_refused.clear();
        self.goto_refusal = None;
    }

    /// Writes a position read from the axis into Start or End.
    pub(crate) fn set_range_position(&mut self, field: RangeField, nm: i64) {
        self.edit_range(field, &millimetres(nm as f64 / 1e6));
    }

    /// Opens the search card. A `fresh` card, with no sweep to show, takes
    /// From and To from the RANGE ends that parse and an empty Step.
    pub(crate) fn open_find_range(&mut self, fresh: bool) {
        if fresh {
            let parsed = |text: &str| number(text).map_or_else(String::new, |_| text.to_string());
            self.find_from = parsed(&self.start);
            self.find_to = parsed(&self.end);
            self.find_step.clear();
        }
        self.find_range_open = true;
    }

    pub(crate) fn close_find_range(&mut self) {
        self.find_range_open = false;
    }

    /// Writes a proposed range into Start and End, in sweep direction, and
    /// closes the search card.
    pub(crate) fn use_range(&mut self, (start_nm, end_nm): (i64, i64)) {
        self.set_range_position(RangeField::Start, start_nm);
        self.set_range_position(RangeField::End, end_nm);
        self.close_find_range();
    }

    pub(crate) fn edit_find_range(&mut self, field: RangeField, text: &str) {
        let slot = match field {
            RangeField::Start => &mut self.find_from,
            RangeField::End => &mut self.find_to,
            RangeField::Step => &mut self.find_step,
        };
        *slot = text.to_string();
    }

    /// The card's From and To (mm) and Step (µm) in nanometres; `None` until
    /// all three parse.
    pub(crate) fn search_nm(&self) -> Option<(i64, i64, i64)> {
        let nm = |text: &str, per: f64| number(text).map(|value| (value * per).round() as i64);
        Some((
            nm(&self.find_from, 1e6)?,
            nm(&self.find_to, 1e6)?,
            nm(&self.find_step, 1e3)?,
        ))
    }

    /// Drops the bar's go-to refusal, which a sweep's move replaces.
    pub(crate) fn clear_goto_refusal(&mut self) {
        self.goto_refusal = None;
    }

    fn find_range_view(&self, axis: Option<&AxisState>, sweep: &Sweep) -> FindRangeView {
        let field = |text: &str| RangeFieldView {
            text: text.to_string(),
            invalid: !text.trim().is_empty() && number(text).is_none(),
        };
        let available = axis.is_some_and(|a| a.frame_source);
        let mut view = FindRangeView {
            refusal: axis
                .filter(|axis| !axis.frame_source)
                .map(|_| Text::new(TextKey::FindNeedsFrames)),
            available,
            // A sweep that lost the rig still shows its error.
            open: self.find_range_open
                && (available || (axis.is_none() && matches!(sweep.state, SweepState::Failed(_)))),
            state: "idle",
            from: field(&self.find_from),
            to: field(&self.find_to),
            step: field(&self.find_step),
            search_enabled: self.search_nm().is_some()
                && axis.is_some_and(|a| a.frame_source && !a.moving && !a.sweeping),
            ..FindRangeView::default()
        };
        match &sweep.state {
            SweepState::Idle => return view,
            SweepState::Running => view.state = "running",
            SweepState::Failed(error) => {
                view.state = "refused";
                view.error = Some(error.clone());
            }
            SweepState::Reported => {
                let report = sweep
                    .report
                    .as_ref()
                    .expect("a reported sweep keeps its report");
                match report.range {
                    Ok((from, to)) => {
                        view.state = "proposed";
                        let positions = report
                            .visits
                            .iter()
                            .filter(|visit| visit.subject_cells > 0)
                            .count();
                        view.subject =
                            Some(Text::new(TextKey::SweepSubjectPositions).count(positions));
                        view.proposal = format!(
                            "{} \u{2192} {} mm",
                            millimetres(from as f64 / 1e6),
                            millimetres(to as f64 / 1e6)
                        );
                    }
                    Err(NoRange::NoSubject) => {
                        view.state = "refused";
                        view.error = Some(Text::new(TextKey::SweepNoSubject));
                    }
                    Err(NoRange::SubjectPastSpan { position_nm }) => {
                        view.state = "refused";
                        view.error = Some(
                            Text::new(TextKey::SweepSubjectPastSpan)
                                .value(rig::millimetres(position_nm)),
                        );
                    }
                }
            }
        }
        if sweep.total > 0 {
            let (key, done) = if sweep.state == SweepState::Running && sweep.scored > 0 {
                (TextKey::SweepMeasuring, sweep.scored)
            } else {
                (TextKey::SweepSearching, sweep.done)
            };
            view.swept = Some(
                Text::new(key)
                    .value(done.to_string())
                    .value(sweep.total.to_string()),
            );
            view.fraction = done as f32 / sweep.total as f32;
        }
        view
    }

    /// Takes `text` typed into TURNTABLE field `id`, as [`Self::edit_timing`]
    /// does.
    pub(crate) fn edit_second_axis(&mut self, id: &str, text: &str) {
        if let Some(desc) = SECOND_AXIS_PARAMS.iter().find(|desc| desc.id == id) {
            self.second_axis.edit(desc, text);
        }
    }

    /// The plan in the TURNTABLE fields; `None` for a count of 0.
    fn second_axis_plan(&self) -> Option<Plan> {
        let values: ParamValues = SECOND_AXIS_PARAMS
            .iter()
            .map(|desc| {
                (
                    desc.id.clone(),
                    self.second_axis.value(desc, &ParamValues::new()).clone(),
                )
            })
            .collect();
        Plan::from_values(&values)
    }

    /// The TURNTABLE section over what the second axis reports in `caps`.
    fn turntable_view(&self, caps: &AxisCapabilities) -> TurntableView {
        let unit = caps.unit.name().to_string();
        let caption = caps.travel_nm.map_or_else(
            || Text::new(TextKey::TravelUnknown),
            |(lo, hi)| {
                Text::new(TextKey::TravelSpan)
                    .value(whole(lo))
                    .value(whole(hi))
                    .value(&unit)
            },
        );
        let plan = self.second_axis_plan();
        let entries: Vec<(&ParamDesc, FieldView)> = SECOND_AXIS_PARAMS
            .iter()
            .map(|desc| (desc, self.second_axis.field(desc, &ParamValues::new())))
            .collect();
        let entry_error = entries.iter().find_map(|(_, field)| field.error.clone());
        let refused = plan.and_then(|plan| check_plan(&plan, Some(caps)).err());
        // The fields the plan's refusal marks.
        let marked: &[&str] = match refused {
            Some(PlanError::OutOfTravel { .. }) => &[STEP_ID, COUNT_ID],
            Some(PlanError::ZeroStep { .. } | PlanError::StepBelowMinimum { .. }) => &[STEP_ID],
            _ => &[],
        };
        let error = entry_error.or_else(|| {
            refused.as_ref().map(|refused| match refused {
                PlanError::OutOfTravel {
                    value,
                    lo,
                    hi,
                    unit,
                } => Text::new(TextKey::TurntableOutOfTravel)
                    .value(whole(*value))
                    .value(unit.to_string())
                    .value(whole(*lo))
                    .value(whole(*hi)),
                PlanError::StepBelowMinimum { min_step, unit, .. } => {
                    Text::new(TextKey::TurntableStepBelowMinimum)
                        .value(min_step.to_string())
                        .value(unit.to_string())
                }
                PlanError::ZeroStep { .. } => Text::new(TextKey::TurntableZeroStep),
                other => Text::plain(other.to_string()),
            })
        });
        let stacks_at = plan.map_or_else(String::new, |plan| {
            let at = |index: u32| whole(plan.value(index as usize));
            if plan.count <= 4 {
                (0..plan.count).map(at).collect::<Vec<_>>().join(", ")
            } else {
                format!("{} \u{2026} {} {unit}", at(0), at(plan.count - 1))
            }
        });
        TurntableView {
            caption,
            fields: entries
                .into_iter()
                .map(|(desc, field)| TurntableFieldView {
                    invalid: field.error.is_some() || marked.contains(&desc.id.as_str()),
                    id: desc.id.clone(),
                    label: field.label,
                    text: field.text,
                })
                .collect(),
            stacks: plan.map(|plan| plan.count).filter(|_| error.is_none()),
            unit,
            stacks_at,
            error,
        }
    }

    pub(crate) fn set_jog_fine(&mut self, fine: bool) {
        self.jog_fine = fine;
    }

    pub(crate) fn jog_fine(&self) -> bool {
        self.jog_fine
    }

    pub(crate) fn set_jog_motion(&mut self, motion: JogMotion) {
        self.jog_motion = Some(motion);
        self.jog_stopping = false;
        self.goto_refusal = None;
    }

    pub(crate) fn set_jog_stopping(&mut self) {
        self.jog_stopping = true;
    }

    /// Chooses Go to or Set; Go to is refused while neither end parses.
    pub(crate) fn set_jog_goto(&mut self, goto: bool) {
        self.jog_goto = goto && self.goto_available();
    }

    pub(crate) fn jog_goto(&self) -> bool {
        self.jog_goto
    }

    fn goto_available(&self) -> bool {
        number(&self.start).is_some() || number(&self.end).is_some()
    }

    fn end_nm(&self, end: RangeField) -> Option<i64> {
        let text = match end {
            RangeField::Start => &self.start,
            RangeField::End => &self.end,
            RangeField::Step => return None,
        };
        number(text).map(|mm| (mm * 1e6).round() as i64)
    }

    /// The position a go-to to `end` moves to. An end outside `travel` is
    /// refused: the refusal is kept for the bar and `None` returned, as for
    /// an end that does not parse.
    pub(crate) fn go_to_target(
        &mut self,
        end: RangeField,
        travel: Option<(i64, i64)>,
    ) -> Option<i64> {
        let target = self.end_nm(end)?;
        match travel {
            Some((lo, hi)) if target < lo || target > hi => {
                let key = if end == RangeField::Start {
                    TextKey::TravelGoToStart
                } else {
                    TextKey::TravelGoToEnd
                };
                let text = travel_refusal(key, target, (lo, hi));
                self.goto_refused.push((end, (lo, hi)));
                self.goto_refusal = Some((text, (lo, hi)));
                None
            }
            _ => Some(target),
        }
    }

    /// Start or End lies outside a reported `travel`.
    pub(crate) fn range_outside_travel(&self, travel: Option<(i64, i64)>) -> bool {
        let Some((lo, hi)) = travel else {
            return false;
        };
        [RangeField::Start, RangeField::End]
            .into_iter()
            .filter_map(|end| self.end_nm(end))
            .any(|nm| nm < lo || nm > hi)
    }

    /// The jog bar over `axis`, `None` while no rig is connected, with the
    /// coarse and fine `steps` in nanometres.
    pub(crate) fn jog_bar(&self, axis: Option<&AxisState>, steps: (u64, u64)) -> JogBarView {
        let micrometres = |nm: u64| trimmed(nm as f64 / 1000.0);
        let sweeping = axis.is_some_and(|a| a.sweeping);
        let idle = axis.is_some_and(|a| !a.moving && !a.sweeping);
        let travel = axis.and_then(|a| a.travel_nm);
        let refusal = self
            .goto_refusal
            .as_ref()
            .filter(|(_, against)| travel == Some(*against));
        let position_nm = axis.and_then(|a| a.position_nm);
        let end = |field: RangeField| {
            let nm = self.end_nm(field);
            let enabled = idle
                && (!self.jog_goto
                    || (nm.is_some()
                        && !self
                            .goto_refused
                            .iter()
                            .any(|&(end, against)| end == field && travel == Some(against))));
            let current = idle && self.jog_goto && nm.is_some() && nm == position_nm;
            (enabled, current)
        };
        let (start_enabled, start_current) = end(RangeField::Start);
        let (end_enabled, end_current) = end(RangeField::End);
        let last_move = axis.map(|a| &a.last_move);
        let moving = axis.is_some_and(|a| a.moving);
        let motion = match (moving, self.jog_stopping, self.jog_motion) {
            (false, _, _) | (true, false, None) => None,
            (true, true, _) => Some(Text::new(TextKey::JogStopping)),
            (true, false, Some(JogMotion::Jog { direction, step_nm })) => {
                let key = if direction < 0 {
                    TextKey::JogMovingBack
                } else {
                    TextKey::JogMovingForward
                };
                Some(Text::new(key).value(micrometres(step_nm)))
            }
            (true, false, Some(JogMotion::GoTo(RangeField::Start, _))) => {
                Some(Text::new(TextKey::JogMovingToStart))
            }
            (true, false, Some(JogMotion::GoTo(..))) => Some(Text::new(TextKey::JogMovingToEnd)),
        };
        JogBarView {
            idle,
            sweeping,
            moving,
            motion,
            coarse_label: Some(Text::new(TextKey::JogCoarse).value(micrometres(steps.0))),
            fine_label: Some(Text::new(TextKey::JogFine).value(micrometres(steps.1))),
            fine: self.jog_fine,
            goto_mode: self.jog_goto,
            goto_available: self.goto_available(),
            start_enabled,
            end_enabled,
            start_current,
            end_current,
            note: last_move
                .and_then(|m| m.raised_to_nm)
                .map(|nm| Text::new(TextKey::JogStepRaised).value(micrometres(nm))),
            error: refusal.map(|(text, _)| text.clone()).or_else(|| {
                let error = last_move?.error.as_ref()?;
                Some(match (error, self.jog_motion) {
                    (
                        &JogError::OutOfTravel {
                            target_nm,
                            lo_nm,
                            hi_nm,
                        },
                        Some(JogMotion::Jog { direction, .. }),
                    ) => {
                        let key = if direction < 0 {
                            TextKey::TravelJogBack
                        } else {
                            TextKey::TravelJogForward
                        };
                        travel_refusal(key, target_nm, (lo_nm, hi_nm))
                    }
                    (&JogError::OutOfTravel { lo_nm, hi_nm, .. }, _) => {
                        Text::new(TextKey::JogLeavesTravel)
                            .value(rig::millimetres(lo_nm))
                            .value(rig::millimetres(hi_nm))
                    }
                    _ => Text::plain(error.to_string()),
                })
            }),
        }
    }

    /// Takes `text` typed into TIMING field `id`: a valid entry replaces the
    /// value, a refused one records its violation and keeps the last value.
    pub(crate) fn edit_timing(&mut self, id: &str, text: &str) {
        if TIMING_IDS.contains(&id) {
            self.timing.edit(timing_desc(id), text);
        }
    }

    /// The TIMING values the user typed, keyed by parameter id.
    pub(crate) fn typed_timing(&self) -> ParamValues {
        self.timing
            .values
            .iter()
            .map(|(id, value)| (id.to_string(), value.clone()))
            .collect()
    }

    /// The value TIMING field `id` holds: the last valid entry, else the rig
    /// `profile`'s, else the schema default.
    pub(crate) fn timing_value(&self, id: &str, profile: &ParamValues) -> f64 {
        self.timing
            .value(timing_desc(id), profile)
            .as_f64()
            .expect("TIMING parameters are floats")
    }

    /// TIMING field `id` as typed, with its violation line.
    pub(crate) fn timing_field(&self, id: &str, profile: &ParamValues) -> FieldView {
        self.timing.field(timing_desc(id), profile)
    }

    /// Takes a step plan: Step becomes `step_nm`, an empty Start becomes
    /// 0.000 mm, and End becomes Start + `range_mm`. A Start that is not a
    /// number leaves End as it is.
    pub(crate) fn apply_plan(&mut self, step_nm: u64, range_mm: f64) {
        self.step = (step_nm as f64 / 1000.0).to_string();
        if self.start.trim().is_empty() {
            self.start = millimetres(0.0);
        }
        if let Some(start) = number(&self.start) {
            self.end = format!("{:.3}", start + range_mm);
        }
    }

    /// Moves Re-shoot passes by `delta`, held inside its bounds.
    pub(crate) fn step_reshoot(&mut self, delta: i64) {
        let (min, max) = reshoot_bounds();
        self.reshoot_passes = (self.reshoot_passes + delta).clamp(min, max);
    }

    pub(crate) fn align_frames(&self) -> bool {
        self.align_frames
    }

    pub(crate) fn toggle_align_frames(&mut self) {
        self.align_frames = !self.align_frames;
    }

    pub(crate) fn set_output_folder(&mut self, folder: PathBuf) {
        self.output_folder = folder;
        self.scan = RunScan::default();
    }

    pub(crate) fn output_folder(&self) -> &Path {
        &self.output_folder
    }

    /// Reads the output folder again for its unfinished runs and whether it is
    /// still to be made; true when either differs from the cache.
    pub(crate) fn refresh_folder(&mut self) -> bool {
        let _scan = measurement_scope("gui_capture_folder_scan");
        let unfinished = self.scan.scan(&self.output_folder);
        let folder_missing = self.output_folder_refusal().is_none() && !self.output_folder.exists();
        let changed = unfinished != self.unfinished || folder_missing != self.folder_missing;
        self.unfinished = unfinished;
        self.folder_missing = folder_missing;
        changed
    }

    /// The runs a Resume could continue, newest first, as of the last
    /// [`Self::refresh_folder`].
    pub(crate) fn unfinished(&self) -> &[UnfinishedRun] {
        &self.unfinished
    }

    /// [`output_folder_refusal`] of the chosen folder.
    pub(crate) fn output_folder_refusal(&self) -> Option<Text> {
        output_folder_refusal(&self.output_folder)
    }

    /// Start, End and Step in nanometres; `None` while a field is empty, not
    /// a finite number, or the step is not positive.
    fn range_nm(&self) -> Option<(i64, i64, i64)> {
        let start = (number(&self.start)? * 1e6).round() as i64;
        let end = (number(&self.end)? * 1e6).round() as i64;
        let step = (number(&self.step)? * 1e3).round() as i64;
        (step > 0).then_some((start, end, step))
    }

    /// The capture run these settings describe, with the TURNTABLE plan on a
    /// rig with a `second_axis`; `None` while the range does not parse.
    pub(crate) fn capture_request(&self, second_axis: bool) -> Option<CaptureRequest> {
        let (start, end, step) = self.range_nm()?;
        Some(CaptureRequest {
            plan: second_axis.then(|| self.second_axis_plan()).flatten(),
            targets: sequencer::positions(start, end, step)
                .expect("range_nm yields a positive step"),
            typed: self.typed_timing(),
            passes: self.passes(),
            out_dir: self.output_folder.clone(),
            start: Start::Fresh,
        })
    }

    /// `run` continued: its own targets, plan and folder, the timing and
    /// re-shoot passes of these settings; the range fields do not enter.
    pub(crate) fn resume_request(&self, run: &UnfinishedRun) -> CaptureRequest {
        CaptureRequest {
            plan: run.plan,
            targets: run.targets_nm.clone(),
            typed: self.typed_timing(),
            passes: self.passes(),
            out_dir: run.dir.clone(),
            start: Start::Resume,
        }
    }

    fn passes(&self) -> u32 {
        u32::try_from(self.reshoot_passes)
            .expect("re-shoot passes stays inside its non-negative bounds")
    }

    /// The frame count `sequencer::positions` yields for the range, without
    /// building the positions.
    pub(crate) fn frames(&self) -> Option<u64> {
        let (start, end, step) = self.range_nm()?;
        Some(frame_count(end.abs_diff(start), step.unsigned_abs()))
    }

    /// The settings over `axis`, `None` while no rig is connected, and the
    /// running or last `sweep`. An untyped TIMING field shows the chosen rig
    /// `profile`'s value.
    pub(crate) fn view(
        &self,
        profile: &ParamValues,
        frame_seconds: f64,
        axis: Option<&AxisState>,
        sweep: &Sweep,
    ) -> LiveSettingsView {
        let field = |text: &str, valid: bool| RangeFieldView {
            text: text.to_string(),
            invalid: !text.trim().is_empty() && !valid,
        };
        let step_valid = number(&self.step).is_some_and(|step| (step * 1e3).round() >= 1.0);
        let depth_range = match (number(&self.start), number(&self.end)) {
            (Some(start), Some(end)) => format!("{:.3} mm", (end - start).abs()),
            _ => "\u{2014} mm".to_string(),
        };
        let outside = axis.is_some_and(|a| self.range_outside_travel(a.travel_nm));
        let frames = self.frames().filter(|_| !outside);
        let turntable = axis
            .and_then(|a| a.second_axis.as_ref())
            .map(|caps| self.turntable_view(caps));
        let stacks = turntable.as_ref().and_then(|t| t.stacks);
        let entry_error = |text: &str, valid: bool, empty: TextKey, invalid: TextKey| {
            if text.trim().is_empty() {
                Some(Text::new(empty))
            } else {
                (!valid).then(|| Text::new(invalid))
            }
        };
        let plan_error = entry_error(
            &self.start,
            number(&self.start).is_some(),
            TextKey::PlanStartEmpty,
            TextKey::PlanStartInvalid,
        )
        .or_else(|| {
            entry_error(
                &self.end,
                number(&self.end).is_some(),
                TextKey::PlanEndEmpty,
                TextKey::PlanEndInvalid,
            )
        })
        .or_else(|| {
            entry_error(
                &self.step,
                step_valid,
                TextKey::PlanStepEmpty,
                TextKey::PlanStepInvalid,
            )
        })
        .or_else(|| outside.then(|| Text::new(TextKey::PlanOutsideTravel)));
        let position_nm = axis.and_then(|a| a.position_nm);
        let info = InfoView {
            position: position_nm.map_or_else(
                || "\u{2014} mm".to_string(),
                |nm| format!("{} mm", millimetres(nm as f64 / 1e6)),
            ),
            chip: axis.and_then(|a| a.provenance.clone()),
            connected: axis.is_some(),
            frames: frames.map_or_else(String::new, |n| match stacks {
                Some(m) => format!("{m} \u{00D7} {n}"),
                None => n.to_string(),
            }),
            duration: frames.map_or_else(String::new, |n| {
                format!(
                    "\u{2248} {}",
                    duration(f64::from(stacks.unwrap_or(1)) * n as f64 * frame_seconds)
                )
            }),
            depth_range,
            plan_error,
        };
        let timing = TIMING_IDS
            .iter()
            .map(|&id| (id.to_string(), self.timing_field(id, profile)))
            .collect();
        let (min, max) = reshoot_bounds();
        let summary = if axis.is_some() || frames.is_some() {
            let end_text = |text: &str| number(text).map_or_else(|| "\u{2014}".into(), millimetres);
            let step = number(&self.step)
                .filter(|_| step_valid)
                .map(|step| format!("{} \u{00B5}m", trimmed(step)))
                .unwrap_or_else(|| "\u{2014} \u{00B5}m".into());
            vec![
                (
                    Text::new(TextKey::SummaryRange),
                    Text::plain(format!(
                        "{} \u{2192} {} mm",
                        end_text(&self.start),
                        end_text(&self.end)
                    )),
                ),
                (Text::new(TextKey::CalculatorStep), Text::plain(step)),
                (
                    Text::new(TextKey::Reshoot),
                    Text::new(TextKey::SummaryPasses).count(self.passes() as usize),
                ),
            ]
        } else {
            Vec::new()
        };
        let output_folder_refusal = self.output_folder_refusal();
        let output_folder_missing = output_folder_refusal.is_none() && self.folder_missing;
        LiveSettingsView {
            start: field(&self.start, number(&self.start).is_some()),
            end: field(&self.end, number(&self.end).is_some()),
            step: field(&self.step, step_valid),
            step_caption: None,
            info,
            find_range: self.find_range_view(axis, sweep),
            turntable,
            timing,
            reshoot_label: RESHOOT_PARAMS[0].label.clone(),
            reshoot_passes: self.reshoot_passes,
            reshoot_can_decrement: self.reshoot_passes > min,
            reshoot_can_increment: self.reshoot_passes < max,
            align_frames: self.align_frames,
            output_folder: self.output_folder.to_string_lossy().into_owned(),
            output_folder_refusal,
            output_folder_missing,
            summary,
        }
    }
}

/// Why Start capture is greyed; `None` when a run can start. The open step
/// calculator covers the canvas, so it is named before the rig.
pub(crate) fn start_capture_reason(
    calculator_open: bool,
    rig: &RigStatus,
    range_valid: bool,
    moving: bool,
    range_outside_travel: bool,
    sweeping: bool,
) -> Option<Text> {
    let key = if calculator_open {
        TextKey::StartCloseCalculator
    } else {
        match rig {
            RigStatus::NoneChosen => TextKey::StartChooseRig,
            RigStatus::NotConnected
            | RigStatus::Connecting
            | RigStatus::DriverUnconfirmed { .. } => TextKey::StartConnectRig,
            RigStatus::Failed { cause, .. } => cause.keys().1,
            RigStatus::Connected if !range_valid => TextKey::StartSetRange,
            RigStatus::Connected if sweeping => TextKey::StartWaitFindRange,
            RigStatus::Connected if moving => TextKey::StartWaitRail,
            RigStatus::Connected if range_outside_travel => TextKey::StartOutsideTravel,
            RigStatus::Connected => return None,
        }
    };
    Some(Text::new(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifications::context_line;
    use crate::rig::FailureCause;
    use crate::texts::english;
    use focusforge_capture::search::{NoRange, Range, SearchReport, Visit};
    use focusforge_capture::sequencer::positions;
    use focusforge_capture::setup::Outcome;
    use focusforge_capture::{AxisUnit, CaptureError, ErrorKind};
    use focusforge_core::project::capture_log::PositionProvenance;

    use focusforge_core::io::{Rect, TiffSpec, TiffWriter};

    fn ranged(start: &str, end: &str, step: &str) -> LiveStack {
        let mut live = LiveStack::new(PathBuf::from("/pictures/FocusForge/live-stack-1"));
        live.edit_range(RangeField::Start, start);
        live.edit_range(RangeField::End, end);
        live.edit_range(RangeField::Step, step);
        live
    }

    #[test]
    fn an_untyped_field_shows_its_whole_or_fractional_value() {
        let shown = [
            (ParamValue::Int(2), "2"),
            (ParamValue::Int(-3), "-3"),
            (ParamValue::Float(0.5), "0.5"),
            (ParamValue::Float(2.0), "2"),
            (ParamValue::Float(-1.25), "-1.25"),
        ];
        for (value, text) in shown {
            let mut desc = RESHOOT_PARAMS[0].clone();
            desc.default = value;
            assert_eq!(
                Entries::default().field(&desc, &ParamValues::new()).text,
                text
            );
        }
    }

    #[test]
    fn a_new_tab_starts_at_the_reshoot_default_in_its_output_folder() {
        let live = ranged("", "", "");
        assert_eq!(
            Some(live.reshoot_passes),
            RESHOOT_PARAMS[0].default.as_i64()
        );
        assert_eq!(
            live.output_folder,
            PathBuf::from("/pictures/FocusForge/live-stack-1")
        );
    }

    #[test]
    fn refresh_folder_rescans_after_folder_change() {
        let dir = tempfile::tempdir().expect("temp dir");
        let log = dir.path().join("live-stack-a").join("capture-log.ndjson");
        std::fs::create_dir(log.parent().unwrap()).unwrap();
        let time =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        // Both logs are 4 lines of the same width; the second finishes the run.
        let write = |third_pass: u32| {
            let shot = |index: usize, pass: u32, target: i64| {
                format!(
                    r#"{{"record":"shot","index":{index},"pass":{pass},"target_nm":{target},"reported_nm":{target},"provenance":"read","unix_ms":1000,"frame":null}}"#
                )
            };
            let text = [
                r#"{"record":"run","version":1,"targets_nm":[0,1000000,2000000]}"#.to_string(),
                shot(0, 0, 0),
                shot(1, 0, 1_000_000),
                shot(2, third_pass, 2_000_000),
            ]
            .join("\n")
                + "\n";
            std::fs::write(&log, text).unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&log)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };

        write(1);
        let mut live = LiveStack::new(dir.path().to_path_buf());
        live.refresh_folder();
        assert_eq!(live.unfinished().len(), 1, "a re-shoot leaves the run open");

        write(0);
        live.refresh_folder();
        assert_eq!(
            live.unfinished().len(),
            1,
            "a rewrite with the same length and time is not read again"
        );
        live.set_output_folder(dir.path().to_path_buf());
        live.refresh_folder();
        assert!(
            live.unfinished().is_empty(),
            "a new folder choice is read fresh"
        );
    }

    #[test]
    fn range_fields_read_a_point_or_one_comma_and_refuse_non_finite() {
        assert_eq!(number("-10.5"), Some(-10.5));
        assert_eq!(number(" 2,25 "), Some(2.25));
        for refused in ["1,2,3", "inf", "NaN", "1e400", "abc", ""] {
            assert_eq!(number(refused), None, "{refused:?}");
        }
        let view =
            ranged("1,5", "inf", "100").view(&ParamValues::new(), 1.0, None, &Sweep::default());
        assert!(!view.start.invalid);
        assert!(view.end.invalid);
        assert_eq!(view.info.frames, "");
    }

    #[test]
    fn frame_count_matches_sequencer_positions() {
        for (start, end, step, nm) in [
            ("-10", "-5", "422.4", (-10_000_000, -5_000_000, 422_400)),
            ("-5", "-10", "422.4", (-5_000_000, -10_000_000, 422_400)),
            ("0", "1", "300", (0, 1_000_000, 300_000)),
            ("0", "1", "250", (0, 1_000_000, 250_000)),
        ] {
            let expected = positions(nm.0, nm.1, nm.2).unwrap().len() as u64;
            assert_eq!(
                ranged(start, end, step).frames(),
                Some(expected),
                "{start} -> {end} at {step}"
            );
        }
        assert_eq!(ranged("-10", "-5", "422.4").frames(), Some(13));
        assert_eq!(ranged("0", "1", "0").frames(), None);
    }

    #[test]
    fn count_is_frames_times_the_time_per_frame() {
        let view =
            ranged("-10", "-5", "422.4").view(&ParamValues::new(), 2.5, None, &Sweep::default());
        assert_eq!(
            (view.info.frames.as_str(), view.info.duration.as_str()),
            ("13", "\u{2248} 32.5 s")
        );
        assert_eq!(view.info.depth_range, "5.000 mm");
    }

    #[test]
    fn apply_plan_with_an_empty_start_starts_at_zero() {
        let mut live = ranged("", "", "");
        live.apply_plan(422_400, 5.0);
        let view = live.view(&ParamValues::new(), 1.0, None, &Sweep::default());
        assert_eq!(
            (view.start.text, view.end.text, view.step.text),
            ("0.000".into(), "5.000".into(), "422.4".into())
        );
    }

    #[test]
    fn apply_plan_keeps_a_set_start() {
        let mut live = ranged("-10", "", "");
        live.apply_plan(422_400, 5.0);
        let view = live.view(&ParamValues::new(), 1.0, None, &Sweep::default());
        assert_eq!(
            (view.start.text, view.end.text, view.step.text),
            ("-10".into(), "-5.000".into(), "422.4".into())
        );
    }

    #[test]
    fn apply_plan_with_a_start_that_is_not_a_number_writes_step_only() {
        let mut live = ranged("abc", "7", "100");
        live.apply_plan(422_400, 5.0);
        let view = live.view(&ParamValues::new(), 1.0, None, &Sweep::default());
        assert_eq!(
            (view.start.text, view.end.text, view.step.text),
            ("abc".into(), "7".into(), "422.4".into())
        );
        assert!(view.start.invalid);
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn start_capture_reason_follows_the_calculator_then_the_rig_then_the_range() {
        let unconfirmed = RigStatus::DriverUnconfirmed {
            path: PathBuf::from("driver"),
            hash: "abc".to_string(),
        };
        let choose = (TextKey::StartChooseRig, "Choose a rig");
        let connect = (TextKey::StartConnectRig, "Connect the rig");
        let calculator = (TextKey::StartCloseCalculator, "Close Step calculator");
        let set_range = (TextKey::StartSetRange, "Set the range");
        let cases = [
            (false, RigStatus::NoneChosen, true, Some(choose)),
            (false, RigStatus::NotConnected, true, Some(connect)),
            (false, RigStatus::Connecting, true, Some(connect)),
            (false, unconfirmed, true, Some(connect)),
            (false, RigStatus::Connected, false, Some(set_range)),
            (false, RigStatus::Connected, true, None),
            (true, RigStatus::Connected, true, Some(calculator)),
            (true, RigStatus::NoneChosen, false, Some(calculator)),
        ];
        for (calculator_open, rig, range_valid, want) in cases {
            let got = start_capture_reason(calculator_open, &rig, range_valid, false, false, false);
            assert_eq!(
                got.map(|text| (text.key, english(&text))),
                want.map(|(key, words)| (key, words.to_string())),
                "calculator {calculator_open}, {rig:?}, range valid {range_valid}"
            );
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn start_capture_reason_words_every_failure_cause() {
        let reason = |outcome| match outcome {
            Outcome::Ok => (TextKey::StartCouldNotConnect, "could not connect"),
            Outcome::BackendNotAvailable => (TextKey::StartNotInVersion, "not in this version"),
            Outcome::DeviceNotFound => (TextKey::StartDeviceNotFound, "device not found"),
            Outcome::DeviceNotResponding => {
                (TextKey::StartDeviceNotResponding, "device not responding")
            }
            Outcome::AxisDidNotMove => (TextKey::StartRailDidNotMove, "rail did not move"),
            Outcome::TriggerFailed => (TextKey::StartTriggerFailed, "trigger failed"),
            Outcome::NoFrameArrived => (TextKey::StartNoFrameArrived, "no frame arrived"),
            Outcome::CapabilityMissing => (TextKey::StartNotSupported, "not supported by this rig"),
            Outcome::DriverProtocolError => (TextKey::StartDriverError, "driver error"),
            Outcome::Stopped => (TextKey::StartStopped, "stopped"),
        };
        let causes = Outcome::ALL
            .map(|outcome| (FailureCause::Outcome(outcome), reason(outcome)))
            .into_iter()
            .chain([
                (
                    FailureCause::CouldNotConnect,
                    (TextKey::StartCouldNotConnect, "could not connect"),
                ),
                (
                    FailureCause::DriverNotConfirmed,
                    (TextKey::StartDriverNotConfirmed, "driver not confirmed"),
                ),
            ]);
        for (cause, (key, words)) in causes {
            let failed = RigStatus::Failed {
                cause,
                message: "the simulated device is not there".to_string(),
            };
            let text = start_capture_reason(false, &failed, true, false, false, false)
                .expect("a failed rig greys Start");
            assert_eq!(
                (text.key, english(&text)),
                (key, format!("Rig not connected: {words}")),
                "{cause:?}"
            );
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn output_folder_refusal_words_each_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        std::fs::write(&file, "").unwrap();
        let cases = [
            (
                PathBuf::new(),
                Some((TextKey::OutputFolderUnset, "Set an output folder")),
            ),
            (
                PathBuf::from("pictures"),
                Some((
                    TextKey::OutputFolderRelative,
                    "Give the output folder a full path",
                )),
            ),
            (
                file.join("live-stack"),
                Some((
                    TextKey::OutputFolderThroughFile,
                    "This path runs through a file",
                )),
            ),
            (dir.path().join("to-be-made"), None),
        ];
        for (folder, want) in cases {
            assert_eq!(
                output_folder_refusal(&folder).map(|text| (text.key, english(&text))),
                want.map(|(key, words)| (key, words.to_string())),
                "{folder:?}"
            );
        }
    }

    #[test]
    fn start_capture_reason_names_a_sweep_after_the_range_and_before_the_travel() {
        let connected = RigStatus::Connected;
        for (range_valid, want) in [
            (true, "Wait for Find range to finish"),
            (false, "Set the range"),
        ] {
            assert_eq!(
                start_capture_reason(false, &connected, range_valid, false, true, true)
                    .map(|text| english(&text)),
                Some(want.to_string())
            );
        }
    }

    #[test]
    fn start_capture_reason_names_the_moving_rail_then_the_travel_after_the_range() {
        let connected = RigStatus::Connected;
        let cases = [
            (false, true, true, false, Some("Wait for the rail to stop")),
            (
                false,
                true,
                false,
                true,
                Some("Range is outside the travel"),
            ),
            (false, true, true, true, Some("Wait for the rail to stop")),
            (false, false, true, true, Some("Set the range")),
            (true, true, true, true, Some("Close Step calculator")),
        ];
        for (calculator_open, range_valid, moving, outside, want) in cases {
            assert_eq!(
                start_capture_reason(
                    calculator_open,
                    &connected,
                    range_valid,
                    moving,
                    outside,
                    false
                )
                .map(|text| english(&text)),
                want.map(str::to_string),
                "calculator {calculator_open}, range valid {range_valid}, moving {moving}, outside {outside}"
            );
        }
    }

    fn gap(positions_nm: Option<(i64, i64)>, cells: &[(u32, u32)]) -> FocusGap {
        FocusGap {
            frames: (2, 3),
            positions_nm,
            cells: cells
                .iter()
                .map(|&(x, y)| focusforge_core::tile::Rect::new(x, y, 64, 64))
                .collect(),
            severity: 0.5,
        }
    }

    fn report(pass: u32, gaps: &[FocusGap], targets_nm: &[i64]) -> PassReport {
        PassReport {
            pass,
            gaps: gaps.to_vec(),
            targets_nm: targets_nm.to_vec(),
            missing_nm: Vec::new(),
            too_narrow: Vec::new(),
        }
    }

    fn shot(pass: u32, reported_nm: i64, frame: Option<&str>) -> ShotRecord {
        ShotRecord {
            index: 0,
            pass,
            target_nm: reported_nm,
            reported_nm,
            provenance: PositionProvenance::Counted,
            unix_ms: 0,
            frame: frame.map(str::to_string),
            second_axis: None,
        }
    }

    fn idle_preview(align: bool) -> LiveStack {
        let mut live = ranged("", "", "");
        live.preview = Some(idle_live_preview(align));
        live
    }

    /// A preview whose worker folds nothing and makes no folder, so nothing of
    /// it can outlive the test's temporary folder.
    fn idle_live_preview(align: bool) -> LivePreview {
        let (batches, inbox) = mpsc::channel();
        LivePreview {
            batches,
            state: Arc::default(),
            worker: thread::spawn(move || inbox.iter().for_each(drop)),
            align,
        }
    }

    /// `preview` takes the fold report of `file`.
    fn fold_reported(
        preview: &LivePreview,
        file: &str,
        alignment: FoldAlignment,
        device_lost: Option<&str>,
    ) {
        let report = FoldReport {
            tiles_updated: 1,
            cell_scores: Vec::new(),
            elapsed: Duration::ZERO,
            transform: Transform::identity(),
            alignment,
            device_lost: device_lost.map(str::to_string),
        };
        lock(&preview.state).record(OsStr::new(file), &report);
    }

    impl LiveStack {
        /// An idle preview whose fold of `frame` did not register.
        pub(crate) fn hold_diverged_preview(&mut self, frame: &str) {
            let preview = idle_live_preview(true);
            let diverged = AlignStatus::Diverged(DivergenceReason::WeakMatch);
            fold_reported(&preview, frame, FoldAlignment::Solved(diverged), None);
            self.preview = Some(preview);
        }
    }

    const PANE: PaneRect = PaneRect {
        x: 0.0,
        y: 0.0,
        width: 400.0,
        height: 300.0,
        scale_factor: 1.0,
    };

    fn draw(src: (u32, u32, u32, u32), dst: (f32, f32, f32, f32)) -> PaneDraw {
        PaneDraw {
            src,
            dst,
            crop: dst,
            pixelated: false,
            step: std::num::NonZeroU32::MIN,
        }
    }

    fn full() -> PaneDraw {
        draw((0, 0, 400, 300), (0.0, 0.0, 400.0, 300.0))
    }

    #[test]
    fn gap_cells_sit_exactly_on_the_draw_above_and_below_full_size() {
        let live = idle_preview(false);
        let run = CaptureRun {
            report: Some(report(1, &[gap(Some((MM, 2 * MM)), &[(128, 192)])], &[])),
            ..CaptureRun::default()
        };
        // 200 %: the visible crop starts inside the cell, which stays whole
        // and starts left of the pane, where the pane clips it.
        let above = draw((160, 200, 200, 150), (0.0, 0.0, 400.0, 300.0));
        let marks = live.gap_marks(&run, PANE, above, true);
        assert_eq!(marks.cells.len(), 1);
        assert_eq!(marks.cells[0].rect, (-64.0, -16.0, 128.0, 128.0));
        assert_eq!(marks.labels.len(), 1);
        assert_eq!(marks.labels[0].anchor, marks.cells[0]);
        assert_eq!(marks.labels[0].number, 1);
        assert_eq!(english(&marks.labels[0].words), "1.000 to 2.000 mm");
        // 50 %, the picture inset in the pane.
        let below = draw((0, 0, 512, 512), (72.0, 22.0, 256.0, 256.0));
        let marks = live.gap_marks(&run, PANE, below, false);
        assert_eq!(marks.cells[0].rect, (136.0, 118.0, 32.0, 32.0));
        assert!(marks.labels.is_empty(), "no label while the run runs");
    }

    #[test]
    fn gap_cells_name_a_gap_at_a_visible_cell_or_by_its_frames() {
        let live = idle_preview(false);
        let gaps = [
            gap(None, &[(448, 0), (192, 128)]),
            gap(Some((MM, 2 * MM)), &[(448, 448)]),
        ];
        let run = CaptureRun {
            report: Some(report(1, &gaps, &[])),
            ..CaptureRun::default()
        };
        let marks = live.gap_marks(&run, PANE, full(), true);
        assert_eq!(marks.cells.len(), 3, "a cell outside the crop stays");
        assert_eq!(marks.labels.len(), 1, "no label without a visible cell");
        assert_eq!(marks.labels[0].anchor.rect, (192.0, 128.0, 64.0, 64.0));
        assert_eq!(english(&marks.labels[0].words), "frames 2 to 3");
        assert_eq!(marks.cells[0].color, gap_color(0, 2));
        assert_eq!(marks.cells[2].color, gap_color(1, 2));
        assert_ne!(gap_color(0, 2), gap_color(1, 2));
    }

    #[test]
    fn gap_cells_map_through_the_inverse_of_the_earlier_frames_alignment() {
        let live = idle_preview(true);
        let preview = live.preview.as_ref().expect("a preview");
        let run = CaptureRun {
            shots: vec![shot(0, MM, Some("a.tif")), shot(0, 2 * MM, Some("b.tif"))],
            report: Some(report(1, &[gap(Some((MM, 2 * MM)), &[(128, 192)])], &[])),
            ..CaptureRun::default()
        };
        assert!(
            live.gap_marks(&run, PANE, full(), true).cells.is_empty(),
            "the earlier frame is not folded yet"
        );
        lock(&preview.state).warps.insert(
            OsString::from("a.tif"),
            (
                Transform::similarity(2.0, 0.0, 10.0, 20.0),
                FoldAlignment::Reference,
            ),
        );
        let marks = live.gap_marks(&run, PANE, full(), true);
        assert_eq!(marks.cells[0].rect, (59.0, 86.0, 32.0, 32.0));
    }

    #[test]
    fn frame_list_marks_a_diverged_frame() {
        let live = idle_preview(true);
        let preview = live.preview.as_ref().expect("a preview");
        let diverged = FoldAlignment::Solved(AlignStatus::Diverged(DivergenceReason::WeakMatch));
        for (file, alignment) in [
            ("a.tif", diverged),
            ("b.tif", FoldAlignment::Solved(AlignStatus::Converged)),
            ("c.tif", FoldAlignment::Reference),
            ("d.tif", FoldAlignment::NotAligned),
        ] {
            fold_reported(preview, file, alignment, None);
        }
        let run = CaptureRun {
            shots: vec![
                shot(0, MM, Some("a.tif")),
                shot(0, 2 * MM, Some("b.tif")),
                shot(0, 3 * MM, Some("c.tif")),
                shot(0, 4 * MM, Some("d.tif")),
                shot(0, 5 * MM, Some("e.tif")),
                shot(0, 6 * MM, None),
                shot(0, 7 * MM, None),
            ],
            missed: BTreeMap::from([(6, "no TIFF after 5 s".to_string())]),
            ..CaptureRun::default()
        };
        let list = frame_list(&run, |frame| live.preview()?.diverged(frame));
        let warnings: Vec<String> = list.rows.iter().map(|row| words(&row.warning)).collect();
        assert_eq!(
            warnings,
            [
                "Not aligned in the preview",
                "",
                "",
                "",
                "",
                "",
                "No frame arrived: no TIFF after 5 s",
            ]
        );
        assert_eq!(english(&list.rows[0].name), "a.tif");
        assert_eq!(english(&list.rows[5].name), "shot 6");
    }

    #[test]
    fn frame_list_header_counts_the_plan_and_names_the_pass() {
        let shots = |n: usize, pass: u32| -> Vec<ShotRecord> {
            (0..n)
                .map(|i| shot(pass, i as i64 * MM, Some(&format!("{i:04}.tif"))))
                .collect()
        };
        let list_of = |run: &CaptureRun| frame_list(run, |_| None);
        let header = |list: &FrameList| (english(&list.count), words(&list.note));
        let words = |count: &str, note: &str| (count.to_string(), note.to_string());

        // A finished run of one frame counts the frame alone.
        let finished = CaptureRun {
            state: CaptureState::Finished,
            shots: shots(1, 0),
            done: 1,
            total: 1,
            ..CaptureRun::default()
        };
        let list = list_of(&finished);
        assert_eq!(header(&list), words("1", "Pass 0"));
        assert_eq!(list.rows[0].color, crate::job::source_color(0, 1));

        // A run short of its end counts against the plan, not a fixed total.
        let running = CaptureRun {
            state: CaptureState::Running,
            shots: shots(4, 0),
            done: 4,
            total: 9,
            ..CaptureRun::default()
        };
        let list = list_of(&running);
        assert_eq!(header(&list), words("4 of 9", "Pass 0"));
        let colours: Vec<_> = list.rows.iter().map(|row| row.color).collect();
        let expected: Vec<_> = (0..4).map(|i| crate::job::source_color(i, 9)).collect();
        assert_eq!(colours, expected, "each frame takes its place in the plan");

        // Inside a re-shoot pass the plan holds the shots made and the pass's targets.
        let reshoot = CaptureRun {
            state: CaptureState::Running,
            shots: shots(14, 1),
            done: 1,
            total: 2,
            report: Some(report(1, &[open_gap(MM, MM)], &[MM, 2 * MM])),
            ..CaptureRun::default()
        };
        let list = list_of(&reshoot);
        assert_eq!(header(&list), words("14 of 15", "Pass 1"));
        assert_eq!(list.rows[13].color, crate::job::source_color(13, 15));

        // Before the first shot the note is empty.
        let list = list_of(&CaptureRun::default());
        assert_eq!(header(&list), words("0 of 0", ""));
    }

    #[test]
    fn live_notices_come_once_per_run_per_kind() {
        let mut live = idle_preview(true);
        let converged = FoldAlignment::Solved(AlignStatus::Converged);
        let diverged = FoldAlignment::Solved(AlignStatus::Diverged(DivergenceReason::WeakMatch));
        let preview = |live: &LiveStack| live.preview.as_ref().expect("a preview").state.clone();
        let fold = |live: &LiveStack, file, alignment, lost| {
            lock(&preview(live)).record(
                OsStr::new(file),
                &FoldReport {
                    tiles_updated: 1,
                    cell_scores: Vec::new(),
                    elapsed: Duration::ZERO,
                    transform: Transform::identity(),
                    alignment,
                    device_lost: lost,
                },
            );
        };

        fold(&live, "a.tif", converged, None);
        assert!(live.take_notices().is_empty(), "nothing went wrong yet");
        fold(&live, "b.tif", diverged, None);
        fold(&live, "c.tif", diverged, None);
        fold(
            &live,
            "d.tif",
            converged,
            Some("the device was lost".to_string()),
        );
        fold(
            &live,
            "e.tif",
            converged,
            Some("the device was lost".to_string()),
        );
        let notices = live.take_notices();
        assert_eq!(notices.len(), 2);
        for notice in &notices {
            assert_eq!((notice.kind, notice.source), (Kind::Warning, Source::Run));
            assert_eq!(notice.project_title, Some(Text::new(TAB_TITLE)));
        }
        assert_eq!(notices[0].title, Text::new(TextKey::PreviewFrameNotAligned));
        assert_eq!(
            notices[0].message,
            Text::new(TextKey::PreviewShowsUnaligned)
        );
        assert_eq!(english(&notices[0].title), "A frame could not be aligned");
        assert_eq!(notices[0].frame.as_deref(), Some("b.tif"));
        assert_eq!(
            context_line(&notices[0]),
            [Text::new(TAB_TITLE), Text::plain("b.tif")]
        );
        assert_eq!(
            english(&notices[0].message),
            "The preview shows it unaligned. The final stack aligns it again."
        );
        assert_eq!(notices[1].title, Text::new(TextKey::PreviewSlower));
        assert_eq!(notices[1].message, Text::new(TextKey::GraphicsCardStopped));
        assert_eq!(english(&notices[1].title), "Preview is slower now");
        assert_eq!(
            english(&notices[1].message),
            "The graphics card stopped responding or ran out of memory. The capture goes on."
        );
        assert_eq!(notices[1].frame, None);
        assert!(live.take_notices().is_empty(), "told once");

        // A new stack of the same run tells nothing again.
        let delivered = live.take_deliveries(vec![CaptureDelivery::NewStack], idle_live_preview);
        assert!(delivered);
        fold(
            &live,
            "f.tif",
            diverged,
            Some("the device was lost".to_string()),
        );
        assert!(live.take_notices().is_empty(), "the run was told already");

        // A fresh Start capture tells each again.
        live.start_run(Some(idle_live_preview(true)));
        assert!(live.take_notices().is_empty(), "nothing folded yet");
        fold(
            &live,
            "g.tif",
            diverged,
            Some("the device was lost".to_string()),
        );
        let again = live.take_notices();
        let titles: Vec<TextKey> = again.iter().map(|notice| notice.title.key).collect();
        assert_eq!(
            titles,
            [TextKey::PreviewFrameNotAligned, TextKey::PreviewSlower]
        );
        assert_eq!(again[0].frame.as_deref(), Some("g.tif"));
    }

    #[test]
    fn gap_chips_stay_under_the_pane_label_and_apart() {
        let label = |x: f32, y: f32| GapLabel {
            anchor: GapCell {
                rect: (x, y, 64.0, 64.0),
                color: [0; 3],
            },
            top: 0.0,
            number: 1,
            words: Text::new(TextKey::LiveGapSpan)
                .value("1.000")
                .value("2.000"),
        };
        let mut labels = [
            label(100.0, 200.0),
            label(110.0, 0.0),
            label(120.0, 10.0),
            label(120.0, 15.0),
        ];
        place_chips(&mut labels, 600.0);
        let tops: Vec<f32> = labels.iter().map(|label| label.top).collect();
        assert_eq!(tops, [176.0, 36.0, 56.0, 76.0]);
    }

    #[test]
    fn gap_colours_of_neighbouring_numbers_differ() {
        for gaps in [2, 5, 12] {
            let colours: Vec<[u8; 3]> = (0..gaps).map(|gap| gap_color(gap, gaps)).collect();
            for pair in colours.windows(2) {
                let apart: u32 = pair[0]
                    .iter()
                    .zip(pair[1])
                    .map(|(&a, b)| u32::from(a.abs_diff(b)))
                    .sum();
                assert!(apart > 100, "{gaps} gaps: {pair:?}");
            }
        }
    }

    fn outcome(passes: Vec<PassReport>, remaining: Vec<FocusGap>) -> reshoot::Outcome {
        reshoot::Outcome {
            summary: sequencer::Summary {
                taken: 8,
                total: 8,
                log: PathBuf::from("/out/run/capture-log.ndjson"),
            },
            coverage: Some(reshoot::Coverage {
                passes,
                remaining,
                missing_nm: Vec::new(),
            }),
        }
    }

    fn open_gap(from_nm: i64, width_nm: i64) -> FocusGap {
        gap(Some((from_nm, from_nm + width_nm)), &[(0, 0)])
    }

    /// `run`'s card while the toolbar offers no Resume.
    fn card_of(run: &CaptureRun) -> Option<RunCard> {
        run_card(run, false)
    }

    fn words_of(texts: &[Text]) -> Vec<String> {
        texts.iter().map(english).collect()
    }

    /// `text` in English; empty without one.
    fn words(text: &Option<Text>) -> String {
        text.as_ref().map(english).unwrap_or_default()
    }

    #[test]
    fn run_card_says_nothing_about_passes_when_none_shot_anything() {
        let narrow = open_gap(MM, 1_000);
        let checked = vec![report(1, std::slice::from_ref(&narrow), &[])];
        let mut run = CaptureRun {
            state: CaptureState::Finished,
            passes: 3,
            min_step_nm: Some(1_000),
            stacks: vec![(0, None, outcome(checked, vec![narrow]))],
            ..CaptureRun::default()
        };
        let card = card_of(&run).expect("a card");
        assert_eq!(
            (card.icon, words(&card.title).as_str()),
            ("flag", "Focus gaps remain")
        );
        assert_eq!(words(&card.heading), "Last run");
        assert_eq!(
            words_of(&card.closing),
            [
                "8 shots done",
                "Re-shoot pass 1: 1 gap flagged, nothing to shoot",
                "Gap 1 is too narrow to re-shoot",
            ]
        );
        run.passes = 0;
        run.stacks[0].2 = outcome(Vec::new(), vec![open_gap(MM, MM)]);
        let card = card_of(&run).expect("a card");
        assert_eq!(words(&card.title), "Focus gaps found");
        assert_eq!(words_of(&card.lines), ["Re-shoot was off."]);
        run.passes = 3;
        let wide = open_gap(MM, MM);
        let shot = report(1, std::slice::from_ref(&wide), &[MM + MM / 2]);
        run.stacks[0].2 = outcome(vec![shot], vec![wide]);
        let card = card_of(&run).expect("a card");
        assert_eq!(
            words(&card.title),
            "Focus gaps remain after 1 re-shoot pass"
        );
        assert!(card.lines.is_empty());
    }

    #[test]
    fn run_card_words_passes_and_verdicts_as_the_capture_run_does() {
        let gaps_of = |n: usize| -> Vec<FocusGap> { (0..n).map(|_| open_gap(MM, MM)).collect() };
        let mut passes = Vec::new();
        for found in 0..3 {
            for missed in 0..3 {
                for targets in [&[][..], &[MM], &[MM, 3 * MM / 2]] {
                    passes.push(PassReport {
                        pass: 2,
                        gaps: gaps_of(found),
                        targets_nm: targets.to_vec(),
                        too_narrow: Vec::new(),
                        missing_nm: vec![MM; missed],
                    });
                }
            }
        }
        for pass in &passes {
            let text = pass_text(pass);
            assert_ne!(text.key, TextKey::Plain, "{pass:?}");
            assert_eq!(english(&text), rig::sentence(&pass.lines()[0]), "{pass:?}");
        }
        let silent = report(1, &[], &[]);
        let shot = report(1, &gaps_of(1), &[MM]);
        let only_missing = PassReport {
            missing_nm: vec![MM],
            ..report(2, &[], &[MM])
        };
        let runs = [
            Vec::new(),
            vec![silent.clone()],
            vec![only_missing.clone()],
            vec![shot.clone()],
            vec![shot.clone(), silent.clone()],
            vec![shot.clone(), shot.clone()],
            vec![silent.clone(), silent],
        ];
        for passes in runs {
            for remaining in [0, 1, 2] {
                for missing in [0, 1, 2] {
                    let coverage = reshoot::Coverage {
                        passes: passes.clone(),
                        remaining: gaps_of(remaining),
                        missing_nm: vec![MM; missing],
                    };
                    let verdict = verdict_text(&coverage);
                    assert_ne!(verdict.key, TextKey::Plain, "{coverage:?}");
                    assert_eq!(
                        english(&verdict),
                        rig::sentence(&coverage.verdict()),
                        "{coverage:?}"
                    );
                    let line = missing_text(&coverage);
                    assert_eq!(
                        line.as_ref().map(english),
                        coverage.missing_line().map(|line| rig::sentence(&line)),
                        "{coverage:?}"
                    );
                    if let Some(line) = line {
                        assert_ne!(line.key, TextKey::Plain);
                    }
                }
            }
        }
    }

    #[test]
    fn run_card_heads_a_running_pass_and_plan_position() {
        let mut run = CaptureRun {
            state: CaptureState::Running,
            position: Some((1, 3)),
            axis_value: (90, "\u{b0}".to_string()),
            ..CaptureRun::default()
        };
        let card = card_of(&run).expect("a card");
        assert_eq!(words(&card.heading), "Turntable");
        assert_eq!(words(&card.title), "Stack 2 of 3: 90 \u{b0}");
        run.report = Some(report(2, &[open_gap(MM, MM)], &[MM]));
        let card = card_of(&run).expect("a card");
        assert_eq!(words(&card.heading), "Re-shoot");
        assert!(words(&card.title).starts_with("Re-shoot pass 2: "));
        assert_eq!((card.icon, card.progress), ("flag", true));
    }

    #[test]
    fn run_card_of_a_plan_lists_positions_apart_and_groups_gaps_with_their_reasons() {
        let narrow = open_gap(2 * MM, 1_000);
        let wide = open_gap(MM, MM);
        let run = CaptureRun {
            state: CaptureState::Finished,
            passes: 1,
            min_step_nm: Some(1_000),
            position: Some((7, 8)),
            stacks: (0..8)
                .map(|index| {
                    let remaining = if index == 1 {
                        vec![wide.clone(), narrow.clone()]
                    } else {
                        Vec::new()
                    };
                    (index, Some(0), outcome(Vec::new(), remaining))
                })
                .collect(),
            ..CaptureRun::default()
        };
        let card = card_of(&run).expect("a card");
        assert_eq!(card.positions.len(), 8);
        assert_eq!(english(&card.positions[0]), "Stack 1 of 8: no focus gaps");
        assert_eq!(english(&card.positions[1]), "Stack 2 of 8: gaps remain");
        assert_eq!(card.title, None);
        assert!(card.lines.is_empty() && card.closing.is_empty());
        let rows: Vec<String> = card
            .rows
            .iter()
            .map(|row| match row {
                CardRow::Heading(text) | CardRow::Note(text) => english(text),
                CardRow::Gap { flag, range } => format!("{} {}", flag.number, english(range)),
            })
            .collect();
        assert_eq!(
            rows,
            [
                "Stack 2",
                "1 1.000 \u{2013} 2.000 mm",
                "2 2.000 \u{2013} 2.001 mm",
                "Gap 2 is too narrow to re-shoot",
            ]
        );
        assert_eq!(card.rows_shown, 4);
    }

    #[test]
    fn run_card_words_each_plan_position_by_its_gaps_and_missing_frames() {
        let gap = open_gap(MM, MM);
        // Per position: whether a pass flagged a gap, the gaps left open and
        // the number of positions left without a frame.
        let cases = [
            (false, false, 1, "1 frame missing"),
            (false, false, 2, "2 frames missing"),
            (false, false, 0, "all frames"),
            (true, false, 0, "gaps closed"),
            (true, true, 1, "gaps, 1 missing"),
            (true, true, 2, "gaps, 2 missing"),
            (true, true, 0, "gaps remain"),
        ];
        let stacks = cases
            .iter()
            .enumerate()
            .map(|(index, &(flagged, open, missing, _))| {
                let gaps = if flagged {
                    vec![gap.clone()]
                } else {
                    Vec::new()
                };
                let mut done = outcome(
                    vec![report(1, &gaps, &[MM])],
                    if open { vec![gap.clone()] } else { Vec::new() },
                );
                let coverage = done.coverage.as_mut().expect("a checked stack");
                coverage.missing_nm = vec![MM; missing];
                (index, Some(0), done)
            })
            .collect();
        let count = cases.len();
        let mut run = CaptureRun {
            state: CaptureState::Finished,
            passes: 1,
            position: Some((count - 1, count)),
            stacks,
            ..CaptureRun::default()
        };
        let expected: Vec<String> = cases
            .iter()
            .enumerate()
            .map(|(index, case)| format!("Stack {} of {count}: {}", index + 1, case.3))
            .collect();
        let positions = |run: &CaptureRun| words_of(&card_of(run).expect("a card").positions);
        assert_eq!(positions(&run), expected);

        // A position left before a resume is worded from its last check.
        run.stacks.remove(0);
        let mut last = report(2, &[], &[]);
        last.missing_nm = vec![MM];
        run.earlier_checks.insert(0, (last, false));
        assert_eq!(positions(&run), expected);

        // Without a re-shoot limit open gaps are only reported; a stack that
        // was not checked reads completed.
        let mut unchecked = outcome(Vec::new(), Vec::new());
        unchecked.coverage = None;
        let run = CaptureRun {
            state: CaptureState::Finished,
            position: Some((1, 2)),
            stacks: vec![
                (0, Some(0), outcome(Vec::new(), vec![gap.clone()])),
                (1, Some(0), unchecked),
            ],
            ..CaptureRun::default()
        };
        let card = card_of(&run).expect("a card");
        assert_eq!(
            words_of(&card.positions),
            ["Stack 1 of 2: gaps reported", "Stack 2 of 2: completed"]
        );
        assert_eq!(words_of(&card.lines), ["Re-shoot was off."]);
    }

    #[test]
    fn run_card_counts_every_shot_of_a_resumed_stack_as_done() {
        let mut done = outcome(Vec::new(), Vec::new());
        done.summary.taken = 3;
        let mut run = CaptureRun {
            state: CaptureState::Finished,
            stacks: vec![(0, None, done)],
            ..CaptureRun::default()
        };
        let closing = |run: &CaptureRun| words_of(&card_of(run).expect("a card").closing);
        assert_eq!(closing(&run), ["8 shots done"]);
        run.stacks[0].2.summary.total = 1;
        assert_eq!(closing(&run), ["1 shots done"]);
    }

    #[test]
    fn default_output_folder_is_the_focusforge_folder_of_pictures() {
        let folder = default_output_folder();
        assert_eq!(
            folder.file_name().and_then(|n| n.to_str()),
            Some("FocusForge")
        );
        let base = directories::UserDirs::new()
            .map(|dirs| {
                dirs.picture_dir()
                    .unwrap_or_else(|| dirs.home_dir())
                    .to_path_buf()
            })
            .unwrap_or_default();
        assert_eq!(folder.parent(), Some(base.as_path()));
    }

    #[test]
    fn capture_view_words_each_state_and_each_progress_line() {
        let states = [
            (CaptureState::Idle, "Ready", ""),
            (CaptureState::Refused, "Ready", ""),
            (CaptureState::Running, "Capturing", "Shot 3 of 18"),
            (CaptureState::Paused, "Paused", "Shot 3 of 18"),
            (CaptureState::Stopped, "Stopped", "Shot 3 of 18"),
            (CaptureState::Failed, "Failed", "Shot 3 of 18"),
            (CaptureState::Finished, "Ready", ""),
        ];
        for (state, word, shot) in states {
            let run = CaptureRun {
                state,
                done: 3,
                total: 18,
                ..CaptureRun::default()
            };
            let view = capture_view(&run, true, 0);
            assert_eq!(english(&view.stage_word), word, "{state:?}");
            assert_eq!(words(&view.shot), shot, "{state:?}");
        }
        let idle = capture_view(&CaptureRun::default(), false, 0);
        assert_eq!(english(&idle.stage_word), "Not ready");

        let reshoot = CaptureRun {
            state: CaptureState::Running,
            done: 1,
            total: 2,
            report: Some(report(2, &[open_gap(MM, MM)], &[MM, 2 * MM])),
            ..CaptureRun::default()
        };
        assert_eq!(
            words(&capture_view(&reshoot, true, 0).shot),
            "Re-shoot pass 2: shot 1 of 2"
        );
    }

    #[test]
    fn capture_view_shows_resume_only_while_a_run_is_unfinished() {
        for state in [
            CaptureState::Idle,
            CaptureState::Stopped,
            CaptureState::Failed,
        ] {
            let run = CaptureRun {
                state,
                ..CaptureRun::default()
            };
            assert_eq!(capture_view(&run, true, 0).toolbar, "idle", "{state:?}");
            assert_eq!(
                capture_view(&run, true, 2).toolbar,
                "resumable",
                "{state:?}"
            );
        }
        let running = CaptureRun {
            state: CaptureState::Running,
            ..CaptureRun::default()
        };
        assert_eq!(capture_view(&running, true, 2).toolbar, "running");
    }

    #[test]
    fn run_card_names_resume_only_while_the_toolbar_offers_it() {
        // Stopped inside its re-shoot pass, a run holds every main-pass shot:
        // no run of the output folder is unfinished and the toolbar shows
        // Start capture alone.
        let stopped = CaptureRun {
            state: CaptureState::Stopped,
            passes: 1,
            done: 8,
            total: 8,
            per_stack: 8,
            shots: (0..8).map(|i| shot(0, i * MM, None)).collect(),
            ..CaptureRun::default()
        };
        let lines = |offered| run_card(&stopped, offered).expect("a card").lines;
        assert!(lines(false).is_empty());
        let unfinished = CaptureRun {
            shots: stopped.shots[..3].to_vec(),
            done: 3,
            passes: 0,
            ..stopped.clone()
        };
        let card = run_card(&unfinished, true).expect("a card");
        assert_eq!(
            words_of(&card.lines),
            ["Resume shoots only what is missing."]
        );
    }

    #[test]
    fn run_card_of_a_run_short_of_its_end_counts_kept_frames() {
        let mut run = CaptureRun {
            state: CaptureState::Failed,
            done: 7,
            total: 13,
            per_stack: 13,
            shots: (0..7).map(|i| shot(0, i * MM, None)).collect(),
            ..CaptureRun::default()
        };
        let title = |run: &CaptureRun| words(&card_of(run).expect("a card").title);
        assert_eq!(title(&run), "7 of 13 frames kept");
        let one = CaptureRun {
            state: CaptureState::Failed,
            total: 1,
            ..CaptureRun::default()
        };
        assert_eq!(title(&one), "0 of 1 frames kept");
        run.state = CaptureState::Stopped;
        run.position = Some((1, 3));
        assert_eq!(title(&run), "20 of 39 frames kept");
        run.card_retired = true;
        assert_eq!(card_of(&run), None);
        for state in [CaptureState::Idle, CaptureState::Refused] {
            let run = CaptureRun {
                state,
                ..CaptureRun::default()
            };
            assert_eq!(card_of(&run), None);
        }
    }

    #[test]
    fn capture_bar_names_the_position_and_pass_and_the_badge_counts_the_plan() {
        let mut run = CaptureRun {
            state: CaptureState::Running,
            done: 1,
            total: 2,
            per_stack: 13,
            position: Some((1, 4)),
            report: Some(report(1, &[open_gap(MM, MM)], &[MM, 2 * MM])),
            ..CaptureRun::default()
        };
        let view = capture_view(&run, true, 0);
        assert_eq!(
            words(&view.shot),
            "Position 2 of 4 \u{b7} re-shoot pass 1: shot 1 of 2"
        );
        assert_eq!(view.badge, "26 / 52");
        run.report = None;
        run.total = 13;
        let view = capture_view(&run, true, 0);
        assert_eq!(words(&view.shot), "Position 2 of 4 \u{b7} shot 1 of 13");
        assert_eq!(view.badge, "14 / 52");
        run.position = None;
        assert_eq!(capture_view(&run, true, 0).badge, "1 / 13");
    }

    #[test]
    fn run_line_shows_scoring_progress() {
        let mut run = CaptureRun {
            state: CaptureState::Running,
            done: 18,
            total: 18,
            scoring: Some((3, 18)),
            ..CaptureRun::default()
        };
        let view = capture_view(&run, true, 0);
        assert_eq!(
            (
                english(&view.stage_word).as_str(),
                words(&view.shot).as_str(),
                view.bar_tone
            ),
            ("Checking", "Frame 3 of 18", "running")
        );
        assert_eq!(view.fraction, 3.0 / 18.0);

        run.position = Some((1, 4));
        assert_eq!(
            words(&capture_view(&run, true, 0).shot),
            "Position 2 of 4 \u{b7} frame 3 of 18"
        );

        run.state = CaptureState::Stopped;
        let view = capture_view(&run, true, 0);
        assert_eq!(
            (
                english(&view.stage_word).as_str(),
                words(&view.shot).as_str(),
                view.fraction
            ),
            ("Stopped", "Position 2 of 4 \u{b7} shot 18 of 18", 1.0)
        );

        let card = card(&Sweep {
            scored: 3,
            total: 8,
            ..swept(SweepState::Running, 8, None)
        });
        assert_eq!(words(&card.swept), "Measuring 3 of 8");
        assert_eq!(card.fraction, 3.0 / 8.0);
    }

    #[test]
    fn range_fields_read_the_minus_sign_the_bar_writes() {
        assert_eq!(number("\u{2212}10.000"), Some(-10.0));
        let mut live = ranged("", "-5", "422.4");
        live.set_range_position(RangeField::Start, -10_000_000);
        let view = live.view(&ParamValues::new(), 1.0, None, &Sweep::default());
        assert_eq!(view.start.text, "\u{2212}10.000");
        assert!(!view.start.invalid);
        assert_eq!(live.frames(), Some(13));
    }

    const MM: i64 = 1_000_000;
    const TRAVEL: (i64, i64) = (-10 * MM, 100 * MM);

    fn axis_at(position_nm: i64) -> AxisState {
        AxisState {
            position_nm: Some(position_nm),
            provenance: Some(Text::new(TextKey::ProvenanceCounted)),
            travel_nm: Some(TRAVEL),
            moving: false,
            last_move: MoveReport::default(),
            frame_source: true,
            second_axis: None,
            sweeping: false,
        }
    }

    #[test]
    fn jog_bar_without_a_rig_greys_every_control() {
        let bar = ranged("-10", "-5", "422.4").jog_bar(None, (100_000, 2_000));
        assert!(!bar.idle && !bar.moving);
        assert!(!bar.start_enabled && !bar.end_enabled);
        assert_eq!(
            (words(&bar.coarse_label), words(&bar.fine_label)),
            ("Coarse 100 \u{00B5}m".into(), "Fine 2 \u{00B5}m".into())
        );
    }

    #[test]
    fn jog_bar_greys_its_ends_while_moving() {
        let live = ranged("-10", "-5", "422.4");
        let idle = live.jog_bar(Some(&axis_at(-10 * MM)), (100_000, 500));
        assert!(idle.idle && !idle.moving && idle.start_enabled && idle.end_enabled);
        assert_eq!(words(&idle.fine_label), "Fine 0.5 \u{00B5}m");
        let moving = AxisState {
            moving: true,
            ..axis_at(100_000)
        };
        let bar = live.jog_bar(Some(&moving), (100_000, 2_000));
        assert!(bar.moving && !bar.idle && !bar.start_enabled && !bar.end_enabled);
    }

    fn moving_at(position_nm: i64) -> AxisState {
        AxisState {
            moving: true,
            ..axis_at(position_nm)
        }
    }

    #[test]
    fn jog_bar_names_a_jog_back_with_its_step_while_moving() {
        let mut live = ranged("-10", "-5", "422.4");
        live.set_jog_motion(JogMotion::Jog {
            direction: -1,
            step_nm: 100_000,
        });
        let bar = live.jog_bar(Some(&moving_at(0)), (100_000, 2_000));
        assert_eq!(words(&bar.motion), "Moving back 100 \u{00B5}m");
    }

    #[test]
    fn jog_bar_names_a_jog_forward_with_its_step_while_moving() {
        let mut live = ranged("-10", "-5", "422.4");
        live.set_jog_motion(JogMotion::Jog {
            direction: 1,
            step_nm: 2_000,
        });
        let bar = live.jog_bar(Some(&moving_at(0)), (100_000, 2_000));
        assert_eq!(words(&bar.motion), "Moving forward 2 \u{00B5}m");
    }

    #[test]
    fn jog_bar_names_the_start_a_go_to_moves_to() {
        let mut live = ranged("-10", "-5", "422.4");
        live.set_jog_motion(JogMotion::GoTo(RangeField::Start, 0));
        let bar = live.jog_bar(Some(&moving_at(0)), (100_000, 2_000));
        assert_eq!(words(&bar.motion), "Moving to Start");
    }

    #[test]
    fn jog_bar_names_the_end_a_go_to_moves_to() {
        let mut live = ranged("-10", "-5", "422.4");
        live.set_jog_motion(JogMotion::GoTo(RangeField::End, 0));
        let bar = live.jog_bar(Some(&moving_at(0)), (100_000, 2_000));
        assert_eq!(words(&bar.motion), "Moving to End");
    }

    #[test]
    fn jog_bar_reads_stopping_after_stop_until_the_move_ends() {
        let mut live = ranged("-10", "-5", "422.4");
        live.set_jog_motion(JogMotion::GoTo(RangeField::End, 0));
        live.set_jog_stopping();
        let bar = live.jog_bar(Some(&moving_at(0)), (100_000, 2_000));
        assert_eq!(words(&bar.motion), "Stopping\u{2026}");
        let ended = live.jog_bar(Some(&axis_at(0)), (100_000, 2_000));
        assert_eq!(ended.motion, None);
        live.set_jog_motion(JogMotion::Jog {
            direction: 1,
            step_nm: 100_000,
        });
        let next = live.jog_bar(Some(&moving_at(0)), (100_000, 2_000));
        assert_eq!(words(&next.motion), "Moving forward 100 \u{00B5}m");
    }

    #[test]
    fn jog_bar_shows_the_raised_step_and_the_refused_jog() {
        let live = ranged("", "", "");
        let raised = AxisState {
            last_move: MoveReport {
                raised_to_nm: Some(1000),
                error: None,
            },
            ..axis_at(0)
        };
        let bar = live.jog_bar(Some(&raised), (100_000, 500));
        assert_eq!(
            words(&bar.note),
            "Step raised to the rail's minimum, 1 \u{00B5}m"
        );
        assert_eq!(bar.error, None);
    }

    #[test]
    fn jog_bar_hands_on_a_backend_move_error_as_it_is() {
        let detail = "Schrittmotor {0} {n} \u{dc}bersicht";
        let error = CaptureError::new(ErrorKind::RefusedMove, detail);
        let failed = AxisState {
            last_move: MoveReport {
                raised_to_nm: None,
                error: Some(JogError::Axis(error.clone())),
            },
            ..axis_at(0)
        };
        let bar = ranged("", "", "").jog_bar(Some(&failed), (100_000, 2_000));
        assert_eq!(bar.error, Some(Text::plain(error.to_string())));
        assert_eq!(bar.message(), (bar.error.as_ref(), "failure"));
    }

    #[test]
    fn jog_bar_reads_a_refused_jog_in_millimetres() {
        let mut live = ranged("", "", "");
        for (direction, target_nm, text) in [
            (
                -1,
                -10_100_000,
                "Jog back: target \u{2212}10.100 mm is outside the travel \u{2212}10 to 100 mm",
            ),
            (
                1,
                100_002_000,
                "Jog forward: target 100.002 mm is outside the travel \u{2212}10 to 100 mm",
            ),
        ] {
            live.set_jog_motion(JogMotion::Jog {
                direction,
                step_nm: 100_000,
            });
            let refused = AxisState {
                last_move: MoveReport {
                    raised_to_nm: None,
                    error: Some(JogError::OutOfTravel {
                        target_nm,
                        lo_nm: TRAVEL.0,
                        hi_nm: TRAVEL.1,
                    }),
                },
                ..axis_at(0)
            };
            let bar = live.jog_bar(Some(&refused), (100_000, 2_000));
            assert_eq!(words(&bar.error), text);
        }
        // A go-to that the rail refused has no jog's name.
        live.set_jog_motion(JogMotion::GoTo(RangeField::End, 0));
        let refused = AxisState {
            last_move: MoveReport {
                raised_to_nm: None,
                error: Some(JogError::OutOfTravel {
                    target_nm: 120 * MM,
                    lo_nm: TRAVEL.0,
                    hi_nm: TRAVEL.1,
                }),
            },
            ..axis_at(0)
        };
        let bar = live.jog_bar(Some(&refused), (100_000, 2_000));
        assert_eq!(
            words(&bar.error),
            "That move would leave the travel (\u{2212}10 to 100 mm)"
        );
    }

    #[test]
    fn go_to_mode_needs_a_set_end_and_enables_only_the_ends_that_parse() {
        let mut live = ranged("", "", "422.4");
        live.set_jog_goto(true);
        let bar = live.jog_bar(Some(&axis_at(0)), (100_000, 2_000));
        assert!(!bar.goto_mode && !bar.goto_available);
        live.edit_range(RangeField::Start, "-10");
        live.set_jog_goto(true);
        let bar = live.jog_bar(Some(&axis_at(0)), (100_000, 2_000));
        assert!(bar.goto_mode && bar.goto_available);
        assert!(bar.start_enabled && !bar.end_enabled);
        assert_eq!(live.go_to_target(RangeField::End, Some(TRAVEL)), None);
        assert_eq!(
            live.go_to_target(RangeField::Start, Some(TRAVEL)),
            Some(-10 * MM)
        );
    }

    #[test]
    fn go_to_marks_the_end_the_axis_stands_on() {
        let mut live = ranged("-10", "-5", "422.4");
        let bar = live.jog_bar(Some(&axis_at(-10 * MM)), (100_000, 2_000));
        assert!(!bar.start_current, "Set mode marks no end");
        live.set_jog_goto(true);
        let bar = live.jog_bar(Some(&axis_at(-10 * MM)), (100_000, 2_000));
        assert!(bar.start_current && !bar.end_current);
    }

    fn summary_row(view: &LiveSettingsView, at: usize) -> String {
        english(&view.summary[at].1)
    }

    #[test]
    fn next_run_counts_the_re_shoot_passes_in_both_forms() {
        let mut live = ranged("-10", "-5", "422.4");
        for (passes, text) in [(1, "1 pass"), (2, "2 passes")] {
            live.step_reshoot(passes - live.reshoot_passes);
            let view = live.view(&ParamValues::new(), 1.0, None, &Sweep::default());
            assert_eq!(summary_row(&view, 2), text);
        }
    }

    #[test]
    fn next_run_dashes_an_unset_end_only_while_a_rig_is_connected() {
        let axis = axis_at(0);
        for (start, end, range) in [
            ("-10", "", "\u{2212}10.000 \u{2192} \u{2014} mm"),
            ("", "-5", "\u{2014} \u{2192} \u{2212}5.000 mm"),
            ("", "abc", "\u{2014} \u{2192} \u{2014} mm"),
        ] {
            let live = ranged(start, end, "422.4");
            let view = live.view(&ParamValues::new(), 1.0, Some(&axis), &Sweep::default());
            let labels: Vec<String> = view.summary.iter().map(|row| english(&row.0)).collect();
            assert_eq!(labels, ["Range", "Step", "Re-shoot"], "{start:?} {end:?}");
            assert_eq!(summary_row(&view, 0), range);
            assert_eq!(summary_row(&view, 1), "422.4 \u{00B5}m");
            assert_eq!(view.info.frames, "");
            assert!(
                live.view(&ParamValues::new(), 1.0, None, &Sweep::default())
                    .summary
                    .is_empty()
            );
        }
    }

    #[test]
    fn next_run_dashes_an_unusable_step_while_a_rig_is_connected() {
        for step in ["", "abc", "0"] {
            let live = ranged("-10", "-5", step);
            let view = live.view(
                &ParamValues::new(),
                1.0,
                Some(&axis_at(0)),
                &Sweep::default(),
            );
            assert_eq!(summary_row(&view, 1), "\u{2014} \u{00B5}m", "{step:?}");
            assert!(
                live.view(&ParamValues::new(), 1.0, None, &Sweep::default())
                    .summary
                    .is_empty()
            );
        }
    }

    #[test]
    fn a_range_outside_the_travel_shows_no_frame_count_or_duration() {
        let live = ranged("-10", "120", "422.4");
        let view = live.view(
            &ParamValues::new(),
            1.0,
            Some(&axis_at(0)),
            &Sweep::default(),
        );
        assert_eq!(
            (view.info.frames.as_str(), view.info.duration.as_str()),
            ("", "")
        );
        assert_eq!(words(&view.info.plan_error), "Outside the travel");
        assert_eq!(summary_row(&view, 0), "\u{2212}10.000 \u{2192} 120.000 mm");
        assert_eq!(summary_row(&view, 1), "422.4 \u{00B5}m");
        let unreported = AxisState {
            travel_nm: None,
            ..axis_at(0)
        };
        for axis in [Some(&unreported), None] {
            let view = live.view(&ParamValues::new(), 1.0, axis, &Sweep::default());
            assert_eq!(
                (view.info.frames.as_str(), view.info.duration.as_str()),
                ("309", "\u{2248} 5 min 9 s")
            );
            assert_eq!(view.info.plan_error, None);
        }
    }

    #[test]
    fn go_to_marks_no_end_while_the_rail_moves() {
        let mut live = ranged("-10", "-5", "422.4");
        live.set_jog_goto(true);
        let moving = AxisState {
            moving: true,
            ..axis_at(-10 * MM)
        };
        let bar = live.jog_bar(Some(&moving), (100_000, 2_000));
        assert!(!bar.start_current && !bar.end_current);
    }

    #[test]
    fn go_to_keeps_each_refused_end_greyed_when_both_lie_outside_the_travel() {
        let mut live = ranged("-20", "120", "422.4");
        live.set_jog_goto(true);
        assert_eq!(live.go_to_target(RangeField::End, Some(TRAVEL)), None);
        assert_eq!(live.go_to_target(RangeField::Start, Some(TRAVEL)), None);
        let bar = live.jog_bar(Some(&axis_at(0)), (100_000, 2_000));
        assert!(!bar.start_enabled && !bar.end_enabled);
        assert_eq!(
            words(&bar.error),
            "Go to start: target \u{2212}20 mm is outside the travel \u{2212}10 to 100 mm"
        );
    }

    #[test]
    fn go_to_refusal_row_yields_to_a_later_move_and_the_end_stays_greyed() {
        let mut live = ranged("-10", "120", "422.4");
        live.set_jog_goto(true);
        assert_eq!(live.go_to_target(RangeField::End, Some(TRAVEL)), None);
        live.set_jog_motion(JogMotion::GoTo(RangeField::Start, -10 * MM));
        let bar = live.jog_bar(Some(&axis_at(-10 * MM)), (100_000, 2_000));
        assert_eq!(bar.error, None);
        assert!(!bar.end_enabled);
    }

    #[test]
    fn go_to_an_end_outside_the_travel_is_refused_and_greys_it_until_the_range_or_travel_changes() {
        let mut live = ranged("-10", "120", "422.4");
        assert!(live.range_outside_travel(Some(TRAVEL)));
        assert!(!live.range_outside_travel(None));
        live.set_jog_goto(true);
        let bar = live.jog_bar(Some(&axis_at(0)), (100_000, 2_000));
        assert!(bar.end_enabled, "End stays enabled until it is pressed");
        assert_eq!(live.go_to_target(RangeField::End, Some(TRAVEL)), None);
        let bar = live.jog_bar(Some(&axis_at(0)), (100_000, 2_000));
        assert_eq!(
            words(&bar.error),
            "Go to end: target 120 mm is outside the travel \u{2212}10 to 100 mm"
        );
        assert!(!bar.end_enabled && bar.start_enabled);
        let wider = AxisState {
            travel_nm: Some((-10 * MM, 200 * MM)),
            ..axis_at(0)
        };
        let bar = live.jog_bar(Some(&wider), (100_000, 2_000));
        assert!(bar.end_enabled && bar.error.is_none(), "another travel");
        live.edit_range(RangeField::End, "50");
        let bar = live.jog_bar(Some(&axis_at(0)), (100_000, 2_000));
        assert!(bar.end_enabled && bar.error.is_none(), "an edited End");
        assert_eq!(live.go_to_target(RangeField::End, None), Some(50 * MM));
    }

    #[test]
    fn info_panel_reads_the_position_with_its_provenance_and_greys_without_a_rig() {
        let live = ranged("-10", "-5", "422.4");
        let info = live
            .view(&ParamValues::new(), 1.0, None, &Sweep::default())
            .info;
        assert_eq!(
            (info.position.as_str(), words(&info.chip), info.connected),
            ("\u{2014} mm", String::new(), false)
        );
        assert_eq!(
            (info.frames.as_str(), info.duration.as_str()),
            ("13", "\u{2248} 13 s"),
            "the plan stands without a rig"
        );
        let axis = axis_at(-10 * MM);
        let info = live
            .view(&ParamValues::new(), 1.0, Some(&axis), &Sweep::default())
            .info;
        assert_eq!(
            (info.position.as_str(), words(&info.chip), info.connected),
            ("\u{2212}10.000 mm", "Counted".into(), true)
        );
    }

    #[test]
    fn info_panel_names_the_first_entry_that_leaves_the_plan_without_frames() {
        for (start, end, step, reason, depth) in [
            ("", "", "", "Start is empty", "\u{2014} mm"),
            ("abc", "-5", "422.4", "Start is not valid", "\u{2014} mm"),
            ("-10", " ", "422.4", "End is empty", "\u{2014} mm"),
            ("-10", "x", "422.4", "End is not valid", "\u{2014} mm"),
            ("-10", "-5", "", "Step is empty", "5.000 mm"),
            ("-10", "-5", "0", "Step is not valid", "5.000 mm"),
            ("-10", "120", "422.4", "Outside the travel", "130.000 mm"),
        ] {
            let view = ranged(start, end, step).view(
                &ParamValues::new(),
                1.0,
                Some(&axis_at(0)),
                &Sweep::default(),
            );
            let info = view.info;
            assert_eq!(
                words(&info.plan_error),
                reason,
                "{start:?} {end:?} {step:?}"
            );
            assert_eq!(info.depth_range, depth, "{start:?} {end:?} {step:?}");
            assert_eq!((info.frames.as_str(), info.duration.as_str()), ("", ""));
        }
    }

    fn swept(state: SweepState, done: usize, range: Option<Result<Range, NoRange>>) -> Sweep {
        let visits = [0, 4, 7, 0]
            .into_iter()
            .enumerate()
            .map(|(i, subject_cells)| Visit {
                position_nm: i as i64 * MM,
                frame: PathBuf::from(format!("frame-{i:04}.tif")),
                subject_cells,
            })
            .collect();
        Sweep {
            state,
            done,
            total: 4,
            scored: 0,
            report: range.map(|range| SearchReport { visits, range }),
        }
    }

    fn card(sweep: &Sweep) -> FindRangeView {
        let mut live = ranged("0", "3", "1000");
        live.open_find_range(true);
        live.edit_find_range(RangeField::Step, "1");
        let axis = AxisState {
            sweeping: sweep.state == SweepState::Running,
            ..axis_at(0)
        };
        live.view(&ParamValues::new(), 1.0, Some(&axis), sweep)
            .find_range
    }

    #[test]
    fn find_range_card_starts_from_the_range_ends_that_parse_and_an_empty_step() {
        let mut live = ranged("-10", "abc", "422.4");
        live.open_find_range(true);
        let view = live
            .view(
                &ParamValues::new(),
                1.0,
                Some(&axis_at(0)),
                &Sweep::default(),
            )
            .find_range;
        assert!(view.open && view.available);
        assert_eq!(view.state, "idle");
        assert_eq!(
            (view.from.text, view.to.text, view.step.text),
            ("-10".into(), String::new(), String::new())
        );
        assert!(!view.search_enabled);
        live.edit_find_range(RangeField::End, "-5");
        // From and To are millimetres, Step micrometres.
        live.edit_find_range(RangeField::Step, "650,5");
        assert_eq!(live.search_nm(), Some((-10 * MM, -5 * MM, 650_500)));
        let view = live
            .view(
                &ParamValues::new(),
                1.0,
                Some(&axis_at(0)),
                &Sweep::default(),
            )
            .find_range;
        assert!(view.search_enabled);
        assert_eq!((view.swept, view.error), (None, None));

        // A card opened again over a shown sweep keeps its fields.
        live.close_find_range();
        live.open_find_range(false);
        assert_eq!(live.search_nm(), Some((-10 * MM, -5 * MM, 650_500)));
    }

    #[test]
    fn find_range_card_counts_the_running_sweep() {
        let view = card(&swept(SweepState::Running, 3, None));
        assert_eq!(view.state, "running");
        assert_eq!(words(&view.swept), "Searching 3 of 4");
        assert_eq!(view.fraction, 0.75);
        assert!(!view.search_enabled, "no second sweep starts");
        assert_eq!((view.subject, view.proposal.as_str()), (None, ""));
    }

    #[test]
    fn find_range_card_shows_the_proposed_range_in_sweep_direction() {
        let proposed = |range| card(&swept(SweepState::Reported, 4, Some(Ok(range))));
        let view = proposed((650_000, 5_200_000));
        assert_eq!(view.state, "proposed");
        assert_eq!(words(&view.swept), "Searching 4 of 4");
        assert_eq!(words(&view.subject), "subject in 2 positions");
        assert_eq!(view.proposal, "0.650 \u{2192} 5.200 mm");
        assert_eq!(
            proposed((5_200_000, -650_000)).proposal,
            "5.200 \u{2192} \u{2212}0.650 mm"
        );
        let mut one = swept(SweepState::Reported, 4, Some(Ok((0, MM))));
        one.report.as_mut().unwrap().visits.truncate(2);
        assert_eq!(words(&card(&one).subject), "subject in 1 position");
    }

    #[test]
    fn find_range_card_refuses_a_sweep_without_a_range_in_the_error_s_words() {
        let view = card(&swept(
            SweepState::Reported,
            4,
            Some(Err(NoRange::NoSubject)),
        ));
        assert_eq!(view.state, "refused");
        assert_eq!(words(&view.error), "No subject found between From and To.");
        assert_eq!(words(&view.swept), "Searching 4 of 4");
        assert_eq!(view.proposal, "");
        let past = card(&swept(
            SweepState::Reported,
            4,
            Some(Err(NoRange::SubjectPastSpan {
                position_nm: 12 * MM,
            })),
        ));
        assert_eq!(
            words(&past.error),
            "Subject goes past 12 mm. Widen From and To."
        );

        let mut failed = swept(SweepState::Failed(Text::plain("the rail said no")), 0, None);
        failed.total = 0;
        let view = card(&failed);
        assert_eq!(
            (view.state, view.error, view.swept),
            ("refused", Some(Text::plain("the rail said no")), None)
        );
        // The error stays on screen when the failure took the rig with it.
        let mut live = ranged("0", "3", "1000");
        live.open_find_range(true);
        assert!(
            live.view(&ParamValues::new(), 1.0, None, &failed)
                .find_range
                .open
        );
        assert!(
            !live
                .view(&ParamValues::new(), 1.0, None, &Sweep::default())
                .find_range
                .open
        );
    }

    #[test]
    fn find_range_row_is_greyed_without_a_rig_or_a_frame_source() {
        let mut live = ranged("0", "3", "1000");
        live.open_find_range(true);
        let view = live
            .view(&ParamValues::new(), 1.0, None, &Sweep::default())
            .find_range;
        assert!(!view.available && !view.open);
        assert_eq!(view.refusal, None, "no line without a rig");

        let blind = AxisState {
            frame_source: false,
            ..axis_at(0)
        };
        let view = live
            .view(&ParamValues::new(), 1.0, Some(&blind), &Sweep::default())
            .find_range;
        assert!(!view.available && !view.open && !view.search_enabled);
        assert_eq!(view.refusal, Some(Text::new(TextKey::FindNeedsFrames)));
    }

    #[test]
    fn use_range_writes_a_reverse_sweep_s_start_above_its_end_and_closes_the_card() {
        let mut live = ranged("0", "6", "422.4");
        live.open_find_range(true);
        live.use_range((5_200_000, -650_000));
        let view = live.view(
            &ParamValues::new(),
            1.0,
            Some(&axis_at(0)),
            &Sweep::default(),
        );
        assert_eq!(
            (view.start.text.as_str(), view.end.text.as_str()),
            ("5.200", "\u{2212}0.650")
        );
        assert!(!view.find_range.open);
        assert_eq!(view.info.depth_range, "5.850 mm");
    }

    fn turntable() -> AxisState {
        AxisState {
            second_axis: Some(AxisCapabilities {
                unit: AxisUnit::Named("degrees".to_string()),
                min_step_nm: Some(5),
                travel_nm: Some((0, 360)),
                ..AxisCapabilities::default()
            }),
            ..axis_at(0)
        }
    }

    /// The view of a 13-frame plan at 1 s a frame over the turntable.
    fn turned(start: &str, step: &str, count: &str) -> LiveSettingsView {
        let mut live = ranged("-10", "-5", "422.4");
        for (id, text) in [
            ("second_axis_start", start),
            ("second_axis_step", step),
            ("second_axis_count", count),
        ] {
            live.edit_second_axis(id, text);
        }
        live.view(
            &ParamValues::new(),
            1.0,
            Some(&turntable()),
            &Sweep::default(),
        )
    }

    fn marked(view: &TurntableView) -> Vec<bool> {
        view.fields.iter().map(|field| field.invalid).collect()
    }

    #[test]
    fn turntable_starts_at_the_schema_defaults_with_no_stacks() {
        let live = ranged("-10", "-5", "422.4");
        let view = live.view(
            &ParamValues::new(),
            1.0,
            Some(&turntable()),
            &Sweep::default(),
        );
        let section = view.turntable.expect("the rig reports a second axis");
        assert_eq!(english(&section.caption), "Travel 0 to 360 degrees");
        assert_eq!(section.unit, "degrees");
        let texts: Vec<&str> = section.fields.iter().map(|f| f.text.as_str()).collect();
        assert_eq!(texts, ["0", "0", "0"]);
        assert_eq!(
            (section.stacks_at.as_str(), section.error, section.stacks),
            ("", None, None)
        );
        let mut unbounded = turntable();
        unbounded.second_axis.as_mut().unwrap().travel_nm = None;
        let view = live.view(
            &ParamValues::new(),
            1.0,
            Some(&unbounded),
            &Sweep::default(),
        );
        assert_eq!(english(&view.turntable.unwrap().caption), "Travel unknown");
        assert_eq!(view.info.frames, "13");
        assert!(
            live.view(
                &ParamValues::new(),
                1.0,
                Some(&axis_at(0)),
                &Sweep::default()
            )
            .turntable
            .is_none()
        );
    }

    #[test]
    fn turntable_multiplies_the_frames_and_duration_by_its_stacks() {
        let view = turned("0", "90", "3");
        assert_eq!(
            (view.info.frames.as_str(), view.info.duration.as_str()),
            ("3 \u{00D7} 13", "\u{2248} 39 s")
        );
        assert_eq!(view.turntable.unwrap().stacks_at, "0, 90, 180");
        let view = turned("0", "90", "4").turntable.unwrap();
        assert_eq!(view.stacks_at, "0, 90, 180, 270");
        let view = turned("0", "50", "7");
        assert_eq!(view.info.frames, "7 \u{00D7} 13");
        assert_eq!(view.turntable.unwrap().stacks_at, "0 \u{2026} 300 degrees");
    }

    #[test]
    fn turntable_refuses_a_plan_in_the_plan_error_s_words_and_marks_its_fields() {
        let view = turned("40", "60", "7");
        let section = view.turntable.expect("shown");
        assert_eq!(
            words(&section.error),
            "400 degrees is outside the turntable's travel (0 to 360)"
        );
        assert_eq!(marked(&section), [false, true, true]);
        assert_eq!(section.stacks, None);
        assert_eq!(
            (view.info.frames.as_str(), view.info.duration.as_str()),
            ("13", "\u{2248} 13 s"),
            "a refused plan counts one stack"
        );
        for (step, error) in [
            ("0", "Step can't be 0 for several stacks"),
            ("1", "Step is below the turntable's minimum of 5 degrees"),
        ] {
            let section = turned("0", step, "2").turntable.unwrap();
            assert_eq!(words(&section.error), error);
            assert_eq!(marked(&section), [false, true, false], "{step}");
        }
        // A refused entry marks its own field and drops the stack prefix.
        let view = turned("0", "90", "-1");
        let section = view.turntable.expect("shown");
        assert_eq!(marked(&section), [false, false, true]);
        assert!(!words(&section.error).is_empty());
        assert_eq!(view.info.frames, "13");
    }

    #[test]
    fn jog_bar_greys_everything_but_stop_during_a_sweep() {
        let mut live = ranged("-10", "-5", "422.4");
        live.set_jog_goto(true);
        let sweeping = AxisState {
            sweeping: true,
            ..axis_at(-10 * MM)
        };
        let bar = live.jog_bar(Some(&sweeping), (100_000, 2_000));
        assert!(bar.sweeping && !bar.idle && !bar.moving);
        assert!(!bar.start_enabled && !bar.end_enabled);
        assert!(!bar.start_current && !bar.end_current);
        assert_eq!(bar.motion, None);
    }

    /// A square 16-bit RGB frame of `side` pixels whose samples depend on `seed`.
    fn live_frame_file(dir: &Path, name: &str, side: u32, seed: u32) -> PathBuf {
        let path = dir.join(name);
        let spec = TiffSpec {
            width: side,
            height: side,
            samples_per_pixel: 3,
            description: None,
        };
        let samples: Vec<u16> = (0..side * side * 3)
            .map(|i| (i.wrapping_mul(seed) % 65_521) as u16)
            .collect();
        let whole = Rect::new(0, 0, side, side);
        let mut writer = TiffWriter::create(&path, spec).expect("the frame is created");
        writer
            .write_tile(whole, &samples)
            .expect("the frame writes");
        writer.finish().expect("the frame finishes");
        path
    }

    /// A frame of smooth texture the aligner registers, moved right by
    /// `shift` pixels.
    #[cfg(feature = "gpu-tests")]
    fn smooth_frame_file(dir: &Path, name: &str, side: u32, shift: u32) -> PathBuf {
        let path = dir.join(name);
        let spec = TiffSpec {
            width: side,
            height: side,
            samples_per_pixel: 3,
            description: None,
        };
        let samples: Vec<u16> = (0..side * side)
            .flat_map(|i| {
                let (x, y) = (f64::from(i % side + shift), f64::from(i / side));
                let value = (30_000.0
                    + 12_000.0 * (0.093 * x + 0.071 * y).sin()
                    + 8_000.0 * (0.047 * x - 0.113 * y).cos()) as u16;
                [value; 3]
            })
            .collect();
        let mut writer = TiffWriter::create(&path, spec).expect("the frame is created");
        writer
            .write_tile(Rect::new(0, 0, side, side), &samples)
            .expect("the frame writes");
        writer.finish().expect("the frame finishes");
        path
    }

    /// Waits until no pushed batch waits for its write.
    fn written(preview: &LivePreview) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while preview.busy() {
            assert!(Instant::now() < deadline, "the preview never settled");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Ends `preview` and waits for its worker to remove its folder, which
    /// would otherwise race the removal of the temporary folder around it.
    fn ended(preview: LivePreview) {
        let LivePreview {
            batches, worker, ..
        } = preview;
        drop(batches);
        worker.join().expect("the worker ends");
    }

    #[test]
    fn live_preview_push_returns_before_the_fold_and_queued_batches_share_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let frames: Vec<PathBuf> = (1..=7)
            .map(|n| live_frame_file(dir.path(), &format!("{n}.tif"), 64, 7919 * n))
            .collect();
        let (preview, release) = LivePreview::held(
            dir.path().join("live"),
            crate::job::host_budget(),
            Duration::MAX,
        );
        // Both pushes come back while the worker cannot fold anything.
        preview.push(frames[..3].to_vec());
        preview.push(frames[3..4].to_vec());
        assert_eq!(preview.planes(), None);
        assert!(preview.busy());
        release.send(()).unwrap();
        written(&preview);
        let planes = preview.planes().expect("a pair is written");
        assert_eq!(
            (planes.frames, planes.writes),
            (4, 2),
            "the first frame writes at once, the rest of two batches share one write"
        );
        assert_eq!((planes.width, planes.height), (64, 64));

        preview.push(frames[4..].to_vec());
        written(&preview);
        let planes = preview.planes().expect("a pair is written");
        assert_eq!(
            (planes.frames, planes.writes),
            (7, 3),
            "one batch, one write when the queue runs dry"
        );
        ended(preview);
    }

    #[test]
    fn live_preview_writes_while_batches_wait() {
        let dir = tempfile::tempdir().unwrap();
        let frames: Vec<PathBuf> = (1..=6)
            .map(|n| live_frame_file(dir.path(), &format!("{n}.tif"), 64, 7919 * n))
            .collect();
        let (preview, release) = LivePreview::held(
            dir.path().join("live"),
            crate::job::host_budget(),
            Duration::ZERO,
        );
        preview.push(frames[..3].to_vec());
        preview.push(frames[3..4].to_vec());
        preview.push(frames[4..].to_vec());
        release.send(()).unwrap();
        written(&preview);
        let planes = preview.planes().expect("a pair is written");
        assert_eq!(
            (planes.frames, planes.writes),
            (6, 6),
            "a write after every folded frame, inside and between batches"
        );
        let folder = planes.composite.parent().unwrap();
        let mut names: Vec<String> = std::fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "composite-5.tif",
                "composite-6.tif",
                "zmap-5.tif",
                "zmap-6.tif"
            ],
            "only the two newest pairs stay"
        );
        ended(preview);
    }

    #[test]
    fn live_preview_of_a_new_stack_reads_the_align_switch() {
        let mut live = LiveStack::new(PathBuf::from("/pictures/FocusForge/live-stack-1"));
        assert!(live.align_frames(), "on by default");
        live.start_preview(Some(idle_live_preview(true)));
        for aligns in [false, true] {
            live.toggle_align_frames();
            assert_eq!(
                live.preview().is_some_and(LivePreview::aligns),
                !aligns,
                "the running preview"
            );
            live.take_deliveries(vec![CaptureDelivery::NewStack], idle_live_preview);
            assert_eq!(
                live.preview().is_some_and(LivePreview::aligns),
                aligns,
                "the new stack's preview"
            );
        }
    }

    #[test]
    fn live_preview_writes_each_pair_anew_and_removes_the_pair_before_last() {
        let dir = tempfile::tempdir().unwrap();
        let preview = LivePreview::new(
            dir.path().join("live"),
            crate::job::host_budget(),
            false,
            None,
        );
        let pairs: Vec<LivePlanes> = (1..=3)
            .map(|n| {
                let frame = live_frame_file(dir.path(), &format!("{n}.tif"), 64, 7919 * n);
                preview.push(vec![frame]);
                written(&preview);
                preview.planes().expect("a pair is written")
            })
            .collect();
        let there = |p: &LivePlanes| (p.composite.exists(), p.zmap.exists());
        let folder = pairs[2].composite.parent().unwrap().to_path_buf();
        assert_ne!(pairs[0].composite, pairs[1].composite);
        assert_ne!(pairs[1].composite, pairs[2].composite);
        assert_ne!(pairs[1].zmap, pairs[2].zmap);
        assert_eq!(there(&pairs[0]), (false, false), "the pair before last");
        assert_eq!(there(&pairs[1]), (true, true));
        assert_eq!(there(&pairs[2]), (true, true));

        // A pair whose removal failed earlier is swept by a later write.
        for name in ["composite-1.tif", "zmap-1.tif"] {
            std::fs::write(folder.join(name), b"stale").unwrap();
        }
        let frame = live_frame_file(dir.path(), "4.tif", 64, 7919 * 4);
        preview.push(vec![frame]);
        written(&preview);
        let newest = preview.planes().expect("a pair is written");
        assert_eq!(newest.writes, 4);
        let mut names: Vec<String> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "composite-3.tif",
                "composite-4.tif",
                "zmap-3.tif",
                "zmap-4.tif"
            ],
            "the planted pair and pair 2 are gone, pairs 3 and 4 stay"
        );

        ended(preview);
        assert!(!folder.exists(), "a dropped preview leaves no folder");
    }

    #[test]
    fn live_preview_ends_on_a_frame_it_cannot_take() {
        let dir = tempfile::tempdir().unwrap();
        let good = live_frame_file(dir.path(), "good.tif", 64, 7919);
        let next = live_frame_file(dir.path(), "next.tif", 64, 104_729);
        let small = live_frame_file(dir.path(), "small.tif", 32, 7919);
        let missing = dir.path().join("missing.tif");
        for bad in [small, missing] {
            let preview = LivePreview::new(
                dir.path().join("live"),
                crate::job::host_budget(),
                false,
                None,
            );
            preview.push(vec![good.clone()]);
            written(&preview);
            let before = preview.planes().expect("the good frame is written");
            preview.push(vec![bad.clone()]);
            preview.push(vec![next.clone()]);
            written(&preview);
            assert!(preview.stopped(), "{bad:?}");
            let reason = lock(&preview.state).failed.clone().expect("a reason");
            let name = bad.file_name().unwrap().to_str().unwrap();
            assert!(reason.contains(name), "{bad:?}: {reason}");
            assert_eq!(reason.contains("32 x 32"), name == "small.tif", "{reason}");
            assert_eq!(
                preview.planes(),
                Some(before.clone()),
                "{bad:?}: the last pair stays"
            );
            assert!(before.composite.exists() && before.zmap.exists(), "{bad:?}");
            preview.push(vec![next.clone()]);
            assert!(!preview.busy(), "{bad:?}: nothing more is folded");
            ended(preview);
        }
    }

    /// Re-runs itself in a child process, since the trace subscriber and the
    /// timing accounting are each set once per process, and counts the spans
    /// of the trace file the child wrote.
    #[cfg(feature = "trace")]
    #[test]
    fn live_preview_records_fold_write_and_registration_spans() {
        const TEST: &str =
            "live_stack::tests::live_preview_records_fold_write_and_registration_spans";
        const CHILD: &str = "FOCUSFORGE_LIVE_PREVIEW_SPAN_CHILD";
        let dir = tempfile::tempdir().unwrap();
        if std::env::var_os(CHILD).is_none() {
            let trace = dir.path().join("trace.json");
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--test-threads=1"])
                .env(CHILD, "1")
                .env("FF_CRASH_MONITOR", "off")
                .env("FOCUSFORGE_TRACE_FILE", &trace)
                .status()
                .expect("the child test starts");
            assert!(status.success(), "the traced child passes");
            let text = std::fs::read_to_string(&trace).expect("the child wrote its trace");
            let events: Vec<serde_json::Value> =
                serde_json::from_str(&text).expect("the trace is one closed array");
            let spans_of = |kind: &str| {
                events
                    .iter()
                    .filter(|event| event["ph"] == "B" && event["name"] == "timing")
                    .filter(|event| {
                        event["args"]["kind"].as_str().map(|k| k.trim_matches('"')) == Some(kind)
                    })
                    .count()
            };
            assert_eq!(spans_of("gui_live_fold"), 6, "one per folded frame");
            assert_eq!(spans_of("gui_live_write"), 6, "one per written pair");
            assert_eq!(
                spans_of("live_register"),
                2,
                "one per aligned frame after the first"
            );
            assert_eq!(
                spans_of("live_fold"),
                2,
                "one per aligned frame after the first"
            );
            assert!(
                spans_of("warp_read") > 0,
                "the aligned fold reads warped tiles"
            );
            return;
        }

        let diagnostics = focusforge_diagnostics::init(&focusforge_diagnostics::Options {
            log_dir: None,
            crash_dir: None,
            verbosity: -1,
        });
        assert!(focusforge_core::timing::timing_enabled());
        let preview = LivePreview::new(
            dir.path().join("live"),
            crate::job::host_budget(),
            false,
            None,
        );
        let frames: Vec<PathBuf> = (1..=3)
            .map(|n| live_frame_file(dir.path(), &format!("{n}.tif"), 64, 7919 * n))
            .collect();
        preview.push(frames[..2].to_vec());
        written(&preview);
        preview.push(frames[2..].to_vec());
        written(&preview);
        assert_eq!(preview.planes().expect("a pair is written").writes, 3);

        let aligned = LivePreview::new(
            dir.path().join("aligned-live"),
            crate::job::host_budget(),
            true,
            None,
        );
        for n in 1..=3 {
            aligned.push(vec![live_frame_file(
                dir.path(),
                &format!("aligned-{n}.tif"),
                256,
                7919 * n,
            )]);
            written(&aligned);
        }
        assert_eq!(aligned.planes().expect("a pair is written").writes, 3);
        drop(diagnostics);
    }

    /// Re-runs itself in a child with every device attempt refused, since the
    /// refusal is read from the environment once per process. The child folds
    /// three frames large enough for the GPU's ECC and pins what the run does.
    #[cfg(feature = "gpu-tests")]
    #[test]
    fn live_stack_out_of_memory() {
        const TEST: &str = "live_stack::tests::live_stack_out_of_memory";
        const CHILD: &str = "FOCUSFORGE_LIVE_STACK_OOM_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--test-threads=1", "--nocapture"])
                .env(CHILD, "1")
                .env("FF_FORCE_OUT_OF_MEMORY", "1..")
                .output()
                .expect("the child test starts");
            print!("{}", String::from_utf8_lossy(&output.stdout));
            assert!(
                output.status.success(),
                "the child passes: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut live = idle_preview(true);
        live.preview = Some(LivePreview::new(
            dir.path().join("live"),
            crate::job::host_budget(),
            true,
            preview_align_backend(true, true, None),
        ));
        let preview = live.preview().expect("a preview");
        for n in 1..=3 {
            preview.push(vec![smooth_frame_file(
                dir.path(),
                &format!("{n}.tif"),
                1800,
                n,
            )]);
            written(preview);
        }
        let writes = preview.planes().expect("a pair is written").writes;
        let notices: Vec<String> = live
            .take_notices()
            .iter()
            .map(|notice| format!("{} / {}", english(&notice.title), english(&notice.message)))
            .collect();
        let aligner = registry::default_align().expect("an aligner is registered");
        let offered = crate::job::align_accelerator(aligner.id(), true, None).is_some();
        ended(live.preview.take().expect("a preview"));
        let line = format!("writes={writes} notices={notices:?} gpu-offered-again={offered}");
        println!("outcome: live-stack-out-of-memory {line}");
        assert_eq!(
            line,
            "writes=3 notices=[\"Preview is slower now / The graphics card stopped responding or ran out of memory. The capture goes on.\"] gpu-offered-again=true"
        );
    }

    #[test]
    fn live_preview_aligns_on_the_gpu_only_when_gpu_processing_is_on() {
        let resolved = |align, gpu| preview_align_backend(align, gpu, None).is_some();
        assert!(resolved(true, true), "an aligning preview with GPU on");
        assert!(!resolved(true, false), "GPU processing off");
        assert!(!resolved(false, true), "a preview that does not align");
        assert!(!resolved(false, false));
        assert!(
            crate::job::align_accelerator("dummy-align", true, None).is_none(),
            "an aligner with no GPU path"
        );
    }
}
