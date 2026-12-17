// SPDX-License-Identifier: GPL-3.0-only

//! The projects overlay's own plain-Rust vocabulary: what a card that never
//! opened stands for, and the arithmetic laying every card out on a grid.
//!
//! Plain Rust, no `use slint::` -- `crate::bridge` is what turns a
//! [`CardView`](crate::overlay::CardView) into the Slint struct the overlay
//! actually renders.

use std::path::{Path, PathBuf};

use focusforge_core::display::{self, Downsampler};
use focusforge_core::io::TiffStack;
use focusforge_core::io::raw::document_clip;
use focusforge_core::io::{Confidence, Group};
use focusforge_core::project::Plane;
use focusforge_core::tile::Rect;

use crate::entry::GuiProject;
use crate::images::time_of_day;
use crate::texts::{Text, TextKey};

/// The four ways a stack can fail to become an open project. Each carries
/// its own fixed headline, tone and action -- a fixed copy, not derived
/// from any error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    Failed,
    Cancelled,
    SourcesMissing,
    NotAProject,
}

impl FailureKind {
    /// `FFProjectCard`'s own `kind` string for this failure.
    pub fn card_kind(self) -> &'static str {
        match self {
            FailureKind::Failed => "failed",
            FailureKind::Cancelled => "cancelled",
            FailureKind::SourcesMissing => "sources-missing",
            FailureKind::NotAProject => "not-a-project",
        }
    }

    pub fn headline(self) -> Text {
        Text::new(match self {
            FailureKind::Failed => TextKey::CardStackingFailed,
            FailureKind::Cancelled => TextKey::CardCancelled,
            FailureKind::SourcesMissing => TextKey::CardSourcesMissing,
            FailureKind::NotAProject => TextKey::CardNotAProject,
        })
    }

    /// `None` for [`FailureKind::NotAProject`], the one kind with no action.
    pub fn action_label(self) -> Option<Text> {
        let key = match self {
            FailureKind::Failed | FailureKind::Cancelled => TextKey::CardRunAgain,
            FailureKind::SourcesMissing => TextKey::FindFrames,
            FailureKind::NotAProject => return None,
        };
        Some(Text::new(key))
    }
}

/// The `Frames missing` card's reason, worded like the first sentence of the
/// missing-sources dialog.
pub fn sources_missing_sentence(missing: usize, total: usize) -> Text {
    Text::new(TextKey::CardFramesMissing)
        .value(total.to_string())
        .count(missing)
}

/// The missing-sources dialog's full body: the missing-frames count plus what
/// still works -- a fused checkpoint's stored composite still shows without
/// its sources, so the second paragraph never claims there is nothing to
/// show.
pub fn sources_missing_body(missing: usize, total: usize) -> Text {
    Text::new(TextKey::SourcesMissingBody)
        .value(total.to_string())
        .count(missing)
}

/// The grouping question's body as two lines: one sentence naming each
/// stack's frame count, then the stacks of each capture kind counted in the
/// order the kinds first appear, as in "focus bracket ×3, burst ×1".
pub fn grouping_body(stack_sizes: &[usize], kinds: &[&str]) -> [Text; 2] {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for &kind in kinds {
        match counts.iter_mut().find(|(seen, _)| *seen == kind) {
            Some((_, count)) => *count += 1,
            None => counts.push((kind, 1)),
        }
    }
    let summary: Vec<String> = counts
        .iter()
        .map(|(kind, count)| format!("{kind} ×{count}"))
        .collect();
    [stack_sentence(stack_sizes), Text::plain(summary.join(", "))]
}

/// "2 stacks of 3 frames each." when all sizes match, otherwise
/// "2 stacks (3 and 4 frames)." and, from three stacks on, "(3, 4 and 5
/// frames)".
fn stack_sentence(stack_sizes: &[usize]) -> Text {
    let stacks = stack_sizes.len().to_string();
    let Some((&last, head)) = stack_sizes.split_last() else {
        return Text::new(TextKey::StacksNone);
    };
    if head.iter().all(|&size| size == last) {
        return Text::new(TextKey::StacksEqual).value(stacks).count(last);
    }
    let head = head
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    Text::new(TextKey::StacksUnequal)
        .value(stacks)
        .value(head)
        .value(last.to_string())
}

