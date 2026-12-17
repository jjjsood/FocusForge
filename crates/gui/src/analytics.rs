// SPDX-License-Identifier: GPL-3.0-only

//! The Analytics overlay's rows: one per frame in fuse order, with the
//! frame's sharp-area count, or one per position of the last capture-range
//! sweep, with the cells peaking there. Plain Rust, no `use slint::` -- `crate::controller`
//! owns the state and `crate::bridge` maps `AnalyticsRow` onto the overlay.

use std::path::{Path, PathBuf};

use focusforge_capture::search::{Range, Visit};
use focusforge_core::gpu::SharpnessBackend;
use focusforge_core::io::{FrameReader, RawPrecision, open_frame_set_with};
use focusforge_core::params::ParamValues;
pub(crate) use focusforge_core::sharp_areas::SharpAreas;
use focusforge_core::sharp_areas::{
    PairOverlap, SharpAreasError, count_sharp_areas_reporting_with_backend, develop_for_count,
};
use focusforge_core::tile::plan::DEFAULT_TILE_SIZE;
use focusforge_core::tile::{HostBudget, TileControl};
use focusforge_core::zmap::source_color;

use crate::images::file_name;
use crate::live_stack::millimetres;
use crate::texts::{Text, TextKey};

/// How far a row's count is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowValue {
    /// No tile has reported yet.
    Pending,
    /// Counted over the tiles read so far.
    Partial,
    /// The count is done.
    Final,
}

/// One overlay row.
#[derive(Debug, Clone, PartialEq)]
pub struct AnalyticsRow {
    pub chip: [u8; 3],
    pub name: String,
    /// The rail position in mm; empty when the frame has none.
    pub mm_text: String,
    /// `count` over the largest count, and 0 for every row when all counts are 0.
    pub fraction: f32,
    pub count: u32,
    pub value: RowValue,
    /// Drawn on the subtle accent fill: a swept position where the subject peaks.
    pub tinted: bool,
}

/// One segment of the overlap bar: a neighbour pair of frames.
#[derive(Debug, Clone, PartialEq)]
pub struct OverlapSegment {
    /// Position on the colour scale: 0 red, 1 yellow, 2 green.
    pub scale: f32,
    /// False when neither frame has a sharp area.
    pub has_data: bool,
    /// Fewer than `SMALL_UNION` sharp areas in either frame.
    pub dimmed: bool,
    /// The whole-percent share with its unit; empty without data.
    pub percent: String,
    /// Two lines: the pair, then what its share says.
    pub tooltip: [Text; 2],
}

/// What the overlay shows.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum AnalyticsView {
    /// No stack is open to count.
    #[default]
    Waiting,
    /// The Live stack tab before its first capture-range sweep.
    NoSweep,
    /// The stack's rows while its count runs, each pending or partial.
    Counting(Vec<AnalyticsRow>),
    /// The finished count: the rows and one overlap segment per neighbour pair.
    Rows(Vec<AnalyticsRow>, Vec<OverlapSegment>),
    /// The count failed; no rows are shown.
    Failed(String),
    /// The last capture-range sweep: one row per swept position and the
    /// proposed range line, empty when the sweep proposed none.
    Capture(Vec<AnalyticsRow>, Text),
}

/// How hard the live count works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountPriority {
    /// All the host's workers.
    Normal,
    /// One worker.
    Low,
    /// Waiting for a stacking or export job to end.
    Held,
}

/// Why a count produced no counts.
#[derive(Debug, PartialEq)]
pub(crate) enum CountError {
    /// The control asked the count to stop; the result is not shown.
    Stopped,
    Failed(String),
}

/// One row per frame of `frames`, with the matching entry of `counts`, all
/// in the same `value` state.
pub(crate) fn build_rows(frames: &[PathBuf], counts: &[u32], value: RowValue) -> Vec<AnalyticsRow> {
    let total = frames.len().max(1) as u32;
    let largest = counts.iter().copied().max().unwrap_or(0);
    frames
        .iter()
        .zip(counts)
        .enumerate()
        .map(|(i, (path, &count))| AnalyticsRow {
            chip: source_color(i as u16, total),
            name: file_name(path),
            mm_text: String::new(),
            fraction: if largest == 0 {
                0.0
            } else {
                count as f32 / largest as f32
            },
            count,
            value,
            tinted: false,
        })
        .collect()
}

