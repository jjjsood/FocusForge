// SPDX-License-Identifier: GPL-3.0-or-later

//! The `Images` dock panel: one row per frame in fuse order, its legend
//! colour, name and capture time, and the copy for the frame-set-change
//! warnings. Plain Rust, no `use slint::` -- `crate::controller` builds
//! `ImagesModel` from a tab's own frame list and exclusion mask and hands
//! it to `crates/ui/ui/shell/dock/images_panel.slint`'s `for` loop; the schema/registry
//! crate is named here so `crate::controller` never has to.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use focusforge_core::io::{CaptureTime, capture_time};
use focusforge_core::project::GridMismatch;
use focusforge_core::timing::{TimingCounter, measurement_scope, record_timing};
use focusforge_core::zmap::{overlay_table, source_color};

/// A frame row's height in the List presentation.
pub const ROW_HEIGHT: f32 = 26.0;
/// A group heading's height.
pub const HEADING_HEIGHT: f32 = 26.0;
/// The space above the Frames heading, below the Results group.
pub const GROUP_GAP: f32 = 12.0;
/// The hidden-checkpoints line when it names one reason.
pub const HIDDEN_LINE_HEIGHT: f32 = 26.0;
/// The hidden-checkpoints line when several reasons wrap it onto a second line.
pub const HIDDEN_WRAPPED_HEIGHT: f32 = 44.0;

/// What a row of the `Images` list is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RowKind {
    #[default]
    Frame,
    ResultsHeading,
    Checkpoint,
    /// The counted line naming checkpoints left out of the list.
    Hidden,
    FramesHeading,
}

/// One row of the `Images` list. A frame row's position in
/// [`ImagesModel::rows`] is not its frame position once the list carries
/// group headings: [`Self::frame`] names the frame.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ImageRow {
    pub kind: RowKind,
    /// The frame position of a [`RowKind::Frame`] row.
    pub frame: Option<usize>,
    /// A checkpoint row's id, or `"held:<index>"` for one not saved yet.
    pub key: Option<String>,
    /// A checkpoint row's method name; `name` then carries its label, if set.
    pub method: String,
    /// A retouch checkpoint's "· N strokes", empty otherwise.
    pub strokes: String,
    /// Role pills of a checkpoint row, in drawing order.
    pub badges: Vec<String>,
    /// A group heading whose rows are hidden.
    pub collapsed: bool,
    /// The row's distance from the top of the list.
    pub top: f32,
    pub height: f32,
    /// Stable source identity for background preview lookup.
    pub path: PathBuf,
    pub chip: [u8; 3],
    pub name: String,
    /// The recorded capture time in stacking mode, or the row's 1-based
    /// position in legend mode -- verbatim, or empty when a capture time is
    /// absent or the source is unresolved.
    pub trailing_text: String,
    /// The complete recorded capture timestamp, or empty when unavailable.
    pub capture_stamp: String,
    pub excluded: bool,
    /// The recorded source is no longer a file on disk.
    pub unresolved: bool,
    /// Whether this is the frame the left canvas pane draws.
    pub selected: bool,
}

/// The `Images` panel's whole state: header and rows.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ImagesModel {
    pub rows: Vec<ImageRow>,
    pub header_text: String,
}

impl ImagesModel {
    /// The height of all rows together.
    pub fn content_height(&self) -> f32 {
        self.rows.last().map_or(0.0, |row| row.top + row.height)
    }

    /// The index of the row showing frame `frame`, `None` while it is hidden
    /// by a collapsed group.
    pub fn row_of_frame(&self, frame: usize) -> Option<usize> {
        self.rows.iter().position(|row| row.frame == Some(frame))
    }