/// First to last capture time, from two `"YYYY:MM:DD HH:MM:SS"` texts: times
/// of day alone on one date, with both dates across two, one time when the
/// ends are equal.
pub(crate) fn time_span(first: &str, last: &str) -> String {
    if first == last {
        return time_of_day(first);
    }
    let date = |text: &str| {
        text.get(..10)
            .filter(|_| text.len() == 19)
            .map(|date| date.replace(':', "-"))
    };
    let (from, to) = (time_of_day(first), time_of_day(last));
    match (date(first), date(last)) {
        (Some(a), Some(b)) if a != b => format!("{a} {from} – {b} {to}"),
        _ => format!("{from} – {to}"),
    }
}

/// What a tab keeps of the proposed stack it was opened from.
pub(crate) struct ProposedStack {
    /// Sorted.
    frames: Vec<PathBuf>,
    badge: String,
    unsure: bool,
}

impl ProposedStack {
    pub(crate) fn of(stack: &Group) -> Self {
        let mut frames = stack.frames.clone();
        frames.sort_unstable();
        ProposedStack {
            frames,
            badge: stack.badge(),
            unsure: stack.confidence == Confidence::Unsure,
        }
    }

    /// The badge and unsure mark, while `frames` are exactly the stack's, in
    /// any order.
    pub(crate) fn badge_for(&self, frames: &[PathBuf]) -> Option<(String, bool)> {
        let mut frames: Vec<&PathBuf> = frames.iter().collect();
        frames.sort_unstable();
        frames
            .into_iter()
            .eq(&self.frames)
            .then(|| (self.badge.clone(), self.unsure))
    }
}

/// The fingerprint-mismatch dialog's full body: the recorded frame count
/// and what opening anyway risks.
pub fn mismatch_body(frame_count: usize) -> Text {
    Text::new(TextKey::MismatchBody).count(frame_count)
}

/// One `Not a project` card: a path with no open project behind it at all.
/// `path` is what a later successful open of the same path clears the card
/// by.
pub struct FailureCard {
    pub kind: FailureKind,
    pub path: PathBuf,
    pub title: String,
    pub stage: Option<Text>,
    pub reason: Text,
}

/// The plain-Rust mirror of `FFProjectCard`'s own properties, positioned on
/// the grid -- `crate::bridge` is the one place this crosses into Slint.
#[derive(Debug, Clone, PartialEq)]
pub struct CardView {
    /// "open" | "failed" | "cancelled" | "sources-missing" | "not-a-project".
    pub kind: String,
    /// Has an open project behind it -- true for every tab's own card, false
    /// for a `state.failures` entry with no open project.
    pub opened: bool,
    pub current: bool,
    pub unsaved: bool,
    pub fusing: bool,
    pub fusing_fraction: f32,
    pub project_name: String,
    /// The meta line's parts, joined by ` · ` when worded.
    pub meta_text: Vec<Text>,
    /// The capture kind of the proposed stack the tab still holds, else empty.
    pub badge: String,
    /// The proposed stack may not be one capture.
    pub unsure: bool,
    /// First to last capture time; empty when no frame has one.
    pub time_span: String,
    pub headline: Option<Text>,
    pub stage: Option<Text>,
    pub reason: Option<Text>,
    pub action_label: Option<Text>,
    /// `Some` once this project's own picture is primed -- shared rather
    /// than cloned per push, since it is read far more often than it
    /// changes.
    pub picture: Option<std::sync::Arc<Thumbnail>>,
    /// The card's own top-left corner, in the grid's own coordinate space --
    /// [`card_origin`]'s own units, before any gallery inset or scroll.
    pub x: f32,
    pub y: f32,
}

/// A card's fixed footprint and the gap between neighbours -- the fixed
/// card geometry every card, however many, is laid out against.
pub const CARD_WIDTH: f32 = 310.0;
pub const CARD_HEIGHT: f32 = 250.0;
pub const CARD_GAP: f32 = 20.0;

/// Room the gallery's clip leaves around its card grid, so a card's drop-target
/// ring is not cut; `gallery.slint` insets the grid by the same amount.
pub const GALLERY_CLIP_SLACK: f32 = 2.0;

