// SPDX-License-Identifier: GPL-3.0-only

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

use crate::texts::{Text, TextKey};

/// A frame row's height in the List presentation.
pub const ROW_HEIGHT: f32 = 26.0;
/// A Live stack frame row's slot.
pub const LIVE_ROW_HEIGHT: f32 = 30.0;
/// A frame row's slot in the Image list presentation.
pub const IMAGE_LIST_ROW_HEIGHT: f32 = 57.0;
/// A group heading's height.
pub const HEADING_HEIGHT: f32 = 32.0;
/// The space above the Frames heading, below the Results group.
pub const GROUP_GAP: f32 = 2.0;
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
    /// A checkpoint row's algorithm id; `name` then carries its label, if set.
    pub method: String,
    /// Brush strokes a checkpoint row's own ops hold.
    pub strokes: usize,
    /// Role pills of a checkpoint row, in drawing order.
    pub badges: Vec<TextKey>,
    /// What a [`RowKind::Hidden`] row names: one entry per reason, counting
    /// the checkpoints it hides.
    pub reasons: Vec<Text>,
    /// A group heading whose rows are hidden.
    pub collapsed: bool,
    /// The row's distance from the top of the list.
    pub top: f32,
    pub height: f32,
    /// Stable source identity for background preview lookup.
    pub path: PathBuf,
    pub chip: [u8; 3],
    /// A frame's file name or a checkpoint's label, empty on the other rows.
    pub name: String,
    /// The recorded capture time in stacking mode, or the row's 1-based
    /// position in legend mode -- verbatim, or empty when a capture time is
    /// absent or the source is unresolved.
    pub trailing_text: String,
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
    /// The number of frames the list header counts.
    pub header_count: usize,
    /// The number of excluded frames the note after the count names, `None`
    /// in the legend.
    pub header_excluded: Option<usize>,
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
    /// The algorithm id.
    pub method: String,
    /// Local `HH:MM:SS`.
    pub time: String,
    /// Brush strokes among the checkpoint's own ops.
    pub strokes: usize,
    pub badges: Vec<TextKey>,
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