    /// The nearest row from `from` in direction `step` (`-1` up, `1` down)
    /// that can become the source: a resolved frame or a checkpoint.
    /// Headings, the hidden line and unresolved frames are skipped.
    pub fn next_selectable(&self, from: usize, step: isize) -> Option<usize> {
        let mut index = from as isize;
        loop {
            index += step;
            let row = self.rows.get(usize::try_from(index).ok()?)?;
            let selectable = matches!(row.kind, RowKind::Frame | RowKind::Checkpoint);
            if selectable && !row.unresolved {
                return Some(index as usize);
            }
        }
    }
}

/// One checkpoint of the editor's Results group.
#[derive(Debug, Clone, PartialEq)]
pub struct ResultRow {
    pub key: String,
    pub colour: [u8; 3],
    pub label: Option<String>,
    pub method: String,
    /// Local `HH:MM:SS`.
    pub time: String,
    /// Brush strokes among the checkpoint's own ops.
    pub strokes: usize,
    pub badges: Vec<&'static str>,
}

/// The editor list's two groups: the compatible checkpoints above the frames.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Groups {
    pub rows: Vec<ResultRow>,
    /// Checkpoints left out, counted per reason.
    pub hidden: Vec<(GridMismatch, usize)>,
    /// The checkpoint chosen as the brush source.
    pub selected: Option<String>,
    pub results_collapsed: bool,
    pub frames_collapsed: bool,
}

/// Every reason, in the order the hidden line names them.
pub const MISMATCH_ORDER: [GridMismatch; 4] = [
    GridMismatch::SourceFrames,
    GridMismatch::Alignment,
    GridMismatch::Crop,
    GridMismatch::Dimensions,
];

/// "2 hidden: different alignment", or "3 hidden: 2 different alignment, 1
/// different crop" for several reasons; `None` when nothing is hidden.
fn hidden_text(hidden: &[(GridMismatch, usize)]) -> Option<String> {
    let reasons: Vec<_> = hidden.iter().filter(|(_, count)| *count > 0).collect();
    let total: usize = reasons.iter().map(|(_, count)| count).sum();
    let detail = match reasons.as_slice() {
        [] => return None,
        [(reason, _)] => reason.to_string(),
        many => many
            .iter()
            .map(|(reason, count)| format!("{count} {reason}"))
            .collect::<Vec<_>>()
            .join(", "),
    };
    Some(format!("{total} hidden: {detail}"))
}

pub(crate) fn stroke_text(strokes: usize) -> String {
    match strokes {
        0 => String::new(),
        1 => "\u{b7} 1 stroke".to_string(),
        n => format!("\u{b7} {n} strokes"),
    }
}

/// What the `Images` list shows about one source file, read once from disk
/// and keyed by the source's path so it follows the file through sorting
/// and reordering.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FrameMeta {
    pub time: Option<CaptureTime>,
    /// The source was not a file on disk when last read.
    pub unresolved: bool,
}

/// Reads each path's existence and capture time, one header read per
/// existing file.
pub fn read_metadata(paths: &[PathBuf]) -> HashMap<PathBuf, FrameMeta> {
    read_metadata_with_times(paths, &HashMap::new())
}

/// [`read_metadata`], taking an existing file's capture time from `times`
/// when it holds the path instead of reading its header. A path that is not
/// a file is unresolved and untimed either way.
pub(crate) fn read_metadata_with_times(
    paths: &[PathBuf],
    times: &HashMap<PathBuf, Option<CaptureTime>>,
) -> HashMap<PathBuf, FrameMeta> {
    let _scope = measurement_scope("gui_image_metadata");
    paths
        .iter()
        .map(|path| {
            let unresolved = !path.is_file();
            let time = if unresolved {
                None
            } else if let Some(time) = times.get(path) {
                time.clone()
            } else {
                record_timing(TimingCounter::MetadataReads, 1);
                capture_time(path)
            };
            (path.clone(), FrameMeta { time, unresolved })
        })
        .collect()
}