/// The view of a finished sweep: per visit, its position in mm and its subject
/// cells as the count, tinted when any cell peaks there; `range` as the
/// proposed range, in sweep direction.
pub(crate) fn capture_view(visits: &[Visit], range: Option<Range>) -> AnalyticsView {
    let frames: Vec<PathBuf> = visits.iter().map(|visit| visit.frame.clone()).collect();
    let counts: Vec<u32> = visits
        .iter()
        .map(|visit| u32::try_from(visit.subject_cells).unwrap_or(u32::MAX))
        .collect();
    let mm = |nm: i64| format!("{} mm", millimetres(nm as f64 / 1e6));
    let mut rows = build_rows(&frames, &counts, RowValue::Final);
    for (row, visit) in rows.iter_mut().zip(visits) {
        row.mm_text = mm(visit.position_nm);
        row.tinted = visit.subject_cells > 0;
    }
    let proposal = range.map_or_else(
        || Text::plain(""),
        |(from, to)| {
            let number = |nm: i64| millimetres(nm as f64 / 1e6);
            Text::new(TextKey::AnalyticsProposedRange)
                .value(number(from))
                .value(number(to))
        },
    );
    AnalyticsView::Capture(rows, proposal)
}

/// Sharp areas in either frame below which a pair's share is not trusted.
const SMALL_UNION: u32 = 10;
/// Shares below this read as a likely gap in focus.
const GAP_SHARE: f64 = 0.05;
/// The share at which the scale reaches green.
const GREEN_SHARE: f64 = 0.2;

/// A share's position on the colour scale: 0 at 0 %, 1 at 5 %, 2 from 20 %,
/// linear between and clamped.
pub(crate) fn overlap_scale(share: f64) -> f32 {
    let position = if share < GAP_SHARE {
        share / GAP_SHARE
    } else {
        1.0 + (share - GAP_SHARE) / (GREEN_SHARE - GAP_SHARE)
    };
    position.clamp(0.0, 2.0) as f32
}

/// One segment per neighbour pair of `frames`, from `overlaps`.
pub(crate) fn build_segments(frames: &[PathBuf], overlaps: &[PairOverlap]) -> Vec<OverlapSegment> {
    overlaps
        .iter()
        .zip(frames.windows(2))
        .enumerate()
        .map(|(k, (overlap, pair))| {
            let share = overlap.share();
            let percent = share.map_or_else(String::new, |s| format!("{} %", (s * 100.0).round()));
            let dimmed = overlap.either < SMALL_UNION;
            let shared = |key| Text::new(key).value(percent.as_str());
            let verdict = match share {
                None => Text::new(TextKey::AnalyticsNoSharpAreas),
                Some(_) if dimmed => shared(TextKey::AnalyticsTooFew),
                Some(s) if s < GAP_SHARE => shared(TextKey::AnalyticsGap),
                Some(_) => shared(TextKey::AnalyticsOverlap),
            };
            OverlapSegment {
                scale: share.map_or(0.0, overlap_scale),
                has_data: share.is_some(),
                dimmed,
                percent,
                tooltip: [
                    Text::new(TextKey::AnalyticsPair)
                        .value((k + 1).to_string())
                        .value((k + 2).to_string())
                        .value(file_name(&pair[0]))
                        .value(file_name(&pair[1])),
                    verdict,
                ],
            }
        })
        .collect()
}

/// The finished view of `frames` over their `areas`.
pub(crate) fn finished_view(frames: &[PathBuf], areas: &SharpAreas) -> AnalyticsView {
    AnalyticsView::Rows(
        build_rows(frames, &areas.counts, RowValue::Final),
        build_segments(frames, &areas.overlaps),
    )
}

/// One pending row per frame of `frames`.
pub(crate) fn pending_rows(frames: &[PathBuf]) -> Vec<AnalyticsRow> {
    build_rows(frames, &vec![0; frames.len()], RowValue::Pending)
}