/// The reasons of the hidden line, in `hidden`'s order, empty when nothing is
/// hidden. A reason alone is worded without its own number, several each with
/// theirs.
fn hidden_reasons(hidden: &[(GridMismatch, usize)]) -> Vec<Text> {
    let shown = || hidden.iter().filter(|(_, count)| *count > 0);
    let several = shown().count() > 1;
    shown()
        .map(|&(reason, count)| {
            let (alone, counted) = match reason {
                GridMismatch::SourceFrames => (TextKey::HiddenFrames, TextKey::HiddenFramesCounted),
                GridMismatch::Alignment => {
                    (TextKey::HiddenAlignment, TextKey::HiddenAlignmentCounted)
                }
                GridMismatch::Crop => (TextKey::HiddenCrop, TextKey::HiddenCropCounted),
                GridMismatch::Dimensions => (TextKey::HiddenSize, TextKey::HiddenSizeCounted),
            };
            Text::new(if several { counted } else { alone }).count(count)
        })
        .collect()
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
pub(crate) fn time_of_day(text: &str) -> String {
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
    let header_count = frame_rows.len();
    let header_excluded = (!legend).then(|| frame_rows.iter().filter(|r| r.excluded).count());
    let mut rows = Vec::with_capacity(frame_rows.len());
    let Some(groups) = groups else {
        for row in frame_rows {
            place(&mut rows, row, row_height);
        }
        return ImagesModel {
            rows,
            header_count,
            header_excluded,
        };
    };
    place(
        &mut rows,
        ImageRow {
            kind: RowKind::ResultsHeading,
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
                strokes: result.strokes,
                badges: result.badges.clone(),
                selected: groups.selected.as_deref() == Some(result.key.as_str()),
                ..Default::default()
            };
            place(&mut rows, row, row_height);
        }
        let reasons = hidden_reasons(&groups.hidden);
        if !reasons.is_empty() {
            let height = if reasons.len() > 1 {
                HIDDEN_WRAPPED_HEIGHT
            } else {
                HIDDEN_LINE_HEIGHT
            };
            let row = ImageRow {
                kind: RowKind::Hidden,
                reasons,
                ..Default::default()
            };
            place(&mut rows, row, height);
        }
    }
    place(
        &mut rows,
        ImageRow {
            kind: RowKind::FramesHeading,
            trailing_text: header_count.to_string(),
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
    ImagesModel {
        rows,
        header_count,
        header_excluded,
    }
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
    pub title: Text,
    pub body: Text,
    pub info: Option<Text>,
    pub confirm_label: Text,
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
    /// "Exclude instead", none otherwise.
    pub fn tertiary_label(&self) -> Option<Text> {
        (self.exclude_instead_button && self.new_project_button)
            .then(|| Text::new(TextKey::NewProjectInstead))
    }

    /// The secondary footer button's label -- none when no button applies,
    /// which never happens for a real warning.
    pub fn secondary_label(&self) -> Option<Text> {
        let key = if self.keep_existing_button {
            TextKey::KeepExisting
        } else if self.exclude_instead_button {
            TextKey::ExcludeInstead
        } else if self.new_project_button {
            TextKey::NewProjectInstead
        } else {
            return None;
        };
        Some(Text::new(key))
    }
}

/// The copy a warning shows once a project already carries `checkpoint_count`
/// checkpoints -- always at least one, since the warning is unreachable
/// before the first checkpoint.
pub fn frame_set_warning_copy(
    kind: FrameSetChangeKind,
    checkpoint_count: usize,
) -> FrameSetWarningCopy {
    let (title, confirm_label) = match kind {
        FrameSetChangeKind::Add => (TextKey::AddFramesTitle, TextKey::AddConfirm),
        FrameSetChangeKind::Move => (TextKey::ReorderTitle, TextKey::MoveConfirm),
        FrameSetChangeKind::Sort(order) => (
            match order {
                FrameSort::Name => TextKey::SortByNameTitle,
                FrameSort::CaptureTime => TextKey::SortByTimeTitle,
            },
            TextKey::SortConfirm,
        ),
        FrameSetChangeKind::Remove => (TextKey::RemoveTitle, TextKey::RemoveConfirm),
    };
    FrameSetWarningCopy {
        title: Text::new(title),
        body: Text::new(TextKey::CheckpointsStay).count(checkpoint_count),
        info: None,
        confirm_label: Text::new(confirm_label),
        default_button: DefaultButton::Cancel,
        new_project_button: true,
        exclude_instead_button: kind == FrameSetChangeKind::Remove,
        keep_existing_button: false,
    }
}

/// The duplicate question's copy: up to five conflicting frame names, then
/// "and N more".
pub fn duplicate_question_copy(names: &[String]) -> FrameSetWarningCopy {
    let body = if names.len() <= 5 {
        Text::plain(names.join(", "))
    } else {
        Text::new(TextKey::NamesAndMore)
            .value(names[..5].join(", "))
            .count(names.len() - 5)
    };
    FrameSetWarningCopy {
        title: Text::new(TextKey::ReplaceImagesTitle).count(names.len()),
        body,
        info: Some(Text::new(TextKey::NewImagesAdded)),
        confirm_label: Text::new(TextKey::Replace),
        default_button: DefaultButton::Cancel,
        new_project_button: false,
        exclude_instead_button: false,
        keep_existing_button: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texts::english;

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

    // tier: synthetic; layer: GUI controller
    #[test]
    fn images_header_label_count_note() {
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
        let meta = read_metadata(&frames);
        let header = |frames: &[PathBuf], excluded: &[bool], legend: bool| {
            let model = build_model(frames, excluded, None, legend, &meta, ROW_HEIGHT, None);
            (model.header_count, model.header_excluded)
        };
        assert_eq!(header(&frames, &[false; 3], false), (3, Some(0)));
        assert_eq!(header(&frames[..2], &[true, false], false), (2, Some(1)));
        assert_eq!(header(&frames[..1], &[true], false), (1, Some(1)));
        assert_eq!(header(&frames, &[false; 3], true), (3, None));

        let groups = Groups::default();
        let model = build_model(
            &frames,
            &[false; 3],
            None,
            true,
            &meta,
            ROW_HEIGHT,
            Some(&groups),
        );
        let frames_heading = model
            .rows
            .iter()
            .find(|row| row.kind == RowKind::FramesHeading)
            .expect("the grouped legend has a Frames heading");
        assert_eq!(frames_heading.name, "", "a heading is named by its kind");
        assert_eq!(frames_heading.trailing_text, "3");
        assert_eq!(model.header_excluded, None);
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
                method: "laplacian".to_string(),
                time: "10:00:00".to_string(),
                strokes: 12,
                badges: vec![TextKey::BadgeBase],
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
        assert_eq!(model.rows[1].strokes, 12);
        assert_eq!(model.rows[1].badges, [TextKey::BadgeBase]);
        assert_eq!(
            model.rows[2].reasons,
            [Text::new(TextKey::HiddenAlignment).count(1)]
        );
        assert_eq!(
            hidden_reasons(&[
                (GridMismatch::SourceFrames, 2),
                (GridMismatch::Crop, 0),
                (GridMismatch::Dimensions, 1),
            ]),
            [
                Text::new(TextKey::HiddenFramesCounted).count(2),
                Text::new(TextKey::HiddenSizeCounted).count(1),
            ],
            "several reasons are each counted"
        );
        assert_eq!(model.rows[0].name, "");
        assert_eq!(model.rows[3].name, "");
        assert_eq!(model.rows[3].trailing_text, "2");
        assert_eq!(
            model.rows[4..]
                .iter()
                .map(|row| (row.frame, row.excluded))
                .collect::<Vec<_>>(),
            vec![(Some(0), false), (Some(1), true)]
        );
    }

    fn label(key: TextKey) -> Option<Text> {
        Some(Text::new(key))
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn remove_offers_exclude_instead_and_a_new_project_button() {
        for count in [1, 4] {
            let copy = frame_set_warning_copy(FrameSetChangeKind::Remove, count);
            assert_eq!(
                copy.secondary_label(),
                label(TextKey::ExcludeInstead),
                "{count} checkpoints"
            );
            assert_eq!(
                copy.tertiary_label(),
                label(TextKey::NewProjectInstead),
                "{count} checkpoints"
            );
            assert_eq!(copy.info, None);
            assert_eq!(copy.default_button, DefaultButton::Cancel);
        }
        for kind in [
            FrameSetChangeKind::Add,
            FrameSetChangeKind::Move,
            FrameSetChangeKind::Sort(FrameSort::Name),
            FrameSetChangeKind::Sort(FrameSort::CaptureTime),
        ] {
            let copy = frame_set_warning_copy(kind, 2);
            assert_eq!(
                copy.secondary_label(),
                label(TextKey::NewProjectInstead),
                "{kind:?}"
            );
            assert_eq!(copy.tertiary_label(), None, "{kind:?}");
        }
        let duplicate = duplicate_question_copy(&["00.tif".to_string()]);
        assert_eq!(duplicate.secondary_label(), label(TextKey::KeepExisting));
        assert_eq!(duplicate.tertiary_label(), None);
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn each_frame_set_kind_has_its_title_and_confirm_label_over_the_counted_body() {
        use FrameSetChangeKind::{Add, Move, Remove, Sort};
        let kinds = [
            (
                Add,
                TextKey::AddFramesTitle,
                TextKey::AddConfirm,
                "Add frames and fuse again?",
                "Add and fuse again",
            ),
            (
                Move,
                TextKey::ReorderTitle,
                TextKey::MoveConfirm,
                "Reorder and fuse again?",
                "Move and fuse again",
            ),
            (
                Sort(FrameSort::Name),
                TextKey::SortByNameTitle,
                TextKey::SortConfirm,
                "Sort by name and fuse again?",
                "Sort and fuse again",
            ),
            (
                Sort(FrameSort::CaptureTime),
                TextKey::SortByTimeTitle,
                TextKey::SortConfirm,
                "Sort by capture time and fuse again?",
                "Sort and fuse again",
            ),
            (
                Remove,
                TextKey::RemoveTitle,
                TextKey::RemoveConfirm,
                "Remove and fuse again?",
                "Remove and fuse again",
            ),
        ];
        for (count, body) in [
            (
                1,
                "The stack is fused again from the start. Your 1 checkpoint stays.",
            ),
            (
                2,
                "The stack is fused again from the start. Your 2 checkpoints stay.",
            ),
        ] {
            for (kind, title, confirm, title_words, confirm_words) in kinds {
                let copy = frame_set_warning_copy(kind, count);
                assert_eq!(copy.title, Text::new(title), "{kind:?}");
                assert_eq!(
                    copy.body,
                    Text::new(TextKey::CheckpointsStay).count(count),
                    "{kind:?}"
                );
                assert_eq!(copy.confirm_label, Text::new(confirm), "{kind:?}");
                assert_eq!(english(&copy.title), title_words);
                assert_eq!(english(&copy.body), body);
                assert_eq!(english(&copy.confirm_label), confirm_words);
            }
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn duplicate_question_copy_names_up_to_five_conflicts_then_counts_the_rest() {
        let five = "00.tif, 01.tif, 02.tif, 03.tif, 04.tif";
        for (count, title, body) in [
            (1, "Replace 1 existing image?", "00.tif".to_string()),
            (5, "Replace 5 existing images?", five.to_string()),
            (
                6,
                "Replace 6 existing images?",
                format!("{five} and 1 more"),
            ),
            (
                7,
                "Replace 7 existing images?",
                format!("{five} and 2 more"),
            ),
        ] {
            let names: Vec<String> = (0..count).map(|i| format!("{i:02}.tif")).collect();
            let copy = duplicate_question_copy(&names);
            assert_eq!(
                copy.title,
                Text::new(TextKey::ReplaceImagesTitle).count(count)
            );
            let listed = if count > 5 {
                Text::new(TextKey::NamesAndMore)
                    .value(five)
                    .count(count - 5)
            } else {
                Text::plain(&body)
            };
            assert_eq!(copy.body, listed);
            assert_eq!(copy.info, label(TextKey::NewImagesAdded));
            assert_eq!(copy.confirm_label, Text::new(TextKey::Replace));
            assert!(copy.keep_existing_button);
            assert_eq!(english(&copy.title), title);
            assert_eq!(english(&copy.body), body);
        }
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