/// Builds one row per frame, in order, from `meta` alone; a path absent from
/// `meta` renders as unresolved. `excluded` shorter than `frames` is read as
/// "not excluded" for the missing tail.
fn build_rows(
    frames: &[PathBuf],
    excluded: &[bool],
    selected: Option<usize>,
    meta: &HashMap<PathBuf, FrameMeta>,
) -> Vec<ImageRow> {
    let total = frames.len().max(1) as u32;
    frames
        .iter()
        .enumerate()
        .map(|(i, path)| {
            let resolved = meta.get(path).filter(|m| !m.unresolved);
            ImageRow {
                frame: Some(i),
                path: path.clone(),
                chip: source_color(i as u16, total),
                name: file_name(path),
                trailing_text: resolved
                    .and_then(|m| m.time.as_ref())
                    .map(|t| time_of_day(&t.text))
                    .unwrap_or_default(),
                capture_stamp: resolved
                    .and_then(|m| m.time.as_ref())
                    .map(|t| t.text.clone())
                    .unwrap_or_default(),
                excluded: excluded.get(i).copied().unwrap_or(false),
                unresolved: resolved.is_none(),
                selected: selected == Some(i),
                ..Default::default()
            }
        })
        .collect()
}

/// One legend row per frame, in position order -- editor mode only ever runs
/// over the frame set its own Z-Map was fused from (`can_edit`'s own gate),
/// so a position *is* its Z-Map source index and the exclusion mask is
/// never consulted: excluding a frame after the fuse changes no index.
/// `chip` is `overlay_table`'s colour for that index, no palette arithmetic.
fn build_legend_rows(
    frames: &[PathBuf],
    selected: Option<usize>,
    meta: &HashMap<PathBuf, FrameMeta>,
) -> Vec<ImageRow> {
    let total = frames.len().max(1) as u32;
    let table = overlay_table(total, None);
    frames
        .iter()
        .enumerate()
        .map(|(i, path)| ImageRow {
            frame: Some(i),
            path: path.clone(),
            chip: table[i],
            name: file_name(path),
            trailing_text: (i + 1).to_string(),
            capture_stamp: String::new(),
            excluded: false,
            unresolved: meta.get(path).is_none_or(|m| m.unresolved),
            selected: selected == Some(i),
            ..Default::default()
        })
        .collect()
}

/// The position seeding lands on: the first not-excluded index, or `0` when
/// every frame is excluded -- a tab holding at least one frame always names
/// exactly one selected position, even a fully excluded one.
pub fn first_included(excluded: &[bool]) -> usize {
    excluded.iter().position(|&x| !x).unwrap_or(0)
}

/// The `HH:MM:SS` tail of a `"YYYY:MM:DD HH:MM:SS"` capture time -- the row
/// shows the time of day, not the date every frame in one stack shares.
/// Verbatim when `text` does not have that exact 19-byte shape.
fn time_of_day(text: &str) -> String {
    if text.len() == 19 {
        text[11..].to_string()
    } else {
        text.to_string()
    }
}

pub(crate) fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Appends `row` below the rows already placed.
fn place(rows: &mut Vec<ImageRow>, mut row: ImageRow, height: f32) {
    row.top = rows.last().map_or(0.0, |last| last.top + last.height);
    row.height = height;
    rows.push(row);
}

