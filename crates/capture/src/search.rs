// SPDX-License-Identifier: GPL-3.0-or-later
//! Start and end search: the peak rule over per-position, per-cell sharpness.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::coverage::{FEATURELESS_CONTRAST, ScoreError, score_frames};
use crate::folder_watch::Rejected;
use crate::sequencer::{self, Event, Rig, RunControl, SequenceError, Settings};
use crate::{CaptureError, Frame, FrameSource, FrameSourceCapabilities};

/// Why a sweep proposes no range.
///
/// A cell has detail when its peak exceeds [`FEATURELESS_CONTRAST`] times its
/// lowest score, and is a subject cell when the lowest score on each side of
/// its first maximum is also under the peak divided by that factor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NoRange {
    /// No cell is a subject cell and none runs past the span.
    #[error("no subject found: no cell has a sharpness peak inside the span")]
    NoSubject,
    /// A cell with detail peaks at the first or last position; names the first
    /// such position.
    #[error("the subject extends past the span at {} mm; widen the span", mm(*.position_nm))]
    SubjectPastSpan { position_nm: i64 },
}

fn mm(nm: i64) -> f64 {
    nm as f64 / 1e6
}

/// A proposed capture range, `(start_nm, end_nm)`, in sweep direction: the
/// earliest to the latest subject peak, each widened by `step_nm` along the
/// sweep and clamped to the swept positions.
pub type Range = (i64, i64);

/// Applies the peak rule to `scores[p][c]`, the sharpness of cell `c` at
/// `positions_nm[p]` (sweep order). Returns, per position, how many cells
/// peak there, and the proposed [`Range`] or why there is none ([`NoRange`]).
/// Panics if the rows are ragged or their count differs from the positions'.
pub fn propose(
    positions_nm: &[i64],
    scores: &[Vec<f32>],
    step_nm: u64,
) -> (Vec<usize>, Result<Range, NoRange>) {
    assert_eq!(
        positions_nm.len(),
        scores.len(),
        "one position per score row"
    );
    let cells = scores.first().map_or(0, Vec::len);
    assert!(
        scores.iter().all(|row| row.len() == cells),
        "one score per cell in every row"
    );
    let last = scores.len().saturating_sub(1);
    let mut counts = vec![0; scores.len()];
    let mut past_span: Option<usize> = None;
    for c in 0..cells {
        let column = || scores.iter().map(|row| row[c]);
        let (peak_at, peak) = column()
            .enumerate()
            .fold((0, f32::NEG_INFINITY), |best, (p, s)| {
                if s > best.1 { (p, s) } else { best }
            });
        let lowest = |values: &mut dyn Iterator<Item = f32>| values.fold(f32::INFINITY, f32::min);
        if peak <= lowest(&mut column()) * FEATURELESS_CONTRAST {
            continue;
        }
        if peak_at == 0 || peak_at == last {
            past_span = Some(past_span.map_or(peak_at, |p| p.min(peak_at)));
            continue;
        }
        let falls = |side: f32| peak > side * FEATURELESS_CONTRAST;
        if falls(lowest(&mut column().take(peak_at)))
            && falls(lowest(&mut column().skip(peak_at + 1)))
        {
            counts[peak_at] += 1;
        }
    }
    let range = match (past_span, counts.iter().position(|&n| n > 0)) {
        (Some(p), _) => Err(NoRange::SubjectPastSpan {
            position_nm: positions_nm[p],
        }),
        (None, None) => Err(NoRange::NoSubject),
        (None, Some(earliest)) => {
            let latest = counts.iter().rposition(|&n| n > 0).expect("a count is set");
            let (first, end) = (positions_nm[0], positions_nm[last]);
            let margin =
                i64::try_from(step_nm).unwrap_or(i64::MAX) * if end >= first { 1 } else { -1 };
            let clamp = |p: i64| p.clamp(first.min(end), first.max(end));
            Ok((
                clamp(positions_nm[earliest].saturating_sub(margin)),
                clamp(positions_nm[latest].saturating_add(margin)),
            ))
        }
    };
    (counts, range)
}

/// One visited position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Visit {
    pub position_nm: i64,
    /// The frame shot there.
    pub frame: PathBuf,
    /// Cells whose sharpness peaks at this position.
    pub subject_cells: usize,
}

/// A finished sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchReport {
    pub visits: Vec<Visit>,
    pub range: Result<Range, NoRange>,
}