/// How many cards fit side by side in `width` -- the gallery's own measured
/// content width, insets already subtracted by the caller's own layout.
/// `0` only when `width` cannot fit even one card.
pub fn columns(width: f32) -> usize {
    if width < CARD_WIDTH {
        return 0;
    }
    (((width - CARD_WIDTH) / (CARD_WIDTH + CARD_GAP)).floor() as usize) + 1
}

/// The scrollable content height `cards` cards need, wrapped at `columns`
/// per row. `0` with no cards or no room for even one column.
pub fn content_height(cards: usize, columns: usize) -> f32 {
    if cards == 0 || columns == 0 {
        return 0.0;
    }
    let rows = cards.div_ceil(columns);
    rows as f32 * CARD_HEIGHT + rows.saturating_sub(1) as f32 * CARD_GAP
}

/// `index`'s own `(x, y)` top-left corner within the grid, `columns` wide.
/// `(0.0, 0.0)` when `columns` is `0` -- nothing is laid out at all.
pub fn card_origin(index: usize, columns: usize) -> (f32, f32) {
    if columns == 0 {
        return (0.0, 0.0);
    }
    let col = index % columns;
    let row = index / columns;
    (
        col as f32 * (CARD_WIDTH + CARD_GAP),
        row as f32 * (CARD_HEIGHT + CARD_GAP),
    )
}

/// The card, of `cards` wrapped at `columns` per row, covering the grid point
/// (`x`, `y`); `None` in a gap or past the last card.
pub(crate) fn card_at(x: f32, y: f32, columns: usize, cards: usize) -> Option<usize> {
    let cell = |at: f32, size: f32| {
        let pitch = size + CARD_GAP;
        (at >= 0.0 && at % pitch < size).then(|| (at / pitch) as usize)
    };
    let column = cell(x, CARD_WIDTH).filter(|&column| column < columns)?;
    let index = cell(y, CARD_HEIGHT)? * columns + column;
    (index < cards).then_some(index)
}

/// A card's picture size -- the 330 x 186 upper region, minus the tone bar.
pub const THUMBNAIL_WIDTH: u32 = 330;
pub const THUMBNAIL_HEIGHT: u32 = 186;

/// A card's picture, already tone-mapped to RGBA8 -- `crate::bridge` is the
/// one place this crosses into `slint::Image::from_rgba8`.
#[derive(Debug, Clone, PartialEq)]
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Tone-maps a finished [`Downsampler`] reduction into a [`Thumbnail`].
fn tonemap_thumbnail(samples: Vec<u16>, samples_per_pixel: u32) -> Thumbnail {
    let mut rgba = vec![0u8; THUMBNAIL_WIDTH as usize * THUMBNAIL_HEIGHT as usize * 4];
    display::tonemap_cpu(
        &samples,
        THUMBNAIL_WIDTH,
        THUMBNAIL_HEIGHT,
        samples_per_pixel,
        0,
        &mut rgba,
    );
    Thumbnail {
        width: THUMBNAIL_WIDTH,
        height: THUMBNAIL_HEIGHT,
        rgba,
    }
}

/// A sealed project's own stored composite, downsampled and tone-mapped --
/// one full zstd decompress + blake3 pass, band-streamed so the composite is
/// never held whole. `None` on any read failure (a corrupt or unreadable
/// container); the card simply carries no picture then.
fn render_thumbnail_from_project(
    project: &mut focusforge_core::project::Project,
) -> Option<Thumbnail> {
    let plane = project.plane(Plane::Composite).clone();
    let mut accumulator = Downsampler::new(
        plane.width,
        plane.height,
        plane.samples_per_pixel,
        THUMBNAIL_WIDTH,
        THUMBNAIL_HEIGHT,
    );
    project
        .read_plane_into(Plane::Composite, &mut |band, rect| {
            accumulator.add_band(band, rect);
        })
        .ok()?;
    Some(tonemap_thumbnail(
        accumulator.finish(),
        plane.samples_per_pixel,
    ))
}

/// The picture of the sealed project at `path`, opened on the calling
/// thread; `None` when it cannot be opened or read.
pub(crate) fn render_thumbnail_from_file(path: &Path) -> Option<Thumbnail> {
    let mut project = focusforge_core::project::Project::open_unhashed(path).ok()?;
    render_thumbnail_from_project(&mut project)
}