/// Builds the whole panel model, the header count and the rows, without
/// touching the disk. `legend` selects the editor's read-only legend (colour
/// and position number from `build_legend_rows`) over stacking's own row
/// builder (capture time, exclusion count). `row_height` is the height of a
/// frame or checkpoint row in the current presentation. `groups` adds the
/// headed Results and Frames groups; `None` lists the frames alone.
pub fn build_model(
    frames: &[PathBuf],
    excluded: &[bool],
    selected: Option<usize>,
    legend: bool,
    meta: &HashMap<PathBuf, FrameMeta>,
    row_height: f32,
    groups: Option<&Groups>,
) -> ImagesModel {
    let frame_rows = if legend {
        build_legend_rows(frames, selected, meta)
    } else {
        build_rows(frames, excluded, selected, meta)
    };
    let header_text = if legend {
        format!(
            "{} frame{}",
            frame_rows.len(),
            if frame_rows.len() == 1 { "" } else { "s" }
        )
    } else {
        let excluded_count = frame_rows.iter().filter(|r| r.excluded).count();
        format!(
            "{} frame{} \u{b7} {} excluded",
            frame_rows.len(),
            if frame_rows.len() == 1 { "" } else { "s" },
            excluded_count
        )
    };
    let mut rows = Vec::with_capacity(frame_rows.len());
    let Some(groups) = groups else {
        for row in frame_rows {
            place(&mut rows, row, row_height);
        }
        return ImagesModel { rows, header_text };
    };
    place(
        &mut rows,
        ImageRow {
            kind: RowKind::ResultsHeading,
            name: "Results".to_string(),
            trailing_text: groups.rows.len().to_string(),
            collapsed: groups.results_collapsed,
            ..Default::default()
        },
        HEADING_HEIGHT,
    );
    if !groups.results_collapsed {
        for result in &groups.rows {
            let row = ImageRow {
                kind: RowKind::Checkpoint,
                key: Some(result.key.clone()),
                chip: result.colour,
                name: result.label.clone().unwrap_or_default(),
                method: result.method.clone(),
                trailing_text: result.time.clone(),
                strokes: stroke_text(result.strokes),
                badges: result.badges.iter().map(|b| b.to_string()).collect(),
                selected: groups.selected.as_deref() == Some(result.key.as_str()),
                ..Default::default()
            };
            place(&mut rows, row, row_height);
        }
        if let Some(text) = hidden_text(&groups.hidden) {
            let reasons = groups.hidden.iter().filter(|(_, n)| *n > 0).count();
            let row = ImageRow {
                kind: RowKind::Hidden,
                name: text,
                ..Default::default()
            };
            let height = if reasons > 1 {
                HIDDEN_WRAPPED_HEIGHT
            } else {
                HIDDEN_LINE_HEIGHT
            };
            place(&mut rows, row, height);
        }
    }
    place(
        &mut rows,
        ImageRow {
            kind: RowKind::FramesHeading,
            name: header_text.clone(),
            collapsed: groups.frames_collapsed,
            ..Default::default()
        },
        GROUP_GAP + HEADING_HEIGHT,
    );
    if !groups.frames_collapsed {
        for row in frame_rows {
            place(&mut rows, row, row_height);
        }
    }
    ImagesModel { rows, header_text }
}

/// The `Name` / `Capture time` sort menu's two entries -- and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameSort {
    Name,
    CaptureTime,
}

/// The permutation `sort` produces over `frames`, each entry the original
/// index now at that position. A frame with no readable capture time sorts
/// after every timed frame, in its original relative order, when sorting by
/// `CaptureTime`. Capture times come from `meta`, never from the disk.
pub fn sort_order(
    frames: &[PathBuf],
    sort: FrameSort,
    meta: &HashMap<PathBuf, FrameMeta>,
) -> Vec<usize> {
    let mut order: Vec<usize> = (0..frames.len()).collect();
    match sort {
        FrameSort::Name => {
            order.sort_by(|&a, &b| file_name(&frames[a]).cmp(&file_name(&frames[b])))
        }
        FrameSort::CaptureTime => order.sort_by(|&a, &b| {
            let time = |i: usize| {
                meta.get(&frames[i])
                    .filter(|m| !m.unresolved)
                    .and_then(|m| m.time.as_ref())
            };
            match (time(a), time(b)) {
                (Some(x), Some(y)) => x.epoch_seconds.cmp(&y.epoch_seconds),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }
        }),
    }
    order
}

/// The permutation a manual drag of the row at `from` to `to` produces:
/// remove-then-insert, the ordinary drag-list semantics. Out-of-range
/// indices leave the order unchanged.
pub fn move_order(len: usize, from: usize, to: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..len).collect();
    if from >= len || to >= len {
        return order;
    }
    let item = order.remove(from);
    order.insert(to, item);
    order
}

