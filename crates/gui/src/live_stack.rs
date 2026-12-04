// SPDX-License-Identifier: GPL-3.0-or-later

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
use focusforge_capture::reshoot::{self, RESHOOT_PARAMS};
use focusforge_capture::run_folder::{RunScan, UnfinishedRun};
use focusforge_capture::search::NoRange;
use focusforge_capture::second_axis::{
    COUNT_ID, Plan, PlanError, SECOND_AXIS_PARAMS, STEP_ID, check_plan,
};
use focusforge_capture::sequencer::{self, SEQUENCER_PARAMS, Start, Summary};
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
use crate::viewport::{PaneDraw, PaneRect, Viewport};

/// The tab strip title of the Live stack tab.
pub(crate) const TAB_TITLE: &str = "Live stack";

/// The bottom bar's stage word, with no run to report, while a capture can
/// start.
const READY: &str = "Ready";

/// The same while none can start.
const NOT_READY: &str = "Not ready";

/// The TIMING fields, in display order.
const TIMING_IDS: [&str; 3] = ["settle_s", "post_shot_s", "frame_timeout_s"];

/// One of the three RANGE fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeField {
    Start,
    End,
    Step,
}

/// One of the search card's three fields, in millimetres.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchField {
    From,
    To,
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
    /// Why the row is greyed: the connected rig has no frame source; empty
    /// otherwise.
    pub refusal: String,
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
    /// `Searching <k> of <n>`; empty while idle, and for a sweep refused before it
    /// had positions.
    pub swept: String,
    /// `k / n`.
    pub fraction: f32,
    /// `subject in <m> positions`; empty unless a range is proposed.
    pub subject: String,
    /// `<a> → <b> mm`, in sweep direction; empty unless a range is proposed.
    pub proposal: String,
    /// Why the sweep was refused, failed or proposes no range.
    pub error: String,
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
    /// `Unit <unit> · travel <lo> to <hi>`.
    pub caption: String,
    /// The unit name the second axis reports.
    pub unit: String,
    /// Start, step and positions.
    pub fields: Vec<TurntableFieldView>,
    /// Up to four second-axis values, otherwise `<first> … <last> <unit>`;
    /// empty for a count of 0.
    pub stacks_at: String,
    /// Why an entry or the plan is refused; empty otherwise.
    pub error: String,
    /// How many stacks the plan shoots; `None` for a count of 0 or a refusal.
    pub stacks: Option<u32>,
}

/// The info panel under the rig header.
#[derive(Debug, Clone, PartialEq)]
pub struct InfoView {
    /// `0.000 mm`; `— mm` while no rig is connected or the read failed. While
    /// the rail moves it is the position read before the move.
    pub position: String,
    /// `estimated` for a rail that counts its steps; empty otherwise.
    pub chip: &'static str,
    pub connected: bool,
    /// `<n>`, or `<m> × <n>` with a second-axis plan of `m` stacks.
    pub frames: String,
    /// `≈ <d> s` over all stacks.
    pub duration: String,
    /// `|End − Start|` as `0.000 mm`; `— mm` until both parse.
    pub depth_range: String,
    /// Why the plan has no frames: an empty or invalid entry, or an end
    /// outside the rig's reported travel; empty while it has frames.
    pub plan_error: String,
}

/// Everything the Settings tab, the toolbar and the NEXT RUN card show.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveSettingsView {
    pub start: RangeFieldView,
    pub end: RangeFieldView,
    pub step: RangeFieldView,
    /// The muted line under Step; empty unless the connected rig reports no
    /// travel.
    pub step_caption: String,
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
    pub output_folder_refusal: Option<&'static str>,
    /// A capture can save into it and it does not exist yet.
    pub output_folder_missing: bool,
    /// NEXT RUN as (label, value); empty while no rig is connected and the
    /// range is not valid.
    pub summary: Vec<(String, String)>,
}

/// The Live stack tab's per-shoot state.
#[derive(Debug)]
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
    goto_refusal: Option<(String, (i64, i64))>,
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

    pub(crate) fn has_preview(&self) -> bool {
        self.preview.is_some()
    }

    pub(crate) fn latest_frame(&self) -> Option<&Path> {
        self.latest_frame.as_deref()
    }

    pub(crate) fn planes(&self) -> Option<LivePlanes> {
        self.preview.as_ref()?.planes()
    }

    /// Whether frames wait for a write.
    pub(crate) fn preview_busy(&self) -> bool {
        self.preview.as_ref().is_some_and(LivePreview::busy)
    }

    /// Whether a failure ended the preview.
    pub(crate) fn preview_stopped(&self) -> bool {
        self.preview.as_ref().is_some_and(LivePreview::stopped)
    }

    /// Why the preview's fold of `frame` failed to register it, if it did.
    pub(crate) fn diverged(&self, frame: &str) -> Option<DivergenceReason> {
        self.preview.as_ref()?.diverged(frame)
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
                "A frame could not be aligned",
                "The preview shows it unaligned. The final stack aligns it again.",
            );
            notice.frame = Some(frame.into_owned());
            notices.push(notice);
        }
        if device_lost && !self.told.1 {
            self.told.1 = true;
            notices.push(Notification::new(
                Kind::Warning,
                Source::Run,
                "Preview is slower now",
                "The graphics card stopped responding. The capture goes on.",
            ));
        }
        for notice in &mut notices {
            notice.project_title = Some(TAB_TITLE.to_string());
        }
        notices
    }

    /// Whether the preview there is aligns its frames.
    pub(crate) fn preview_aligned(&self) -> bool {
        self.preview.as_ref().is_some_and(LivePreview::aligns)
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
                    words: gap_words(gap, "to"),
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
            self.planes().map_or(0, |planes| planes.writes),
            self.preview_stopped(),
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
    pub words: String,
}

/// What the capture run has shot of its current stack.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FrameList {
    /// `n of N frames` of a run still short of its end, `n frames` of a
    /// finished one.
    pub header: String,
    /// The pass under way, or the last frame's.
    pub note: String,
    /// In shot order.
    pub rows: Vec<FrameRow>,
}

/// One shot of the list.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameRow {
    pub name: String,
    /// The rail position the shot reported.
    pub rail: String,
    /// One per gap of the latest check that this position ends.
    pub flags: Vec<GapFlag>,
    /// Why the preview shows the frame unaligned; empty for any other frame.
    pub warning: String,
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
    pub heading: &'static str,
    /// `""`, `"check"` or `"flag"`.
    pub icon: &'static str,
    pub title: String,
    /// The title reports progress.
    pub progress: bool,
    /// A finished plan's line per position, over `lines`, in a scroll area of
    /// their own.
    pub positions: Vec<String>,
    /// Paragraphs over the rows.
    pub lines: Vec<String>,
    pub rows: Vec<CardRow>,
    /// How many of `rows` show without scrolling.
    pub rows_shown: usize,
    /// Paragraphs under the rows.
    pub closing: Vec<String>,
}

/// A one-line row of a run card.
#[derive(Debug, Clone, PartialEq)]
pub enum CardRow {
    /// Names the plan position whose open gaps follow.
    Heading(String),
    /// Why one of the gaps above cannot be shot.
    Note(String),
    /// An open gap: its number and colour, and its rail interval.
    Gap { flag: GapFlag, range: String },
}