/// The sharp-area counts and neighbour overlaps of `frames`, by the same two core calls
/// and defaults as the command line, read in tiles of `tile_size` (the
/// command line's default when `None`);
/// `on_tile` is given the counts so far after each tile. `backend` scores the
/// frame tiles when the stack is large enough for it. `shared`, a reader of
/// these frames that develops a RAW frame once for all its readers, is read
/// as it is instead of opening the frames again. Frames the count opens itself
/// are developed once into a store under `scratch_root` first, which goes
/// when the count ends.
pub(crate) fn count_frames<B: SharpnessBackend>(
    frames: &[PathBuf],
    shared: Option<&dyn FrameReader>,
    scratch_root: &Path,
    tile_size: Option<u32>,
    control: &dyn TileControl,
    on_tile: &mut dyn FnMut(&[u32]),
    backend: Option<&B>,
) -> Result<SharpAreas, CountError> {
    let count_error = |err| match err {
        SharpAreasError::Stopped => CountError::Stopped,
        other => CountError::Failed(other.to_string()),
    };
    let opened;
    let reader = match shared.filter(|reader| reader.len() == frames.len()) {
        Some(reader) => reader,
        None => {
            let budget = HostBudget::host_derived(&focusforge_core::host::snapshot());
            opened = open_frame_set_with(frames, budget, Some(RawPrecision::F32))
                .map_err(|err| CountError::Failed(err.to_string()))?;
            develop_for_count(
                opened.reader.as_ref(),
                scratch_root,
                opened.scheduler_budget,
                None,
                control,
            )
            .map_err(count_error)?;
            opened.reader.as_ref()
        }
    };
    count_sharp_areas_reporting_with_backend(
        reader,
        reader.len(),
        reader.dimensions(),
        reader.frame(0).samples_per_pixel,
        &ParamValues::new(),
        tile_size.unwrap_or(DEFAULT_TILE_SIZE),
        control,
        on_tile,
        backend.map(|b| b as &dyn SharpnessBackend),
    )
    .map_err(count_error)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::texts::english;

    fn frames(n: usize) -> Vec<PathBuf> {
        (0..n)
            .map(|i| PathBuf::from(format!("/frames/{i:02}.tif")))
            .collect()
    }

    #[test]
    fn rows_carry_chip_name_and_fraction_of_the_largest_count() {
        let rows = build_rows(&frames(3), &[2, 8, 4], RowValue::Final);
        let fractions: Vec<f32> = rows.iter().map(|r| r.fraction).collect();
        assert_eq!(fractions, [0.25, 1.0, 0.5]);
        assert_eq!(rows[1].name, "01.tif");
        assert_eq!(rows[2].chip, source_color(2, 3));
        assert!(rows.iter().all(|r| r.mm_text.is_empty()));
    }

    #[test]
    fn capture_rows_give_each_visit_its_mm_and_count_and_tint_the_subject_ones() {
        let visits: Vec<Visit> = [
            (5_150_000, 0),
            (3_200_000, 4),
            (1_250_000, 8),
            (-600_000, 0),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (position_nm, subject_cells))| Visit {
            position_nm,
            frame: PathBuf::from(format!("/sweep/frame-{i:04}.tif")),
            subject_cells,
        })
        .collect();
        // A sweep from high to low proposes its range in that direction.
        let view = capture_view(&visits, Some((5_150_000, 1_250_000)));
        let AnalyticsView::Capture(rows, proposal) = view else {
            panic!("a capture view: {view:?}");
        };
        assert_eq!(
            proposal,
            Text::new(TextKey::AnalyticsProposedRange)
                .value("5.150")
                .value("1.250")
        );
        assert_eq!(english(&proposal), "Proposed range 5.150 \u{2013} 1.250 mm");
        let mm: Vec<&str> = rows.iter().map(|r| r.mm_text.as_str()).collect();
        assert_eq!(mm, ["5.150 mm", "3.200 mm", "1.250 mm", "\u{2212}0.600 mm"]);
        assert_eq!(
            rows.iter().map(|r| r.count).collect::<Vec<_>>(),
            [0, 4, 8, 0]
        );
        assert_eq!(
            rows.iter().map(|r| r.tinted).collect::<Vec<_>>(),
            [false, true, true, false]
        );
        assert_eq!(rows[1].name, "frame-0001.tif");
        assert_eq!(rows[1].fraction, 0.5);
        assert!(rows.iter().all(|r| r.value == RowValue::Final));
        assert!(matches!(
            capture_view(&visits, None),
            AnalyticsView::Capture(_, ref line) if *line == Text::plain("")
        ));
    }

    /// Declines every tile after counting the offer, so the count runs on the CPU.
    #[derive(Default)]
    struct Offers {
        min_pixel_frames: Option<u64>,
        calls: AtomicUsize,
    }

    impl SharpnessBackend for Offers {
        fn min_pixel_frames(&self) -> u64 {
            self.min_pixel_frames
                .unwrap_or(focusforge_core::sharp_areas::SHARPNESS_BACKEND_MIN_PIXEL_FRAMES)
        }

        fn score_tile(
            &self,
            _: &dyn focusforge_core::algorithm::TileReader,
            _: usize,
            _: focusforge_core::tile::Rect,
            _: u32,
        ) -> Result<Option<Vec<f32>>, focusforge_core::algorithm::AlgorithmError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
    }

    fn mantis_frames(n: usize) -> Vec<PathBuf> {
        (0..n)
            .map(|i| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../../fixtures/mantis-512/frames")
                    .join(format!("{i:02}.tif"))
            })
            .collect()
    }

    fn count_with(backend: Option<&Offers>) -> Vec<u32> {
        count_frames(
            &mantis_frames(3),
            None,
            &std::env::temp_dir(),
            Some(200),
            &focusforge_core::tile::NoControl,
            &mut |_| {},
            backend,
        )
        .unwrap()
        .counts
    }

    #[test]
    fn analytics_gpu_offers_every_frame_tile_at_a_zero_threshold() {
        let offers = Offers {
            min_pixel_frames: Some(0),
            ..Default::default()
        };
        let counts = count_with(Some(&offers));
        assert_eq!(counts, count_with(None));
        let tiles = focusforge_core::sharp_areas::sharpness_plan((512, 512), 200)
            .unwrap()
            .tiles()
            .len();
        assert_eq!(offers.calls.load(Ordering::SeqCst), 3 * tiles);
    }

    #[test]
    fn analytics_gpu_offers_nothing_under_the_default_threshold() {
        let offers = Offers::default();
        assert_eq!(count_with(Some(&offers)), count_with(None));
        assert_eq!(offers.calls.load(Ordering::SeqCst), 0);
    }

    /// Serves `inner` and counts the calls that would develop or adopt a store.
    struct StoreCalls {
        inner: Box<dyn FrameReader>,
        calls: AtomicUsize,
    }

    impl focusforge_core::algorithm::TileReader for StoreCalls {
        fn read_plain(
            &self,
            frame: usize,
            rect: focusforge_core::tile::Rect,
            out: &mut [u16],
        ) -> Result<(), focusforge_core::algorithm::AlgorithmError> {
            let req = focusforge_core::algorithm::ReadReq::plain(frame, rect);
            self.inner.read(req, out.into()).map(drop)
        }
    }

    impl FrameReader for StoreCalls {
        fn len(&self) -> usize {
            self.inner.len()
        }

        fn dimensions(&self) -> (u32, u32) {
            self.inner.dimensions()
        }

        fn frame(&self, index: usize) -> &focusforge_core::io::FrameDesc {
            self.inner.frame(index)
        }

        fn develop_store(
            &self,
            budget: HostBudget,
            workers: usize,
            tile_share: u64,
        ) -> Result<
            Option<focusforge_core::io::DevelopStore>,
            focusforge_core::algorithm::AlgorithmError,
        > {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.develop_store(budget, workers, tile_share)
        }

        fn develop_once(
            &self,
            scratch_root: &Path,
            store: focusforge_core::io::DevelopStore,
            budget: HostBudget,
            workers: usize,
            cancelled: &(dyn Fn() -> bool + Sync),
            developed: &AtomicUsize,
        ) -> Result<usize, focusforge_core::algorithm::AlgorithmError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner
                .develop_once(scratch_root, store, budget, workers, cancelled, developed)
        }

        fn adopt_developed_store(&self, store: &focusforge_core::io::DevelopedStore) -> bool {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.adopt_developed_store(store)
        }
    }

    #[test]
    fn a_count_through_a_shared_reader_runs_no_develop_pass() {
        let frames = mantis_frames(3);
        let shared = StoreCalls {
            inner: focusforge_core::io::open_frame_set(&frames, HostBudget::explicit(1 << 30))
                .unwrap()
                .reader,
            calls: AtomicUsize::new(0),
        };
        let counts = count_frames(
            &frames,
            Some(&shared),
            &std::env::temp_dir(),
            Some(200),
            &focusforge_core::tile::NoControl,
            &mut |_| {},
            None::<&Offers>,
        )
        .unwrap()
        .counts;
        assert_eq!(shared.calls.load(Ordering::SeqCst), 0);
        assert_eq!(counts, count_with(None));
    }

    #[test]
    fn all_zero_counts_leave_every_bar_empty() {
        let rows = build_rows(&frames(3), &[0, 0, 0], RowValue::Final);
        assert!(rows.iter().all(|r| r.fraction == 0.0 && r.count == 0));
    }

    /// `{both, either}` per neighbour pair.
    fn overlaps(pairs: &[(u32, u32)]) -> Vec<PairOverlap> {
        pairs
            .iter()
            .map(|&(both, either)| PairOverlap { both, either })
            .collect()
    }

    #[test]
    fn overlap_scale_follows_the_stops_and_clamps() {
        for (share, at) in [
            (0.0, 0.0),
            (0.025, 0.5),
            (0.05, 1.0),
            (0.125, 1.5),
            (0.2, 2.0),
            (1.0, 2.0),
            (-0.3, 0.0),
            (7.0, 2.0),
        ] {
            let got = overlap_scale(share);
            assert!((got - at).abs() < 1e-6, "share {share}: {got}, wanted {at}");
        }
    }

    #[test]
    fn overlap_scale_has_no_jump_over_a_one_tenth_percent_sweep() {
        // Inputs sit off the stops; the steepest piece rises 20 per unit share.
        let samples: Vec<f32> = (0..=1020)
            .map(|i| overlap_scale(-0.01 + 0.00037 + f64::from(i) * 0.001))
            .collect();
        for pair in samples.windows(2) {
            let step = pair[1] - pair[0];
            assert!(
                (0.0..=0.02 + 1e-5).contains(&step),
                "{} to {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn overlap_tooltip_words_line_two_by_priority() {
        let frames = frames(7);
        let segments = build_segments(
            &frames,
            &overlaps(&[(0, 0), (2, 2), (0, 16), (1, 40), (1, 30), (30, 40)]),
        );
        let percent_key = |key, percent: &str| Text::new(key).value(percent);
        assert_eq!(
            segments
                .iter()
                .map(|s| s.tooltip[1].clone())
                .collect::<Vec<_>>(),
            [
                Text::new(TextKey::AnalyticsNoSharpAreas),
                percent_key(TextKey::AnalyticsTooFew, "100 %"),
                percent_key(TextKey::AnalyticsGap, "0 %"),
                percent_key(TextKey::AnalyticsGap, "5 %"),
                percent_key(TextKey::AnalyticsOverlap, "6 %"),
                percent_key(TextKey::AnalyticsOverlap, "86 %"),
            ]
        );
        assert_eq!(
            segments[3].tooltip[0],
            Text::new(TextKey::AnalyticsPair)
                .value("4")
                .value("5")
                .value("03.tif")
                .value("04.tif")
        );
        let lines: Vec<[String; 2]> = segments
            .iter()
            .map(|s| s.tooltip.each_ref().map(english))
            .collect();
        assert_eq!(
            lines.iter().map(|l| l[1].as_str()).collect::<Vec<_>>(),
            [
                "No sharp areas in either image",
                "100 % \u{2013} too few sharp areas to be sure",
                "0 % \u{2013} likely a gap in focus here",
                "5 % \u{2013} likely a gap in focus here",
                "6 % of their sharp areas overlap",
                "86 % of their sharp areas overlap",
            ]
        );
        assert_eq!(lines[3][0], "Images 4 and 5 \u{b7} 03.tif, 04.tif");
        assert_eq!(
            segments
                .iter()
                .map(|s| s.percent.as_str())
                .collect::<Vec<_>>(),
            ["", "100 %", "0 %", "5 %", "6 %", "86 %"]
        );
        assert_eq!(
            segments.iter().map(|s| s.dimmed).collect::<Vec<_>>(),
            [true, true, false, false, false, false]
        );
        assert_eq!(
            segments.iter().map(|s| s.has_data).collect::<Vec<_>>(),
            [false, true, true, true, true, true]
        );
        // The no-data line is the one copy allowed to say "either".
        for (i, line) in lines.iter().enumerate() {
            let text = line.join("\n").to_lowercase();
            for word in ["cell", "union", "dice", "both"] {
                assert!(!text.contains(word), "{word:?} in {text:?}");
            }
            assert!(i == 0 || !text.contains("either"), "{text:?}");
        }
    }
}