/// A loose TIFF -- an unfused tab's first frame or a held composite, 16-bit or
/// 32-bit float -- downsampled and tone-mapped the same way, read band by band
/// via [`TiffStack::read_tile_into`], never as a whole image. A float
/// composite of a RAW document narrows through the highlight clip built from
/// `clip_source`, the document's first source frame and equalization gains,
/// as its 16-bit export does; without one each sample clamps. `None` on any
/// read failure.
pub fn render_thumbnail_from_frame(
    first_frame: &Path,
    clip_source: Option<(&Path, &[u32])>,
) -> Option<Thumbnail> {
    let stack = TiffStack::open_staged(first_frame).ok()?;
    let (width, height) = stack.dimensions();
    let samples_per_pixel = stack.header(0).samples_per_pixel;
    let clip = clip_source.and_then(|(source, gains)| {
        document_clip(
            Some(source),
            gains,
            stack.sample_format(),
            samples_per_pixel,
        )
    });
    let mut float_band = Vec::new();
    let mut accumulator = Downsampler::new(
        width,
        height,
        samples_per_pixel,
        THUMBNAIL_WIDTH,
        THUMBNAIL_HEIGHT,
    );
    let crop = accumulator.crop();
    const BAND_ROWS: u32 = 64;
    let mut band =
        vec![0u16; crop.width as usize * BAND_ROWS as usize * samples_per_pixel as usize];
    let mut y = crop.y;
    while y < crop.y + crop.height {
        let rows = BAND_ROWS.min(crop.y + crop.height - y);
        let rect = Rect::new(crop.x, y, crop.width, rows);
        let len = rect.width as usize * rect.height as usize * samples_per_pixel as usize;
        match &clip {
            Some(clip) => {
                float_band.resize(len, 0f32);
                stack.read_tile_f32_into(0, rect, &mut float_band).ok()?;
                clip.narrow_band(&float_band, &mut band[..len]);
            }
            None => stack.read_tile_into(0, rect, &mut band[..len]).ok()?,
        }
        accumulator.add_band(&band[..len], rect);
        y += rows;
    }
    Some(tonemap_thumbnail(accumulator.finish(), samples_per_pixel))
}