/// Gap rows a card shows before it scrolls.
const CARD_GAPS: usize = 4;

const RESUME_NOTE: &str = "Resume shoots only what is missing.";

const NOTHING_RESHOT: &str = "Re-shoot was off.";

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

fn progress_card(run: &CaptureRun) -> Option<RunCard> {
    if let (Some(_), Some(report)) = (run.reshoot_pass(), &run.report) {
        return Some(RunCard {
            heading: "RE-SHOOT",
            icon: "flag",
            title: report.lines().swap_remove(0),
            progress: true,
            ..RunCard::default()
        });
    }
    let (index, count) = run.position?;
    let (value, unit) = &run.axis_value;
    Some(RunCard {
        heading: "TURNTABLE",
        title: format!("Stack {} of {count}: {value} {unit}", index + 1),
        ..RunCard::default()
    })
}

/// A stopped or failed run; a second-axis plan counts all its positions.
fn kept_card(run: &CaptureRun, resumable: bool) -> RunCard {
    let (kept, planned) =
        plan_frames(run).unwrap_or_else(|| (run.shots.len(), planned_frames(run)));
    RunCard {
        heading: "LAST RUN",
        title: format!("{kept} of {planned} frames kept"),
        lines: resumable
            .then(|| RESUME_NOTE.to_string())
            .into_iter()
            .collect(),
        ..RunCard::default()
    }
}

fn finished_card(run: &CaptureRun) -> RunCard {
    let mut card = RunCard {
        heading: "LAST RUN",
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
            let (word, gaps, missing) = match check {
                None => ("completed".to_string(), &[][..], 0),
                Some((reshot, flagged, gaps, missing)) => {
                    let word =
                        position_words(run.passes, reshot, flagged, !gaps.is_empty(), missing);
                    (word, gaps, missing)
                }
            };
            unshot |= run.passes == 0 && (!gaps.is_empty() || missing > 0);
            card.positions
                .push(format!("Stack {} of {count}: {word}", index + 1));
            if !gaps.is_empty() {
                let heading = format!("Stack {}", index + 1);
                card.rows.push(CardRow::Heading(heading));
                card.rows.extend(gap_rows(gaps));
                let notes = too_narrow(gaps, run.min_step_nm)
                    .map(|n| CardRow::Note(format!("Gap {n} is too narrow to re-shoot")));
                card.rows.extend(notes);
            }
        }
    } else if let Some((_, _, outcome)) = run.stacks.first() {
        card.closing.push(completed_words(&outcome.summary));
        if let Some(coverage) = &outcome.coverage {
            let open = !coverage.remaining.is_empty();
            let missing = coverage.missing_line();
            unshot = run.passes == 0 && !coverage.complete();
            card.icon = if coverage.complete() { "check" } else { "flag" };
            let none_shot = coverage
                .passes
                .iter()
                .all(|pass| pass.targets_nm.is_empty());
            card.title = if missing.is_some() {
                coverage.verdict()
            } else if unshot {
                "Focus gaps found".to_string()
            } else if open && none_shot {
                "focus gaps remain".to_string()
            } else {
                coverage.verdict()
            };
            if let Some(pass) = coverage.passes.last() {
                card.closing.push(pass.lines().swap_remove(0));
                let notes = too_narrow(&coverage.remaining, run.min_step_nm)
                    .map(|n| format!("Gap {n} is too narrow to re-shoot"));
                card.closing.extend(notes);
            }
            card.closing.extend(missing);
            card.rows.extend(gap_rows(&coverage.remaining));
        }
    }
    if unshot {
        card.lines.push(NOTHING_RESHOT.to_string());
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
fn position_words(passes: u32, reshot: bool, flagged: bool, open: bool, missing: usize) -> String {
    match (open, missing) {
        (true, 0) if passes == 0 => "gaps reported".to_string(),
        (true, 0) => "gaps remain".to_string(),
        (true, n) => format!("gaps, {n} missing"),
        (false, 0) if !reshot => "no focus gaps".to_string(),
        (false, 0) if flagged => "gaps closed".to_string(),
        (false, 0) => "all frames".to_string(),
        (false, 1) => "1 frame missing".to_string(),
        (false, n) => format!("{n} frames missing"),
    }
}

/// A single stack's completion line.
fn completed_words(summary: &Summary) -> String {
    format!("{} shots done", summary.total)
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
        range: gap_words(gap, "\u{2013}"),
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
            let unnamed = || format!("shot {}", index + 1);
            let unaligned = || {
                shot.frame
                    .as_deref()
                    .and_then(&diverged)
                    .map(|_| "Not aligned in the preview".to_string())
            };
            let warning = run
                .missed
                .get(&index)
                .map(|detail| format!("No frame arrived: {detail}"))
                .or_else(unaligned)
                .unwrap_or_default();
            FrameRow {
                name: shot.frame.clone().unwrap_or_else(unnamed),
                rail: format!("{} mm", millimetres(shot.reported_nm as f64 / 1_000_000.0)),
                flags,
                warning,
            }
        })
        .collect();
    let shot = run.shots.len();
    let header = if run.state == CaptureState::Finished {
        format!("{shot} {}", if shot == 1 { "frame" } else { "frames" })
    } else {
        format!("{shot} of {} frames", planned_frames(run))
    };
    let pass = run.reshoot_pass().or_else(|| Some(run.shots.last()?.pass));
    let note = pass.map_or_else(String::new, |pass| format!("pass {pass}"));
    FrameList { header, note, rows }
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
        // The width is estimated at 7 px a character, which errs wide, so a
        // chip moves down rather than overlaps.
        let digits = label.number.to_string().len();
        let width = 28.0 + 7.0 * (digits + label.words.chars().count()) as f32;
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