/// Which frame-set-changing action a warning is gating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameSetChangeKind {
    Add,
    Move,
    Sort(FrameSort),
    Remove,
}

/// Which button, if any, a warning's `Cancel`/`Confirm` pair defaults to --
/// always `Cancel`: confirming appends a checkpoint and is never the
/// keyboard-default action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultButton {
    Cancel,
}

/// A frame-set-change warning's copy: the counted body line, the info line
/// naming the non-destructive alternative, and which buttons the footer
/// shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameSetWarningCopy {
    pub title: String,
    pub body: String,
    pub info: String,
    pub confirm_label: String,
    pub default_button: DefaultButton,
    /// `Add`, `Move`, `Sort` and `Remove` offer this as a footer button.
    pub new_project_button: bool,
    /// `Remove` only.
    pub exclude_instead_button: bool,
    /// The duplicate question only.
    pub keep_existing_button: bool,
}

impl FrameSetWarningCopy {
    /// The extra footer button's label, placed before the secondary one:
    /// "New project instead" on a question that also offers
    /// "Exclude instead", empty otherwise.
    pub fn tertiary_label(&self) -> &'static str {
        if self.exclude_instead_button && self.new_project_button {
            "New project instead"
        } else {
            ""
        }
    }

    /// The secondary footer button's label -- empty when none applies,
    /// which never happens for a real warning.
    pub fn secondary_label(&self) -> &'static str {
        if self.keep_existing_button {
            "Keep existing"
        } else if self.exclude_instead_button {
            "Exclude instead"
        } else if self.new_project_button {
            "New project instead"
        } else {
            ""
        }
    }
}

/// The copy a warning shows once a project already carries `checkpoint_count`
/// checkpoints -- always at least one, since the warning is unreachable
/// before the first checkpoint.
pub fn frame_set_warning_copy(
    kind: FrameSetChangeKind,
    checkpoint_count: usize,
) -> FrameSetWarningCopy {
    let body = format!(
        "The whole stack is fused from scratch. This project already holds {checkpoint_count} checkpoint{}, and confirming keeps every one of them.",
        if checkpoint_count == 1 { "" } else { "s" }
    );
    let (title, confirm_label, new_project_button, exclude_instead_button, info) = match kind {
        FrameSetChangeKind::Add => (
            "Add frames and fuse again?".to_string(),
            "Add and re-fuse".to_string(),
            true,
            false,
            "Or start a new project with the same settings instead.".to_string(),
        ),
        FrameSetChangeKind::Move => (
            "Reorder and fuse again?".to_string(),
            "Move and re-fuse".to_string(),
            true,
            false,
            "Or start a new project with the same settings instead.".to_string(),
        ),
        FrameSetChangeKind::Sort(order) => (
            match order {
                FrameSort::Name => "Sort by name and fuse again?",
                FrameSort::CaptureTime => "Sort by capture time and fuse again?",
            }
            .to_string(),
            "Sort and re-fuse".to_string(),
            true,
            false,
            "Or start a new project with the same settings instead.".to_string(),
        ),
        FrameSetChangeKind::Remove => (
            "Remove and fuse again?".to_string(),
            "Remove and re-fuse".to_string(),
            true,
            true,
            "You can also start a new project with the same settings instead.".to_string(),
        ),
    };
    FrameSetWarningCopy {
        title,
        body,
        info,
        confirm_label,
        default_button: DefaultButton::Cancel,
        new_project_button,
        exclude_instead_button,
        keep_existing_button: false,
    }
}