#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error("the rig has no frame source; the search measures the frames it delivers")]
    NoFrameSource,
    #[error(transparent)]
    Sweep(#[from] SequenceError),
    #[error(transparent)]
    Score(#[from] ScoreError),
}

/// A frame source that remembers the path of every frame it delivers.
struct Recording {
    inner: Arc<dyn FrameSource>,
    delivered: Mutex<Vec<PathBuf>>,
}

// `ties_frames_to_shots` is not forwarded: the sweep pairs frames with targets
// in order, so it stops on a missed frame.
impl FrameSource for Recording {
    fn capabilities(&self) -> FrameSourceCapabilities {
        self.inner.capabilities()
    }

    fn start(&self) -> Result<(), CaptureError> {
        self.inner.start()
    }

    fn stop(&self) -> Result<(), CaptureError> {
        self.inner.stop()
    }

    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        let frame = self.inner.next_frame(timeout)?;
        self.delivered
            .lock()
            .expect("the frame record is never poisoned")
            .push(frame.path.clone());
        Ok(frame)
    }

    fn fired(&self, at: SystemTime) {
        self.inner.fired(at);
    }

    fn set_clock_offset(&self, seconds: f64) {
        self.inner.set_clock_offset(seconds);
    }

    fn take_rejected(&self) -> Vec<Rejected> {
        self.inner.take_rejected()
    }
}

/// Sweeps the axis from `from_nm` toward `to_nm` in steps of `step_nm`, shoots
/// at each position and proposes a capture range from the frames' sharpness.
///
/// The sweep is a [`sequencer::run`] over the positions, so its refusals,
/// stop and frame timeout come back as [`SearchError::Sweep`]. Each scored frame
/// is reported as [`Event::Scored`]; a stop also ends the scoring, after the
/// frame being scored. Its frames and `capture-log.ndjson` stay in `out_dir`; a
/// folder that holds a log is refused.
#[allow(clippy::too_many_arguments)]
pub fn run(
    rig: &Rig,
    from_nm: i64,
    to_nm: i64,
    step_nm: i64,
    settings: &Settings,
    out_dir: &Path,
    control: &RunControl,
    mut on_event: impl FnMut(Event),
) -> Result<SearchReport, SearchError> {
    let inner = rig.frames.clone().ok_or(SearchError::NoFrameSource)?;
    let targets = sequencer::positions(from_nm, to_nm, step_nm).map_err(SequenceError::from)?;
    let recording = Arc::new(Recording {
        inner,
        delivered: Mutex::new(Vec::new()),
    });
    let sweep = Rig {
        axis: Arc::clone(&rig.axis),
        second_axis: None,
        trigger: Arc::clone(&rig.trigger),
        frames: Some(Arc::clone(&recording) as Arc<dyn FrameSource>),
    };
    sequencer::run(
        &sweep,
        &targets,
        settings,
        out_dir,
        false,
        control,
        &mut on_event,
    )?;
    let frames = recording
        .delivered
        .lock()
        .expect("the frame record is never poisoned")
        .clone();
    let Some((_, scores)) = score_frames(&frames, control, |done, total| {
        on_event(Event::Scored { done, total });
    })?
    else {
        return Err(SequenceError::Stopped {
            done: frames.len(),
            total: targets.len(),
        }
        .into());
    };
    let step = step_nm.unsigned_abs();
    let (counts, range) = propose(&targets, &scores, step);
    let visits = targets
        .iter()
        .zip(frames)
        .zip(counts)
        .map(|((&position_nm, frame), subject_cells)| Visit {
            position_nm,
            frame,
            subject_cells,
        })
        .collect();
    Ok(SearchReport { visits, range })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorKind;

    /// A source that notes the clock offsets it is told.
    #[derive(Default)]
    struct Noting(std::sync::Mutex<Vec<f64>>);

    impl FrameSource for Noting {
        fn capabilities(&self) -> FrameSourceCapabilities {
            FrameSourceCapabilities::default()
        }
        fn start(&self) -> Result<(), CaptureError> {
            Ok(())
        }
        fn stop(&self) -> Result<(), CaptureError> {
            Ok(())
        }
        fn next_frame(&self, _: Duration) -> Result<Frame, CaptureError> {
            Err(CaptureError::new(ErrorKind::NoFrameArrived, "none"))
        }
        fn set_clock_offset(&self, seconds: f64) {
            self.0.lock().unwrap().push(seconds);
        }
    }

    #[test]
    fn recording_forwards_a_clock_offset() {
        let inner = Arc::new(Noting::default());
        let recording = Recording {
            inner: inner.clone(),
            delivered: Mutex::default(),
        };
        recording.set_clock_offset(-3600.25);
        assert_eq!(*inner.0.lock().unwrap(), [-3600.25]);
    }
}