/// A gap's rail interval, or its frames where the rail's positions are unknown.
fn gap_words(gap: &FocusGap, between: &str) -> String {
    let mm = |nm: i64| millimetres(nm as f64 / 1_000_000.0);
    match gap.positions_nm {
        Some((a, b)) => format!("{} {between} {} mm", mm(a), mm(b)),
        None => format!("frames {} {between} {}", gap.frames.0, gap.frames.1),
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
    fn diverged(&self, frame: &str) -> Option<DivergenceReason> {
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
    /// `counted` or `read`.
    pub provenance: &'static str,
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
    /// the running sweep, `Searching, swept 3 of 6` or `Stopping…`; empty
    /// while idle.
    pub motion: String,
    pub coarse_label: String,
    pub fine_label: String,
    pub fine: bool,
    pub goto_mode: bool,
    /// Go to can be chosen: Start or End parses.
    pub goto_available: bool,
    pub start_enabled: bool,
    pub end_enabled: bool,
    /// The axis stands on that end in Go to mode.
    pub start_current: bool,
    pub end_current: bool,
    /// The raised-step note; empty without one.
    pub note: String,
    /// The refused go-to or the refused or failed move; empty without one.
    pub error: String,
}

impl JogBarView {
    /// The one message the bottom bar draws for the rail, with its tone: the
    /// running move or sweep, else the refusal, else the note; empty without any.
    pub(crate) fn message(&self) -> (&str, &'static str) {
        if !self.motion.is_empty() {
            (&self.motion, "busy")
        } else if !self.error.is_empty() {
            (&self.error, "failure")
        } else {
            (&self.note, "info")
        }
    }
}

/// The capture run as the toolbar, the Live stack tab's badge and the bottom
/// bar show it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CaptureView {
    /// Which buttons the toolbar holds: `idle` (Start capture), `running`,
    /// `paused`, `stopping` or `resumable` (Resume).
    pub toolbar: &'static str,
    /// `shot n of N` of a running, paused, stopped or failed run, with the
    /// re-shoot pass and the second axis's position it is in.
    pub shot: String,
    /// Why Resume is greyed in `resumable`; empty while it takes input.
    pub resume_reason: String,
    /// Why the last start was refused.
    pub error: String,
    /// The tab badge, `n / N`, over every position of a second axis plan;
    /// empty where `shot` is.
    pub badge: String,
    /// The run behind the badge is running or paused.
    pub badge_live: bool,
    pub stage_word: &'static str,
    pub bar_tone: &'static str,
    pub fraction: f32,
}

/// `run` as the tab shows it; `ready` says a capture can start and
/// `unfinished` counts the runs the output folder holds that a Resume could
/// continue.
pub(crate) fn capture_view(run: &CaptureRun, ready: bool, unfinished: usize) -> CaptureView {
    use CaptureState as State;
    let idle_word = if ready { READY } else { NOT_READY };
    let (stage_word, bar_tone) = match run.state {
        State::Running => ("Capturing", "running"),
        State::Paused => ("Paused", "held"),
        State::Stopped => ("Stopped", "held"),
        State::Failed => ("Failed", "failed"),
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
        stage_word,
        bar_tone,
        ..CaptureView::default()
    };
    if run.state == State::Refused {
        view.error.clone_from(&run.message);
    }
    // A refused run took no shot, and a finished one leaves none to count.
    if matches!(
        run.state,
        State::Running | State::Paused | State::Stopped | State::Failed
    ) {
        view.shot = format!("shot {} of {}", run.done, run.total);
        if let Some(pass) = run.reshoot_pass() {
            view.shot = format!("re-shoot pass {pass}: {}", view.shot);
        }
        if let Some((index, count)) = run.position {
            view.shot = format!("position {} of {count} \u{b7} {}", index + 1, view.shot);
        }
        let (done, total) = plan_frames(run).unwrap_or((run.done, run.total));
        view.badge = format!("{done} / {total}");
        view.badge_live = matches!(run.state, State::Running | State::Paused);
        view.fraction = run.done as f32 / run.total.max(1) as f32;
        if let (State::Running, Some((done, total))) = (run.state, run.scoring) {
            view.stage_word = "Checking";
            view.shot = format!("frame {done} of {total}");
            if let Some((index, count)) = run.position {
                view.shot = format!("position {} of {count} \u{b7} {}", index + 1, view.shot);
            }
            view.fraction = done as f32 / total.max(1) as f32;
        }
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

    /// The last valid entry, or the schema default.
    fn value<'a>(&'a self, desc: &'a ParamDesc) -> &'a ParamValue {
        self.values.get(desc.id.as_str()).unwrap_or(&desc.default)
    }

    /// The field as typed, with its violation line.
    fn field(&self, desc: &ParamDesc) -> FieldView {
        let id = desc.id.as_str();
        let value = self.value(desc);
        FieldView {
            label: desc.label.clone(),
            text: self.typed.get(id).cloned().unwrap_or_else(|| {
                value.as_i64().map_or_else(
                    || {
                        value
                            .as_f64()
                            .expect("TIMING and second-axis parameters are numbers")
                            .to_string()
                    },
                    |whole| whole.to_string(),
                )
            }),
            error: self.errors.get(id).map(violation_text).unwrap_or_default(),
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

/// Why `what` is refused: its target lies outside the travel. Whole
/// millimetres read bare (`100`), others to the micrometre (`−10.100`).
fn travel_refusal(what: &str, target_nm: i64, (lo_nm, hi_nm): (i64, i64)) -> String {
    let mm = |nm: i64| {
        if nm % 1_000_000 == 0 {
            rig::millimetres(nm)
        } else {
            millimetres(nm as f64 / 1e6)
        }
    };
    format!(
        "{what}: target {} mm is outside the travel {} to {} mm",
        mm(target_nm),
        mm(lo_nm),
        mm(hi_nm)
    )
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
fn output_folder_refusal(folder: &Path) -> Option<&'static str> {
    if folder.as_os_str().is_empty() {
        Some("Set an output folder")
    } else if !folder.is_absolute() {
        Some("Give the output folder a full path")
    } else {
        folder
            .ancestors()
            .find(|path| path.exists())
            .is_some_and(|path| !path.is_dir())
            .then_some("This path runs through a file")
    }
}

impl LiveStack {
    pub(crate) fn new(output_folder: PathBuf) -> Self {
        Self {
            start: String::new(),
            end: String::new(),
            step: String::new(),
            timing: Entries::default(),
            second_axis: Entries::default(),
            find_range_open: false,
            find_from: String::new(),
            find_to: String::new(),
            find_step: String::new(),
            reshoot_passes: RESHOOT_PARAMS[0]
                .default
                .as_i64()
                .expect("re-shoot passes defaults to an int"),
            align_frames: true,
            output_folder,
            unfinished: Vec::new(),
            scan: RunScan::default(),
            folder_missing: false,
            jog_fine: false,
            jog_goto: false,
            goto_refused: Vec::new(),
            goto_refusal: None,
            jog_motion: None,
            jog_stopping: false,
            viewport: None,
            preview: None,
            latest_frame: None,
            seen: (0, false),
            told: (false, false),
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

    pub(crate) fn edit_find_range(&mut self, field: SearchField, text: &str) {
        let slot = match field {
            SearchField::From => &mut self.find_from,
            SearchField::To => &mut self.find_to,
            SearchField::Step => &mut self.find_step,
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
            refusal: match axis {
                Some(axis) if !axis.frame_source => rig::FIND_NEEDS_FRAMES.to_string(),
                _ => String::new(),
            },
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
                view.error = error.clone();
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
                        view.subject = format!(
                            "subject in {positions} {}",
                            if positions == 1 {
                                "position"
                            } else {
                                "positions"
                            }
                        );
                        view.proposal = format!(
                            "{} \u{2192} {} mm",
                            millimetres(from as f64 / 1e6),
                            millimetres(to as f64 / 1e6)
                        );
                    }
                    Err(NoRange::NoSubject) => {
                        view.state = "refused";
                        view.error = "No subject found between From and To.".to_string();
                    }
                    Err(NoRange::SubjectPastSpan { position_nm }) => {
                        view.state = "refused";
                        view.error = format!(
                            "Subject goes past {} mm. Widen From and To.",
                            rig::millimetres(position_nm)
                        );
                    }
                }
            }
        }
        if sweep.total > 0 {
            if sweep.state == SweepState::Running && sweep.scored > 0 {
                view.swept = format!("Measuring {} of {}", sweep.scored, sweep.total);
                view.fraction = sweep.scored as f32 / sweep.total as f32;
            } else {
                view.swept = format!("Searching {} of {}", sweep.done, sweep.total);
                view.fraction = sweep.done as f32 / sweep.total as f32;
            }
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
            .map(|desc| (desc.id.clone(), self.second_axis.value(desc).clone()))
            .collect();
        Plan::from_values(&values)
    }

    /// The TURNTABLE section over what the second axis reports in `caps`.
    fn turntable_view(&self, caps: &AxisCapabilities) -> TurntableView {
        let unit = caps.unit.name().to_string();
        let caption = caps.travel_nm.map_or_else(
            || "Travel unknown".to_string(),
            |(lo, hi)| format!("Travel {} to {} {unit}", whole(lo), whole(hi)),
        );
        let plan = self.second_axis_plan();
        let entries: Vec<(&ParamDesc, FieldView)> = SECOND_AXIS_PARAMS
            .iter()
            .map(|desc| (desc, self.second_axis.field(desc)))
            .collect();
        let entry_error = entries
            .iter()
            .map(|(_, field)| &field.error)
            .find(|error| !error.is_empty());
        let refused = plan.and_then(|plan| check_plan(&plan, Some(caps)).err());
        // The fields the plan's refusal marks.
        let marked: &[&str] = match refused {
            Some(PlanError::OutOfTravel { .. }) => &[STEP_ID, COUNT_ID],
            Some(PlanError::ZeroStep { .. } | PlanError::StepBelowMinimum { .. }) => &[STEP_ID],
            _ => &[],
        };
        let error = entry_error
            .cloned()
            .or_else(|| {
                refused.as_ref().map(|refused| match refused {
                    PlanError::OutOfTravel {
                        value,
                        lo,
                        hi,
                        unit,
                    } => format!(
                        "{} {unit} is outside the turntable's travel ({} to {})",
                        whole(*value),
                        whole(*lo),
                        whole(*hi)
                    ),
                    PlanError::StepBelowMinimum { min_step, unit, .. } => {
                        format!("Step is below the turntable's minimum of {min_step} {unit}")
                    }
                    PlanError::ZeroStep { .. } => "Step can't be 0 for several stacks".to_string(),
                    other => other.to_string(),
                })
            })
            .unwrap_or_default();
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
                    invalid: !field.error.is_empty() || marked.contains(&desc.id.as_str()),
                    id: desc.id.clone(),
                    label: field.label,
                    text: field.text,
                })
                .collect(),
            stacks: plan.map(|plan| plan.count).filter(|_| error.is_empty()),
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
                let name = if end == RangeField::Start {
                    "Go to start"
                } else {
                    "Go to end"
                };
                let text = travel_refusal(name, target, (lo, hi));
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
            (false, _, _) | (true, false, None) => String::new(),
            (true, true, _) => "Stopping\u{2026}".to_string(),
            (true, false, Some(JogMotion::Jog { direction, step_nm })) => format!(
                "Moving {} {} \u{00B5}m",
                if direction < 0 { "back" } else { "forward" },
                micrometres(step_nm)
            ),
            (true, false, Some(JogMotion::GoTo(RangeField::Start, _))) => "Moving to Start".into(),
            (true, false, Some(JogMotion::GoTo(..))) => "Moving to End".into(),
        };
        JogBarView {
            idle,
            sweeping,
            moving,
            motion,
            coarse_label: format!("Coarse {} \u{00B5}m", micrometres(steps.0)),
            fine_label: format!("Fine {} \u{00B5}m", micrometres(steps.1)),
            fine: self.jog_fine,
            goto_mode: self.jog_goto,
            goto_available: self.goto_available(),
            start_enabled,
            end_enabled,
            start_current,
            end_current,
            note: last_move
                .and_then(|m| m.raised_to_nm)
                .map(|nm| {
                    format!(
                        "Step raised to the rail's minimum, {} \u{00B5}m",
                        micrometres(nm)
                    )
                })
                .unwrap_or_default(),
            error: refusal
                .map(|(text, _)| text.clone())
                .or_else(|| {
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
                            let name = if direction < 0 {
                                "Jog back"
                            } else {
                                "Jog forward"
                            };
                            travel_refusal(name, target_nm, (lo_nm, hi_nm))
                        }
                        (&JogError::OutOfTravel { lo_nm, hi_nm, .. }, _) => format!(
                            "That move would leave the travel ({} to {} mm)",
                            rig::millimetres(lo_nm),
                            rig::millimetres(hi_nm)
                        ),
                        _ => error.to_string(),
                    })
                })
                .unwrap_or_default(),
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

    /// The value TIMING field `id` holds: the last valid entry, or the
    /// schema default.
    pub(crate) fn timing_value(&self, id: &str) -> f64 {
        self.timing
            .value(timing_desc(id))
            .as_f64()
            .expect("TIMING parameters are floats")
    }

    /// TIMING field `id` as typed, with its violation line.
    pub(crate) fn timing_field(&self, id: &str) -> FieldView {
        self.timing.field(timing_desc(id))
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
    pub(crate) fn output_folder_refusal(&self) -> Option<&'static str> {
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
    /// running or last `sweep`.
    pub(crate) fn view(
        &self,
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
        let entry_error = |name: &str, text: &str, valid: bool| {
            if text.trim().is_empty() {
                Some(format!("{name} is empty"))
            } else {
                (!valid).then(|| format!("{name} is not valid"))
            }
        };
        let plan_error = entry_error("Start", &self.start, number(&self.start).is_some())
            .or_else(|| entry_error("End", &self.end, number(&self.end).is_some()))
            .or_else(|| entry_error("Step", &self.step, step_valid))
            .or_else(|| outside.then(|| "Outside the travel".to_string()))
            .unwrap_or_default();
        let position_nm = axis.and_then(|a| a.position_nm);
        let info = InfoView {
            position: position_nm.map_or_else(
                || "\u{2014} mm".to_string(),
                |nm| format!("{} mm", millimetres(nm as f64 / 1e6)),
            ),
            chip: axis.map_or("", |a| a.provenance),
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
            .map(|&id| (id.to_string(), self.timing_field(id)))
            .collect();
        let (min, max) = reshoot_bounds();
        let summary = if axis.is_some() || frames.is_some() {
            let end_text = |text: &str| number(text).map_or_else(|| "\u{2014}".into(), millimetres);
            let step = number(&self.step)
                .filter(|_| step_valid)
                .map(|step| format!("{} \u{00B5}m", trimmed(step)))
                .unwrap_or_else(|| "\u{2014} \u{00B5}m".into());
            let passes = self.reshoot_passes;
            vec![
                (
                    "Range".to_string(),
                    format!(
                        "{} \u{2192} {} mm",
                        end_text(&self.start),
                        end_text(&self.end)
                    ),
                ),
                ("Step".to_string(), step),
                (
                    "Re-shoot".to_string(),
                    format!("{passes} {}", if passes == 1 { "pass" } else { "passes" }),
                ),
            ]
        } else {
            Vec::new()
        };
        let output_folder_refusal = self.output_folder_refusal();
        LiveSettingsView {
            start: field(&self.start, number(&self.start).is_some()),
            end: field(&self.end, number(&self.end).is_some()),
            step: field(&self.step, step_valid),
            step_caption: String::new(),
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
            output_folder_missing: output_folder_refusal.is_none() && self.folder_missing,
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
) -> Option<String> {
    if calculator_open {
        return Some("Close Step calculator".to_string());
    }
    match rig {
        RigStatus::NoneChosen => Some("Choose a rig".to_string()),
        RigStatus::NotConnected | RigStatus::Connecting | RigStatus::DriverUnconfirmed { .. } => {
            Some("Connect the rig".to_string())
        }
        RigStatus::Failed { words, .. } => Some(format!("Rig not connected: {words}")),
        RigStatus::Connected if !range_valid => Some("Set the range".to_string()),
        RigStatus::Connected if sweeping => Some("Wait for Find range to finish".to_string()),
        RigStatus::Connected if moving => Some("Wait for the rail to stop".to_string()),
        RigStatus::Connected if range_outside_travel => {
            Some("Range is outside the travel".to_string())
        }
        RigStatus::Connected => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifications::context_line;
    use focusforge_capture::AxisUnit;
    use focusforge_capture::reshoot::PassReport;
    use focusforge_capture::search::{NoRange, Range, SearchReport, Visit};
    use focusforge_capture::sequencer::positions;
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
        let view = ranged("1,5", "inf", "100").view(1.0, None, &Sweep::default());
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
        let view = ranged("-10", "-5", "422.4").view(2.5, None, &Sweep::default());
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
        let view = live.view(1.0, None, &Sweep::default());
        assert_eq!(
            (view.start.text, view.end.text, view.step.text),
            ("0.000".into(), "5.000".into(), "422.4".into())
        );
    }

    #[test]
    fn apply_plan_keeps_a_set_start() {
        let mut live = ranged("-10", "", "");
        live.apply_plan(422_400, 5.0);
        let view = live.view(1.0, None, &Sweep::default());
        assert_eq!(
            (view.start.text, view.end.text, view.step.text),
            ("-10".into(), "-5.000".into(), "422.4".into())
        );
    }

    #[test]
    fn apply_plan_with_a_start_that_is_not_a_number_writes_step_only() {
        let mut live = ranged("abc", "7", "100");
        live.apply_plan(422_400, 5.0);
        let view = live.view(1.0, None, &Sweep::default());
        assert_eq!(
            (view.start.text, view.end.text, view.step.text),
            ("abc".into(), "7".into(), "422.4".into())
        );
        assert!(view.start.invalid);
    }

    #[test]
    fn start_capture_reason_follows_the_calculator_then_the_rig_then_the_range() {
        let failed = RigStatus::Failed {
            words: "device not found".to_string(),
            message: "the simulated device is not there".to_string(),
        };
        let unconfirmed = RigStatus::DriverUnconfirmed {
            path: PathBuf::from("driver"),
            hash: "abc".to_string(),
        };
        let cases = [
            (false, RigStatus::NoneChosen, true, Some("Choose a rig")),
            (
                false,
                RigStatus::NotConnected,
                true,
                Some("Connect the rig"),
            ),
            (false, RigStatus::Connecting, true, Some("Connect the rig")),
            (false, unconfirmed, true, Some("Connect the rig")),
            (
                false,
                failed,
                true,
                Some("Rig not connected: device not found"),
            ),
            (false, RigStatus::Connected, false, Some("Set the range")),
            (false, RigStatus::Connected, true, None),
            (
                true,
                RigStatus::Connected,
                true,
                Some("Close Step calculator"),
            ),
            (
                true,
                RigStatus::NoneChosen,
                false,
                Some("Close Step calculator"),
            ),
        ];
        for (calculator_open, rig, range_valid, want) in cases {
            assert_eq!(
                start_capture_reason(calculator_open, &rig, range_valid, false, false, false)
                    .as_deref(),
                want,
                "calculator {calculator_open}, {rig:?}, range valid {range_valid}"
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
                start_capture_reason(false, &connected, range_valid, false, true, true).as_deref(),
                Some(want)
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
                .as_deref(),
                want,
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
                .map(|&(x, y)| focusforge_core::tile::Rect {
                    x,
                    y,
                    width: 64,
                    height: 64,
                })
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

    fn idle_preview(dir: &tempfile::TempDir, align: bool) -> LiveStack {
        let mut live = ranged("", "", "");
        live.preview = Some(idle_live_preview(&dir.path().join("live"), align));
        live
    }

    fn idle_live_preview(folder: &Path, align: bool) -> LivePreview {
        let (created, made) = mpsc::channel();
        let preview = LivePreview::spawn(
            folder.to_path_buf(),
            crate::job::host_budget(),
            align,
            None,
            LIVE_WRITE_INTERVAL,
            move || created.send(()).expect("the test waits for the folder"),
        );
        // A worker creating its folder after its directory is removed brings
        // it back.
        made.recv_timeout(Duration::from_secs(60))
            .expect("the preview makes its folder");
        preview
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
        /// An idle preview under `folder` whose fold of `frame` did not register.
        pub(crate) fn hold_diverged_preview(&mut self, folder: &Path, frame: &str) {
            let preview = idle_live_preview(folder, true);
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
        let dir = tempfile::tempdir().expect("temp dir");
        let live = idle_preview(&dir, false);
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
        assert_eq!(marks.labels[0].words, "1.000 to 2.000 mm");
        // 50 %, the picture inset in the pane.
        let below = draw((0, 0, 512, 512), (72.0, 22.0, 256.0, 256.0));
        let marks = live.gap_marks(&run, PANE, below, false);
        assert_eq!(marks.cells[0].rect, (136.0, 118.0, 32.0, 32.0));
        assert!(marks.labels.is_empty(), "no label while the run runs");
    }

    #[test]
    fn gap_cells_name_a_gap_at_a_visible_cell_or_by_its_frames() {
        let dir = tempfile::tempdir().expect("temp dir");
        let live = idle_preview(&dir, false);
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
        assert_eq!(marks.labels[0].words, "frames 2 to 3");
        assert_eq!(marks.cells[0].color, gap_color(0, 2));
        assert_eq!(marks.cells[2].color, gap_color(1, 2));
        assert_ne!(gap_color(0, 2), gap_color(1, 2));
    }

    #[test]
    fn gap_cells_map_through_the_inverse_of_the_earlier_frames_alignment() {
        let dir = tempfile::tempdir().expect("temp dir");
        let live = idle_preview(&dir, true);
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
        let dir = tempfile::tempdir().expect("temp dir");
        let live = idle_preview(&dir, true);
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
            ],
            ..CaptureRun::default()
        };
        let list = frame_list(&run, |frame| live.diverged(frame));
        let warnings: Vec<&str> = list.rows.iter().map(|row| row.warning.as_str()).collect();
        assert_eq!(warnings, ["Not aligned in the preview", "", "", "", "", ""]);
    }

    #[test]
    fn live_notices_come_once_per_run_per_kind() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut live = idle_preview(&dir, true);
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
            assert_eq!(notice.project_title.as_deref(), Some(TAB_TITLE));
        }
        assert_eq!(notices[0].title, "A frame could not be aligned");
        assert_eq!(notices[0].frame.as_deref(), Some("b.tif"));
        assert_eq!(context_line(&notices[0]), "Live stack · b.tif");
        assert_eq!(
            notices[0].message,
            "The preview shows it unaligned. The final stack aligns it again."
        );
        assert_eq!(notices[1].title, "Preview is slower now");
        assert_eq!(notices[1].frame, None);
        assert!(live.take_notices().is_empty(), "told once");

        // A new stack of the same run tells nothing again.
        let second = dir.path().join("second");
        let delivered = live.take_deliveries(vec![CaptureDelivery::NewStack], |align| {
            idle_live_preview(&second, align)
        });
        assert!(delivered);
        fold(
            &live,
            "f.tif",
            diverged,
            Some("the device was lost".to_string()),
        );
        assert!(live.take_notices().is_empty(), "the run was told already");

        // A fresh Start capture tells each again.
        live.start_run(Some(idle_live_preview(&dir.path().join("third"), true)));
        assert!(live.take_notices().is_empty(), "nothing folded yet");
        fold(
            &live,
            "g.tif",
            diverged,
            Some("the device was lost".to_string()),
        );
        let again = live.take_notices();
        let titles: Vec<&str> = again.iter().map(|notice| notice.title.as_str()).collect();
        assert_eq!(
            titles,
            ["A frame could not be aligned", "Preview is slower now"]
        );
        assert_eq!(again[0].frame.as_deref(), Some("g.tif"));

        // Each dropped preview's worker still removes its folder, which would
        // race the removal of `dir`.
        drop(live);
        let deadline = Instant::now() + Duration::from_secs(60);
        for root in ["live", "second", "third"] {
            let root = dir.path().join(root);
            while std::fs::read_dir(&root)
                .expect("the preview root")
                .next()
                .is_some()
            {
                assert!(Instant::now() < deadline, "a preview folder stayed");
                thread::sleep(Duration::from_millis(5));
            }
        }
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
            words: "1.000 to 2.000 mm".to_string(),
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
            (card.icon, card.title.as_str()),
            ("flag", "focus gaps remain")
        );
        assert_eq!(
            card.closing,
            [
                "8 shots done",
                "re-shoot pass 1: 1 gap flagged, nothing to shoot",
                "Gap 1 is too narrow to re-shoot",
            ]
        );
        run.passes = 0;
        run.stacks[0].2 = outcome(Vec::new(), vec![open_gap(MM, MM)]);
        let card = card_of(&run).expect("a card");
        assert_eq!(card.title, "Focus gaps found");
        assert_eq!(card.lines, [NOTHING_RESHOT]);
        run.passes = 3;
        let wide = open_gap(MM, MM);
        let shot = report(1, std::slice::from_ref(&wide), &[MM + MM / 2]);
        run.stacks[0].2 = outcome(vec![shot], vec![wide]);
        let card = card_of(&run).expect("a card");
        assert_eq!(card.title, "focus gaps remain after 1 re-shoot pass");
        assert!(card.lines.is_empty());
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
        assert_eq!(card.positions[0], "Stack 1 of 8: no focus gaps");
        assert_eq!(card.positions[1], "Stack 2 of 8: gaps remain");
        assert!(card.lines.is_empty() && card.closing.is_empty());
        let rows: Vec<String> = card
            .rows
            .iter()
            .map(|row| match row {
                CardRow::Heading(text) | CardRow::Note(text) => text.clone(),
                CardRow::Gap { flag, range, .. } => format!("{} {range}", flag.number),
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
        assert_eq!(card_of(&run).expect("a card").positions, expected);

        // A position left before a resume is worded from its last check.
        run.stacks.remove(0);
        let mut last = report(2, &[], &[]);
        last.missing_nm = vec![MM];
        run.earlier_checks.insert(0, (last, false));
        assert_eq!(card_of(&run).expect("a card").positions, expected);
    }

    #[test]
    fn run_card_counts_every_shot_of_a_resumed_stack_as_done() {
        let mut done = outcome(Vec::new(), Vec::new());
        done.summary.taken = 3;
        let run = CaptureRun {
            state: CaptureState::Finished,
            stacks: vec![(0, None, done)],
            ..CaptureRun::default()
        };
        assert_eq!(card_of(&run).expect("a card").closing, ["8 shots done"]);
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
        assert_eq!(card.lines, ["Resume shoots only what is missing."]);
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
        let kept = card_of(&run).expect("a card");
        assert_eq!(kept.title, "7 of 13 frames kept");
        run.state = CaptureState::Stopped;
        run.position = Some((1, 3));
        assert_eq!(card_of(&run).expect("a card").title, "20 of 39 frames kept");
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
            view.shot,
            "position 2 of 4 \u{b7} re-shoot pass 1: shot 1 of 2"
        );
        assert_eq!(view.badge, "26 / 52");
        run.report = None;
        run.total = 13;
        let view = capture_view(&run, true, 0);
        assert_eq!(view.shot, "position 2 of 4 \u{b7} shot 1 of 13");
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
            (view.stage_word, view.shot.as_str(), view.bar_tone),
            ("Checking", "frame 3 of 18", "running")
        );
        assert_eq!(view.fraction, 3.0 / 18.0);

        run.position = Some((1, 4));
        assert_eq!(
            capture_view(&run, true, 0).shot,
            "position 2 of 4 \u{b7} frame 3 of 18"
        );

        run.state = CaptureState::Stopped;
        let view = capture_view(&run, true, 0);
        assert_eq!(
            (view.stage_word, view.shot.as_str(), view.fraction),
            ("Stopped", "position 2 of 4 \u{b7} shot 18 of 18", 1.0)
        );

        let card = card(&Sweep {
            scored: 3,
            total: 8,
            ..swept(SweepState::Running, 8, None)
        });
        assert_eq!(card.swept, "Measuring 3 of 8");
        assert_eq!(card.fraction, 3.0 / 8.0);
    }

    #[test]
    fn range_fields_read_the_minus_sign_the_bar_writes() {
        assert_eq!(number("\u{2212}10.000"), Some(-10.0));
        let mut live = ranged("", "-5", "422.4");
        live.set_range_position(RangeField::Start, -10_000_000);
        let view = live.view(1.0, None, &Sweep::default());
        assert_eq!(view.start.text, "\u{2212}10.000");
        assert!(!view.start.invalid);
        assert_eq!(live.frames(), Some(13));
    }

    const MM: i64 = 1_000_000;
    const TRAVEL: (i64, i64) = (-10 * MM, 100 * MM);

    fn axis_at(position_nm: i64) -> AxisState {
        AxisState {
            position_nm: Some(position_nm),
            provenance: "estimated",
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
            (bar.coarse_label.as_str(), bar.fine_label.as_str()),
            ("Coarse 100 \u{00B5}m", "Fine 2 \u{00B5}m")
        );
    }

    #[test]
    fn jog_bar_greys_its_ends_while_moving() {
        let live = ranged("-10", "-5", "422.4");
        let idle = live.jog_bar(Some(&axis_at(-10 * MM)), (100_000, 500));
        assert!(idle.idle && !idle.moving && idle.start_enabled && idle.end_enabled);
        assert_eq!(idle.fine_label, "Fine 0.5 \u{00B5}m");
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
        assert_eq!(bar.motion, "Moving back 100 \u{00B5}m");
    }

    #[test]
    fn jog_bar_names_a_jog_forward_with_its_step_while_moving() {
        let mut live = ranged("-10", "-5", "422.4");
        live.set_jog_motion(JogMotion::Jog {
            direction: 1,
            step_nm: 2_000,
        });
        let bar = live.jog_bar(Some(&moving_at(0)), (100_000, 2_000));
        assert_eq!(bar.motion, "Moving forward 2 \u{00B5}m");
    }

    #[test]
    fn jog_bar_names_the_start_a_go_to_moves_to() {
        let mut live = ranged("-10", "-5", "422.4");
        live.set_jog_motion(JogMotion::GoTo(RangeField::Start, 0));
        let bar = live.jog_bar(Some(&moving_at(0)), (100_000, 2_000));
        assert_eq!(bar.motion, "Moving to Start");
    }

    #[test]
    fn jog_bar_names_the_end_a_go_to_moves_to() {
        let mut live = ranged("-10", "-5", "422.4");
        live.set_jog_motion(JogMotion::GoTo(RangeField::End, 0));
        let bar = live.jog_bar(Some(&moving_at(0)), (100_000, 2_000));
        assert_eq!(bar.motion, "Moving to End");
    }

    #[test]
    fn jog_bar_reads_stopping_after_stop_until_the_move_ends() {
        let mut live = ranged("-10", "-5", "422.4");
        live.set_jog_motion(JogMotion::GoTo(RangeField::End, 0));
        live.set_jog_stopping();
        let bar = live.jog_bar(Some(&moving_at(0)), (100_000, 2_000));
        assert_eq!(bar.motion, "Stopping\u{2026}");
        let ended = live.jog_bar(Some(&axis_at(0)), (100_000, 2_000));
        assert_eq!(ended.motion, "");
        live.set_jog_motion(JogMotion::Jog {
            direction: 1,
            step_nm: 100_000,
        });
        let next = live.jog_bar(Some(&moving_at(0)), (100_000, 2_000));
        assert_eq!(next.motion, "Moving forward 100 \u{00B5}m");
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
        assert_eq!(bar.note, "Step raised to the rail's minimum, 1 \u{00B5}m");
        assert_eq!(bar.error, "");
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
            assert_eq!(bar.error, text);
        }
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
        view.summary[at].1.clone()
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
            let view = live.view(1.0, Some(&axis), &Sweep::default());
            let labels: Vec<&str> = view.summary.iter().map(|row| row.0.as_str()).collect();
            assert_eq!(labels, ["Range", "Step", "Re-shoot"], "{start:?} {end:?}");
            assert_eq!(summary_row(&view, 0), range);
            assert_eq!(summary_row(&view, 1), "422.4 \u{00B5}m");
            assert_eq!(view.info.frames, "");
            assert!(live.view(1.0, None, &Sweep::default()).summary.is_empty());
        }
    }

    #[test]
    fn next_run_dashes_an_unusable_step_while_a_rig_is_connected() {
        for step in ["", "abc", "0"] {
            let live = ranged("-10", "-5", step);
            let view = live.view(1.0, Some(&axis_at(0)), &Sweep::default());
            assert_eq!(summary_row(&view, 1), "\u{2014} \u{00B5}m", "{step:?}");
            assert!(live.view(1.0, None, &Sweep::default()).summary.is_empty());
        }
    }

    #[test]
    fn a_range_outside_the_travel_shows_no_frame_count_or_duration() {
        let live = ranged("-10", "120", "422.4");
        let view = live.view(1.0, Some(&axis_at(0)), &Sweep::default());
        assert_eq!(
            (view.info.frames.as_str(), view.info.duration.as_str()),
            ("", "")
        );
        assert_eq!(view.info.plan_error, "Outside the travel");
        assert_eq!(summary_row(&view, 0), "\u{2212}10.000 \u{2192} 120.000 mm");
        assert_eq!(summary_row(&view, 1), "422.4 \u{00B5}m");
        let unreported = AxisState {
            travel_nm: None,
            ..axis_at(0)
        };
        for axis in [Some(&unreported), None] {
            let view = live.view(1.0, axis, &Sweep::default());
            assert_eq!(
                (view.info.frames.as_str(), view.info.duration.as_str()),
                ("309", "\u{2248} 5 min 9 s")
            );
            assert_eq!(view.info.plan_error, "");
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
            bar.error,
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
        assert_eq!(bar.error, "");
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
            bar.error,
            "Go to end: target 120 mm is outside the travel \u{2212}10 to 100 mm"
        );
        assert!(!bar.end_enabled && bar.start_enabled);
        let wider = AxisState {
            travel_nm: Some((-10 * MM, 200 * MM)),
            ..axis_at(0)
        };
        let bar = live.jog_bar(Some(&wider), (100_000, 2_000));
        assert!(bar.end_enabled && bar.error.is_empty(), "another travel");
        live.edit_range(RangeField::End, "50");
        let bar = live.jog_bar(Some(&axis_at(0)), (100_000, 2_000));
        assert!(bar.end_enabled && bar.error.is_empty(), "an edited End");
        assert_eq!(live.go_to_target(RangeField::End, None), Some(50 * MM));
    }

    #[test]
    fn info_panel_reads_the_position_with_its_provenance_and_greys_without_a_rig() {
        let live = ranged("-10", "-5", "422.4");
        let info = live.view(1.0, None, &Sweep::default()).info;
        assert_eq!(
            (info.position.as_str(), info.chip, info.connected),
            ("\u{2014} mm", "", false)
        );
        assert_eq!(
            (info.frames.as_str(), info.duration.as_str()),
            ("13", "\u{2248} 13 s"),
            "the plan stands without a rig"
        );
        let axis = axis_at(-10 * MM);
        let info = live.view(1.0, Some(&axis), &Sweep::default()).info;
        assert_eq!(
            (info.position.as_str(), info.chip, info.connected),
            ("\u{2212}10.000 mm", "estimated", true)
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
            let view = ranged(start, end, step).view(1.0, Some(&axis_at(0)), &Sweep::default());
            let info = view.info;
            assert_eq!(info.plan_error, reason, "{start:?} {end:?} {step:?}");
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
        live.edit_find_range(SearchField::Step, "1");
        let axis = AxisState {
            sweeping: sweep.state == SweepState::Running,
            ..axis_at(0)
        };
        live.view(1.0, Some(&axis), sweep).find_range
    }

    #[test]
    fn find_range_card_starts_from_the_range_ends_that_parse_and_an_empty_step() {
        let mut live = ranged("-10", "abc", "422.4");
        live.open_find_range(true);
        let view = live
            .view(1.0, Some(&axis_at(0)), &Sweep::default())
            .find_range;
        assert!(view.open && view.available);
        assert_eq!(view.state, "idle");
        assert_eq!(
            (view.from.text, view.to.text, view.step.text),
            ("-10".into(), String::new(), String::new())
        );
        assert!(!view.search_enabled);
        live.edit_find_range(SearchField::To, "-5");
        // From and To are millimetres, Step micrometres.
        live.edit_find_range(SearchField::Step, "650,5");
        assert_eq!(live.search_nm(), Some((-10 * MM, -5 * MM, 650_500)));
        let view = live
            .view(1.0, Some(&axis_at(0)), &Sweep::default())
            .find_range;
        assert!(view.search_enabled);
        assert_eq!((view.swept.as_str(), view.error.as_str()), ("", ""));

        // A card opened again over a shown sweep keeps its fields.
        live.close_find_range();
        live.open_find_range(false);
        assert_eq!(live.search_nm(), Some((-10 * MM, -5 * MM, 650_500)));
    }

    #[test]
    fn find_range_card_counts_the_running_sweep() {
        let view = card(&swept(SweepState::Running, 3, None));
        assert_eq!(view.state, "running");
        assert_eq!(view.swept, "Searching 3 of 4");
        assert_eq!(view.fraction, 0.75);
        assert!(!view.search_enabled, "no second sweep starts");
        assert_eq!((view.subject.as_str(), view.proposal.as_str()), ("", ""));
    }

    #[test]
    fn find_range_card_shows_the_proposed_range_in_sweep_direction() {
        let proposed = |range| card(&swept(SweepState::Reported, 4, Some(Ok(range))));
        let view = proposed((650_000, 5_200_000));
        assert_eq!(view.state, "proposed");
        assert_eq!(view.swept, "Searching 4 of 4");
        assert_eq!(view.subject, "subject in 2 positions");
        assert_eq!(view.proposal, "0.650 \u{2192} 5.200 mm");
        assert_eq!(
            proposed((5_200_000, -650_000)).proposal,
            "5.200 \u{2192} \u{2212}0.650 mm"
        );
        let mut one = swept(SweepState::Reported, 4, Some(Ok((0, MM))));
        one.report.as_mut().unwrap().visits.truncate(2);
        assert_eq!(card(&one).subject, "subject in 1 position");
    }

    #[test]
    fn find_range_card_refuses_a_sweep_without_a_range_in_the_error_s_words() {
        let view = card(&swept(
            SweepState::Reported,
            4,
            Some(Err(NoRange::NoSubject)),
        ));
        assert_eq!(view.state, "refused");
        assert_eq!(view.error, "No subject found between From and To.");
        assert_eq!(view.swept, "Searching 4 of 4");
        assert_eq!(view.proposal, "");

        let mut failed = swept(SweepState::Failed("the rail said no".into()), 0, None);
        failed.total = 0;
        let view = card(&failed);
        assert_eq!(
            (view.state, view.error.as_str(), view.swept.as_str()),
            ("refused", "the rail said no", "")
        );
        // The error stays on screen when the failure took the rig with it.
        let mut live = ranged("0", "3", "1000");
        live.open_find_range(true);
        assert!(live.view(1.0, None, &failed).find_range.open);
        assert!(!live.view(1.0, None, &Sweep::default()).find_range.open);
    }

    #[test]
    fn find_range_row_is_greyed_without_a_rig_or_a_frame_source() {
        let mut live = ranged("0", "3", "1000");
        live.open_find_range(true);
        let view = live.view(1.0, None, &Sweep::default()).find_range;
        assert!(!view.available && !view.open);
        assert_eq!(view.refusal, "", "no line without a rig");

        let blind = AxisState {
            frame_source: false,
            ..axis_at(0)
        };
        let view = live.view(1.0, Some(&blind), &Sweep::default()).find_range;
        assert!(!view.available && !view.open && !view.search_enabled);
        assert_eq!(view.refusal, "Find range needs a rig that sends frames.");
    }

    #[test]
    fn use_range_writes_a_reverse_sweep_s_start_above_its_end_and_closes_the_card() {
        let mut live = ranged("0", "6", "422.4");
        live.open_find_range(true);
        live.use_range((5_200_000, -650_000));
        let view = live.view(1.0, Some(&axis_at(0)), &Sweep::default());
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
        live.view(1.0, Some(&turntable()), &Sweep::default())
    }

    fn marked(view: &TurntableView) -> Vec<bool> {
        view.fields.iter().map(|field| field.invalid).collect()
    }

    #[test]
    fn turntable_starts_at_the_schema_defaults_with_no_stacks() {
        let live = ranged("-10", "-5", "422.4");
        let view = live.view(1.0, Some(&turntable()), &Sweep::default());
        let section = view.turntable.expect("the rig reports a second axis");
        assert_eq!(section.caption, "Travel 0 to 360 degrees");
        assert_eq!(section.unit, "degrees");
        let texts: Vec<&str> = section.fields.iter().map(|f| f.text.as_str()).collect();
        assert_eq!(texts, ["0", "0", "0"]);
        assert_eq!(
            (
                section.stacks_at.as_str(),
                section.error.as_str(),
                section.stacks
            ),
            ("", "", None)
        );
        assert_eq!(view.info.frames, "13");
        assert!(
            live.view(1.0, Some(&axis_at(0)), &Sweep::default())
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
            section.error,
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
            assert_eq!(section.error, error);
            assert_eq!(marked(&section), [false, true, false], "{step}");
        }
        // A refused entry marks its own field and drops the stack prefix.
        let view = turned("0", "90", "-1");
        let section = view.turntable.expect("shown");
        assert_eq!(marked(&section), [false, false, true]);
        assert!(!section.error.is_empty());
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
        assert_eq!(bar.motion, "");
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
        let whole = Rect {
            x: 0,
            y: 0,
            width: side,
            height: side,
        };
        let mut writer = TiffWriter::create(&path, spec).expect("the frame is created");
        writer
            .write_tile(whole, &samples)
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
        let dir = tempfile::tempdir().unwrap();
        let (created, folders) = mpsc::channel();
        let preview = |align| {
            let created = created.clone();
            let made = move || created.send(()).expect("the test waits for the folder");
            let root = dir.path().join("live");
            LivePreview::spawn(
                root,
                crate::job::host_budget(),
                align,
                None,
                LIVE_WRITE_INTERVAL,
                made,
            )
        };
        let mut live = LiveStack::new(PathBuf::from("/pictures/FocusForge/live-stack-1"));
        assert!(live.align_frames(), "on by default");
        live.start_preview(Some(preview(true)));
        for aligns in [false, true] {
            live.toggle_align_frames();
            assert_eq!(live.preview_aligned(), !aligns, "the running preview");
            live.take_deliveries(vec![CaptureDelivery::NewStack], preview);
            assert_eq!(live.preview_aligned(), aligns, "the new stack's preview");
        }
        // A worker creating its folder after `dir` is removed brings `dir` back.
        for _ in 0..3 {
            folders
                .recv_timeout(Duration::from_secs(60))
                .expect("each preview makes its folder");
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
            data_dir: None,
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