/// The duplicate question's copy: up to five conflicting frame names, then
/// "and N more".
pub fn duplicate_question_copy(names: &[String]) -> FrameSetWarningCopy {
    let title = format!(
        "Replace {} existing image{}?",
        names.len(),
        if names.len() == 1 { "" } else { "s" }
    );
    let body = if names.len() <= 5 {
        names.join(", ")
    } else {
        format!("{} and {} more", names[..5].join(", "), names.len() - 5)
    };
    FrameSetWarningCopy {
        title,
        body,
        info: "New images are added either way.".to_string(),
        confirm_label: "Replace".to_string(),
        default_button: DefaultButton::Cancel,
        new_project_button: false,
        exclude_instead_button: false,
        keep_existing_button: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_timed(dir: &Path, name: &str, when: Option<&str>) -> PathBuf {
        let path = dir.join(name);
        focusforge_core::io::test_frames::write_frame_with_capture_time(&path, 4, 4, when)
            .expect("a synthetic frame must write");
        path
    }

    #[test]
    fn every_frame_gets_its_own_colour_and_no_row_carries_an_index() {
        let dir = tempfile::tempdir().unwrap();
        let frames: Vec<PathBuf> = (0..3)
            .map(|i| {
                write_timed(
                    dir.path(),
                    &format!("{i:02}.tif"),
                    Some("2026:08:29 10:00:00"),
                )
            })
            .collect();
        let model = build_model(
            &frames,
            &[false, false, false],
            None,
            false,
            &read_metadata(&frames),
            ROW_HEIGHT,
            None,
        );
        assert_eq!(model.rows.len(), 3);
        assert_eq!(model.header_text, "3 frames \u{b7} 0 excluded");
        assert_ne!(model.rows[0].chip, model.rows[1].chip);
    }

    #[test]
    fn rows_come_from_the_metadata_map_not_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let frames = vec![
            write_timed(dir.path(), "00.tif", Some("2026:08:29 10:00:00")),
            write_timed(dir.path(), "01.tif", Some("2026:08:29 11:30:00")),
        ];
        let mut meta = read_metadata(&frames);
        std::fs::remove_file(&frames[0]).unwrap();
        std::fs::remove_file(&frames[1]).unwrap();
        meta.remove(&frames[1]);
        let model = build_model(
            &frames,
            &[false, false],
            None,
            false,
            &meta,
            ROW_HEIGHT,
            None,
        );
        assert!(!model.rows[0].unresolved);
        assert_eq!(model.rows[0].trailing_text, "10:00:00");
        assert!(model.rows[1].unresolved);
        assert_eq!(model.rows[1].trailing_text, "");
    }

    #[test]
    fn an_absent_capture_time_is_empty_text_with_no_fabricated_value() {
        let dir = tempfile::tempdir().unwrap();
        let frames = vec![
            write_timed(dir.path(), "00.tif", Some("2026:08:29 10:00:00")),
            write_timed(dir.path(), "01.tif", None),
        ];
        let model = build_model(
            &frames,
            &[false, false],
            None,
            false,
            &read_metadata(&frames),
            ROW_HEIGHT,
            None,
        );
        assert_eq!(model.rows[1].trailing_text, "");
        assert!(!model.rows[1].unresolved);
    }

    #[test]
    fn an_unresolved_source_carries_no_fabricated_time() {
        let frames = [PathBuf::from("/does/not/exist.tif")];
        let model = build_model(
            &frames,
            &[false],
            None,
            false,
            &read_metadata(&frames),
            ROW_HEIGHT,
            None,
        );
        assert!(model.rows[0].unresolved);
        assert_eq!(model.rows[0].trailing_text, "");
    }

    #[test]
    fn excluding_is_counted_in_the_header() {
        let dir = tempfile::tempdir().unwrap();
        let frames: Vec<PathBuf> = (0..2)
            .map(|i| {
                write_timed(
                    dir.path(),
                    &format!("{i:02}.tif"),
                    Some("2026:08:29 10:00:00"),
                )
            })
            .collect();
        let model = build_model(
            &frames,
            &[true, false],
            None,
            false,
            &read_metadata(&frames),
            ROW_HEIGHT,
            None,
        );
        assert_eq!(model.header_text, "2 frames \u{b7} 1 excluded");
    }

    #[test]
    fn sort_by_name_is_lexicographic() {
        let frames = vec![PathBuf::from("b.tif"), PathBuf::from("a.tif")];
        assert_eq!(
            sort_order(&frames, FrameSort::Name, &HashMap::new()),
            vec![1, 0]
        );
    }

    #[test]
    fn sort_by_capture_time_puts_untimed_frames_last() {
        let dir = tempfile::tempdir().unwrap();
        let frames = vec![
            write_timed(dir.path(), "later.tif", Some("2026:08:29 12:00:00")),
            write_timed(dir.path(), "untimed.tif", None),
            write_timed(dir.path(), "earlier.tif", Some("2026:08:29 10:00:00")),
        ];
        let meta = read_metadata(&frames);
        assert_eq!(
            sort_order(&frames, FrameSort::CaptureTime, &meta),
            vec![2, 0, 1]
        );
    }

    #[test]
    fn sort_by_capture_time_reads_the_cached_times() {
        let dir = tempfile::tempdir().unwrap();
        let frames = vec![
            write_timed(dir.path(), "a.tif", Some("2026:08:29 12:00:00")),
            write_timed(dir.path(), "b.tif", Some("2026:08:29 09:00:00")),
            write_timed(dir.path(), "c.tif", Some("2026:08:29 10:00:00")),
        ];
        let meta = read_metadata(&frames);
        for path in &frames {
            std::fs::remove_file(path).unwrap();
        }
        assert_eq!(
            sort_order(&frames, FrameSort::CaptureTime, &meta),
            vec![1, 2, 0]
        );
    }

    #[test]
    fn move_order_is_remove_then_insert() {
        assert_eq!(move_order(4, 0, 2), vec![1, 2, 0, 3]);
        assert_eq!(move_order(4, 3, 0), vec![3, 0, 1, 2]);
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn stacking_groups_put_results_above_the_counted_frames_heading() {
        let dir = tempfile::tempdir().unwrap();
        let frames: Vec<PathBuf> = (0..2)
            .map(|i| write_timed(dir.path(), &format!("{i:02}.tif"), None))
            .collect();
        let groups = Groups {
            rows: vec![ResultRow {
                key: "held:0".to_string(),
                colour: [10, 20, 30],
                label: None,
                method: "Details".to_string(),
                time: "10:00:00".to_string(),
                strokes: 0,
                badges: vec!["BASE"],
            }],
            hidden: vec![(GridMismatch::Alignment, 1)],
            ..Groups::default()
        };
        let model = build_model(
            &frames,
            &[false, true],
            None,
            false,
            &read_metadata(&frames),
            ROW_HEIGHT,
            Some(&groups),
        );
        let kinds: Vec<_> = model.rows.iter().map(|row| row.kind).collect();
        assert_eq!(
            kinds,
            vec![
                RowKind::ResultsHeading,
                RowKind::Checkpoint,
                RowKind::Hidden,
                RowKind::FramesHeading,
                RowKind::Frame,
                RowKind::Frame,
            ]
        );
        assert_eq!(model.rows[0].trailing_text, "1");
        assert_eq!(model.rows[1].key.as_deref(), Some("held:0"));
        assert_eq!(model.rows[2].name, "1 hidden: different alignment");
        assert_eq!(model.rows[3].name, "2 frames \u{b7} 1 excluded");
        assert_eq!(
            model.rows[4..]
                .iter()
                .map(|row| (row.frame, row.excluded))
                .collect::<Vec<_>>(),
            vec![(Some(0), false), (Some(1), true)]
        );
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn remove_offers_exclude_instead_and_a_new_project_button() {
        for count in [1, 4] {
            let copy = frame_set_warning_copy(FrameSetChangeKind::Remove, count);
            assert_eq!(
                copy.secondary_label(),
                "Exclude instead",
                "{count} checkpoints"
            );
            assert_eq!(
                copy.tertiary_label(),
                "New project instead",
                "{count} checkpoints"
            );
            assert_eq!(
                copy.info,
                "You can also start a new project with the same settings instead."
            );
            assert!(copy.body.contains(&count.to_string()));
            assert_eq!(copy.default_button, DefaultButton::Cancel);
        }
        for kind in [
            FrameSetChangeKind::Add,
            FrameSetChangeKind::Move,
            FrameSetChangeKind::Sort(FrameSort::Name),
            FrameSetChangeKind::Sort(FrameSort::CaptureTime),
        ] {
            let copy = frame_set_warning_copy(kind, 2);
            assert_eq!(copy.secondary_label(), "New project instead", "{kind:?}");
            assert_eq!(copy.tertiary_label(), "", "{kind:?}");
        }
        let duplicate = duplicate_question_copy(&["00.tif".to_string()]);
        assert_eq!(duplicate.secondary_label(), "Keep existing");
        assert_eq!(duplicate.tertiary_label(), "");
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn sort_question_title_names_the_chosen_order() {
        for count in [1, 3] {
            let by_name = frame_set_warning_copy(FrameSetChangeKind::Sort(FrameSort::Name), count);
            let by_time =
                frame_set_warning_copy(FrameSetChangeKind::Sort(FrameSort::CaptureTime), count);
            assert_eq!(by_name.title, "Sort by name and fuse again?");
            assert_eq!(by_time.title, "Sort by capture time and fuse again?");
            assert_eq!(by_name.body, by_time.body);
            assert_eq!(by_name.confirm_label, "Sort and re-fuse");
            assert_eq!(by_name.confirm_label, by_time.confirm_label);
            assert_eq!(by_name.secondary_label(), "New project instead");
            assert_eq!(by_name.secondary_label(), by_time.secondary_label());
            assert_eq!(by_name.info, by_time.info);
        }
    }

    #[test]
    fn add_and_reorder_secondary_label_offers_a_new_project() {
        let copy = frame_set_warning_copy(FrameSetChangeKind::Add, 1);
        assert_eq!(copy.secondary_label(), "New project instead");
    }

    #[test]
    fn duplicate_question_copy_names_every_conflict_up_to_five() {
        let names: Vec<String> = (0..5).map(|i| format!("{i:02}.tif")).collect();
        let copy = duplicate_question_copy(&names);
        assert_eq!(copy.title, "Replace 5 existing images?");
        assert_eq!(copy.body, "00.tif, 01.tif, 02.tif, 03.tif, 04.tif");
        assert!(copy.keep_existing_button);
        assert_eq!(copy.secondary_label(), "Keep existing");
    }

    #[test]
    fn duplicate_question_copy_caps_at_five_with_an_and_more_tail() {
        let names: Vec<String> = (0..7).map(|i| format!("{i:02}.tif")).collect();
        let copy = duplicate_question_copy(&names);
        assert_eq!(copy.title, "Replace 7 existing images?");
        assert_eq!(
            copy.body,
            "00.tif, 01.tif, 02.tif, 03.tif, 04.tif and 2 more"
        );
    }

    #[test]
    fn duplicate_question_copy_singular_wording_names_one() {
        let copy = duplicate_question_copy(&["00.tif".to_string()]);
        assert_eq!(copy.title, "Replace 1 existing image?");
        assert_eq!(copy.body, "00.tif");
    }

    #[test]
    fn add_and_reorder_offer_a_new_project_button_not_exclude_instead() {
        for kind in [
            FrameSetChangeKind::Add,
            FrameSetChangeKind::Move,
            FrameSetChangeKind::Sort(FrameSort::CaptureTime),
        ] {
            let copy = frame_set_warning_copy(kind, 1);
            assert!(copy.new_project_button);
            assert!(!copy.exclude_instead_button);
            assert_eq!(copy.default_button, DefaultButton::Cancel);
        }
    }
}