/// A card's picture for `project`: the stored composite for an opened one,
/// the first of `frames` for one still unfused. `frames` is the tab's own
/// ordered frame list ([`crate::entry::project_frames`]) -- empty only for
/// a frame-less group, which the entry path never actually produces.
pub fn render_thumbnail(project: &mut GuiProject, frames: &[PathBuf]) -> Option<Thumbnail> {
    match project {
        GuiProject::Opened(project) => render_thumbnail_from_project(project),
        GuiProject::Unsaved(_) => render_thumbnail_from_frame(frames.first()?, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texts::english;
    use focusforge_core::io::{TiffSpec, TiffWriter};
    use focusforge_core::tile::{Sample, SampleFormat};

    const WIDTH: u32 = 48;
    const HEIGHT: u32 = 32;
    const WHOLE: Rect = Rect::new(0, 0, WIDTH, HEIGHT);

    fn spec() -> TiffSpec {
        TiffSpec {
            width: WIDTH,
            height: HEIGHT,
            samples_per_pixel: 3,
            description: None,
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn grouping_body_summarises_capture_kinds() {
        for (sizes, kinds, line) in [
            (
                &[15, 15][..],
                &["focus bracket", "focus bracket"][..],
                "focus bracket \u{d7}2",
            ),
            (
                &[9, 4, 12],
                &["focus bracket", "burst", "focus bracket"],
                "focus bracket \u{d7}2, burst \u{d7}1",
            ),
            (&[3, 7], &["manual", "manual"], "manual \u{d7}2"),
            (
                &[5, 1, 8],
                &["singles", "in-camera stacked", "Pro Capture"],
                "singles \u{d7}1, in-camera stacked \u{d7}1, Pro Capture \u{d7}1",
            ),
        ] {
            let [sentence, kind_line] = grouping_body(sizes, kinds);
            assert_eq!(sentence, stack_sentence(sizes), "{kinds:?}");
            assert_eq!(kind_line, Text::plain(line), "{kinds:?}");
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn stack_sentence_words_each_variant() {
        use TextKey::{StacksEqual, StacksNone, StacksUnequal};
        for (sizes, key, values, count, words) in [
            (
                &[][..],
                StacksNone,
                &[][..],
                0,
                "This folder holds no stacks.",
            ),
            (
                &[1, 1],
                StacksEqual,
                &["2"],
                1,
                "This folder holds 2 stacks of 1 frame each.",
            ),
            (
                &[3, 3],
                StacksEqual,
                &["2"],
                3,
                "This folder holds 2 stacks of 3 frames each.",
            ),
            (
                &[3, 4],
                StacksUnequal,
                &["2", "3", "4"],
                0,
                "This folder holds 2 stacks (3 and 4 frames).",
            ),
            (
                &[3, 4, 5],
                StacksUnequal,
                &["3", "3, 4", "5"],
                0,
                "This folder holds 3 stacks (3, 4 and 5 frames).",
            ),
        ] {
            let text = stack_sentence(sizes);
            assert_eq!((text.key, text.count), (key, count), "{sizes:?}");
            assert_eq!(text.values, values, "{sizes:?}");
            assert_eq!(english(&text), words, "{sizes:?}");
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn frame_count_bodies_word_one_and_several_frames() {
        for (frames, total) in [(1, 3), (3, 9)] {
            let missing = sources_missing_body(frames, total);
            assert_eq!(
                missing,
                Text::new(TextKey::SourcesMissingBody)
                    .value(total.to_string())
                    .count(frames)
            );
            assert_eq!(
                english(&missing),
                format!(
                    "{}\n\nResults still show. Retouching and fusing again need the frames.",
                    english(&sources_missing_sentence(frames, total))
                )
            );
            let mismatch = mismatch_body(frames);
            assert_eq!(mismatch, Text::new(TextKey::MismatchBody).count(frames));
            assert_eq!(
                english(&mismatch),
                format!(
                    "These are not the {frames} frames this project was made from. Opening anyway \
                     can make the brush paint from the wrong frames."
                )
            );
        }
    }

    #[test]
    fn time_span_shows_the_date_only_across_dates() {
        for (first, last, span) in [
            (
                "2026:05:14 09:00:00",
                "2026:05:14 09:00:07",
                "09:00:00 \u{2013} 09:00:07",
            ),
            (
                "2026:05:14 23:59:58",
                "2026:05:15 00:00:03",
                "2026-05-14 23:59:58 \u{2013} 2026-05-15 00:00:03",
            ),
            ("2026:05:14 09:00:00", "2026:05:14 09:00:00", "09:00:00"),
            ("soon", "later", "soon \u{2013} later"),
        ] {
            assert_eq!(time_span(first, last), span, "{first} .. {last}");
        }
    }

    /// A float composite and the 16-bit one holding the same samples clipped.
    #[test]
    fn a_float_composite_has_the_thumbnail_of_its_clipped_samples() {
        let dir = tempfile::tempdir().unwrap();
        let stored: Vec<f32> = (0..WIDTH * HEIGHT * 3)
            .map(|i| i as f32 * 20.0 - 3000.0)
            .collect();
        assert!(stored.iter().any(|&v| v < 0.0) && stored.iter().any(|&v| v > 65535.0));
        let float_path = dir.path().join("float.tif");
        let mut writer = TiffWriter::create_as(&float_path, spec(), SampleFormat::F32).unwrap();
        writer.write_tile(WHOLE, &stored).unwrap();
        writer.finish().unwrap();
        let clipped_path = dir.path().join("clipped.tif");
        let clipped: Vec<u16> = stored.iter().map(|&v| u16::narrow(v)).collect();
        let mut writer = TiffWriter::create(&clipped_path, spec()).unwrap();
        writer.write_tile(WHOLE, &clipped).unwrap();
        writer.finish().unwrap();

        let from_float = render_thumbnail_from_frame(&float_path, None)
            .expect("a float composite has a thumbnail");
        assert_eq!(
            Some(from_float),
            render_thumbnail_from_frame(&clipped_path, None),
            "the float composite reads as its samples clipped to 16 bits"
        );
    }
}
