// SPDX-License-Identifier: GPL-3.0-or-later
//! Focus-gap detection over a table of per-cell focus scores.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use focusforge_core::algorithm::AlgorithmError;
use focusforge_core::fuse::LiveDepthMap;
use focusforge_core::io::{FrameError, open_frame_set};
use focusforge_core::params::{self, ParamValues};
use focusforge_core::tile::plan::DEFAULT_TILE_SIZE;
use focusforge_core::tile::{HostBudget, Rect};
use focusforge_core::{host, registry};
use serde::Serialize;

use crate::sequencer::RunControl;

/// Fraction of a cell's peak focus (above its floor) that the neighbour of
/// its peak frame must reach for the two frames' sharp zones to overlap.
/// Adjacent depth-of-field zones overlap at half of the peak.
pub const COVERAGE_FRACTION: f32 = 0.5;

/// A cell whose peak score is at most this multiple of its lowest score has
/// no subject detail: the variation is noise or texture-free surface. On
/// 512 x 512 frames sampled every eighth frame of a 61-frame sweep, the
/// peak-to-floor ratio of the 64 cells has median 1.35, 90th percentile 2.9
/// and maximum 5.6.
pub const FEATURELESS_CONTRAST: f32 = 2.0;

/// A stretch of subject that no frame rendered sharp, between two
/// consecutive frames of the stack.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FocusGap {
    /// Indices of the frame pair, earlier first.
    pub frames: (usize, usize),
    /// Rail positions of the pair in nanometres, when the caller knows them.
    pub positions_nm: Option<(i64, i64)>,
    /// The cells whose focus is not covered across the step.
    pub cells: Vec<Rect>,
    /// 0 to 1: how far the neighbour falls short of the cell's peak, worst cell.
    pub severity: f32,
}

impl fmt::Display for FocusGap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (a, b) = self.frames;
        write!(f, "step too large between frame {a} and frame {b} ")?;
        match self.positions_nm {
            Some((from, to)) => write!(
                f,
                "(rail {:.3} mm to {:.3} mm)",
                from as f64 / 1e6,
                to as f64 / 1e6
            )?,
            None => write!(f, "(positions unknown)")?,
        }
        let n = self.cells.len();
        write!(
            f,
            ": {n} cell{}, severity {:.2}",
            if n == 1 { "" } else { "s" },
            self.severity
        )
    }
}

/// Finds the frame pairs whose step leaves part of the subject unfocused, in
/// frame-pair order. `scores[f][c]` is the focus score of cell `cells[c]` in
/// frame `f`; `positions_nm`, if given, has one rail position per frame. For a cell with
/// subject detail, the larger neighbour of its peak frame, relative to the cell's
/// lowest score, must reach [`COVERAGE_FRACTION`] of the peak or the pair is a
/// gap; a peak at the first or last frame never is. Panics on mismatched shapes.
pub fn focus_gaps(
    cells: &[Rect],
    scores: &[Vec<f32>],
    positions_nm: Option<&[i64]>,
) -> Vec<FocusGap> {
    assert!(
        scores.iter().all(|row| row.len() == cells.len()),
        "every score row has one value per cell"
    );
    if let Some(positions) = positions_nm {
        assert_eq!(
            positions.len(),
            scores.len(),
            "one position per frame, or none"
        );
    }
    if scores.len() < 3 {
        return Vec::new();
    }
    let mut pairs: BTreeMap<(usize, usize), (Vec<Rect>, f32)> = BTreeMap::new();
    for (c, cell) in cells.iter().enumerate() {
        let column = || scores.iter().map(|row| row[c]);
        let floor = column().fold(f32::INFINITY, f32::min);
        let (peak_frame, peak) =
            column()
                .enumerate()
                .fold((0, f32::NEG_INFINITY), |best, (f, s)| {
                    if s > best.1 { (f, s) } else { best }
                });
        if peak <= floor * FEATURELESS_CONTRAST || peak_frame == 0 || peak_frame == scores.len() - 1
        {
            continue;
        }
        let (before, after) = (scores[peak_frame - 1][c], scores[peak_frame + 1][c]);
        let (neighbour_frame, neighbour) = if before >= after {
            (peak_frame - 1, before)
        } else {
            (peak_frame + 1, after)
        };
        let covered = (neighbour - floor) / (peak - floor);
        if covered < COVERAGE_FRACTION {
            let pair = (
                peak_frame.min(neighbour_frame),
                peak_frame.max(neighbour_frame),
            );
            let entry = pairs.entry(pair).or_default();
            entry.0.push(*cell);
            entry.1 = entry.1.max(1.0 - covered);
        }
    }
    pairs
        .into_iter()
        .map(|(frames, (cells, severity))| FocusGap {
            frames,
            positions_nm: positions_nm.map(|p| (p[frames.0], p[frames.1])),
            cells,
            severity,
        })
        .collect()
}

/// A frame that could not be scored.
#[derive(Debug, thiserror::Error)]
pub enum ScoreError {
    #[error("{}: {source}", frame.display())]
    Open {
        frame: PathBuf,
        #[source]
        source: Box<FrameError>,
    },
    #[error("{}: {source}", frame.display())]
    Score {
        frame: PathBuf,
        #[source]
        source: Box<AlgorithmError>,
    },
}

/// Coverage cells and, per frame, its per-cell focus scores.
type FrameScores = (Vec<Rect>, Vec<Vec<f32>>);

/// The coverage cells and the per-cell focus scores of each frame, in order,
/// from one throwaway live stack. A frame's scores depend on that frame alone.
/// No frames give no cells.
///
/// `on_scored(done, total)` runs after each frame. A stop on `control` ends the
/// scoring before the next frame and returns `Ok(None)`.
pub fn score_frames(
    frames: &[PathBuf],
    control: &RunControl,
    mut on_scored: impl FnMut(usize, usize),
) -> Result<Option<FrameScores>, ScoreError> {
    let snapshot = host::snapshot();
    let budget = HostBudget::host_derived(&snapshot);
    let algorithm = registry::find_stack("depth-map").expect("depth-map is registered");
    let resolved = params::resolve_in(algorithm.params(), &ParamValues::new(), None, &snapshot)
        .expect("the default depth-map settings resolve");
    let values = params::resolved_values(&resolved);
    let mut live: Option<LiveDepthMap> = None;
    let mut scores = Vec::with_capacity(frames.len());
    for (index, path) in frames.iter().enumerate() {
        if control.is_stopped() {
            return Ok(None);
        }
        let open = |source| ScoreError::Open {
            frame: path.clone(),
            source: Box::new(source),
        };
        let scoring = |source| ScoreError::Score {
            frame: path.clone(),
            source: Box::new(source),
        };
        let opened = open_frame_set(std::slice::from_ref(path), budget).map_err(open)?;
        let live = match &mut live {
            Some(live) => live,
            empty => {
                let (width, height) = opened.reader.dimensions();
                empty.insert(
                    LiveDepthMap::new(
                        width,
                        height,
                        opened.reader.frame(0).samples_per_pixel,
                        &values,
                        DEFAULT_TILE_SIZE,
                    )
                    .map_err(scoring)?,
                )
            }
        };
        scores.push(
            live.fold(opened.reader.as_ref(), 0)
                .map_err(scoring)?
                .cell_scores,
        );
        on_scored(index + 1, frames.len());
    }
    Ok(Some((
        live.map_or_else(Vec::new, |l| l.cells().to_vec()),
        scores,
    )))
}
