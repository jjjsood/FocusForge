// SPDX-License-Identifier: GPL-3.0-or-later
//! Closed-loop capture: a run followed by a coverage check of its frames in
//! rail order and re-shoot passes over the gaps it flags.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use focusforge_core::params::{ParamDesc, ParamKind, ParamValue, ParamValues};
use focusforge_core::project::capture_log::{self, ShotRecord};
use serde::Serialize;

use crate::coverage::{FocusGap, ScoreError, focus_gaps, score_frames};
use crate::sequencer::{self, Event, Rig, RunControl, SequenceError, Settings, Summary};

/// Id of the retry limit.
pub const PASSES_ID: &str = "reshoot_passes";

/// The re-shoot settings.
pub static RESHOOT_PARAMS: LazyLock<Vec<ParamDesc>> = LazyLock::new(|| {
    vec![ParamDesc {
        id: PASSES_ID.to_string(),
        label: "Re-shoot passes".to_string(),
        help: "How many times the run shoots again over the focus gaps it finds, each pass at \
               the middle of every gap still open. 0 reports the gaps without shooting."
            .to_string(),
        kind: ParamKind::Int { min: 0, max: 10 },
        default: ParamValue::Int(3),
        advanced: false,
        auto: None,
        host_default: None,
        stack_max: None,
    }]
});

/// The retry limit in values resolved against [`RESHOOT_PARAMS`].
pub fn passes_from_values(values: &ParamValues) -> u32 {
    values
        .get(PASSES_ID)
        .and_then(ParamValue::as_i64)
        .and_then(|n| u32::try_from(n).ok())
        .expect("resolved against RESHOOT_PARAMS")
}

/// One re-shoot pass: what the check before it found and what it did about it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PassReport {
    /// Number of the pass the check led to; the pass shot nothing when
    /// `targets_nm` is empty.
    pub pass: u32,
    pub gaps: Vec<FocusGap>,
    /// Rail positions shot, in run order.
    pub targets_nm: Vec<i64>,
    /// Gaps too narrow for the axis to move into.
    pub too_narrow: Vec<FocusGap>,
    /// Target positions still without a frame at this check, in run order.
    pub missing_nm: Vec<i64>,
}

/// What the coverage check found over a run and its re-shoot passes.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Coverage {
    pub passes: Vec<PassReport>,
    /// Gaps still open at the end, in rail order; empty when all closed.
    pub remaining: Vec<FocusGap>,
    /// Target positions still without a frame at the end, in run order.
    pub missing_nm: Vec<i64>,
}

impl PassReport {
    /// The pass in words, then a line per gap the axis cannot move into.
    pub fn lines(&self) -> Vec<String> {
        let found = self.gaps.len();
        let shot = if self.targets_nm.is_empty() {
            "nothing to shoot".to_string()
        } else {
            format!("re-shot at {} mm", mm_list(&self.targets_nm))
        };
        let missed = self.missing_nm.len();
        let mut parts = Vec::new();
        // A check that only missed frames says nothing about gaps.
        if found > 0 || missed == 0 {
            let plural = if found == 1 { "" } else { "s" };
            parts.push(format!("{found} gap{plural} flagged"));
        }
        if missed > 0 {
            let plural = if missed == 1 { "" } else { "s" };
            parts.push(format!("{missed} shot{plural} without a frame"));
        }
        parts.push(shot);
        let head = format!("re-shoot pass {}: {}", self.pass, parts.join(", "));
        let narrow = self
            .too_narrow
            .iter()
            .map(|gap| format!("  not re-shootable, below the rail's minimum step: {gap}"));
        std::iter::once(head).chain(narrow).collect()
    }
}

impl Coverage {
    /// No gap is open and every position has a frame.
    pub fn complete(&self) -> bool {
        self.remaining.is_empty() && self.missing_nm.is_empty()
    }

    /// How the check ended, in words.
    pub fn verdict(&self) -> String {
        if self.complete() {
            let closed = if self.passes.is_empty() {
                "no focus gaps"
            } else if self.passes.iter().all(|pass| pass.gaps.is_empty()) {
                // The passes shot only positions whose frame was missing.
                "every position has a frame"
            } else {
                "focus gaps closed"
            };
            return closed.to_string();
        }
        let shot = self
            .passes
            .iter()
            .filter(|pass| !pass.targets_nm.is_empty())
            .count();
        let plural = if shot == 1 { "" } else { "es" };
        let gaps = "focus gaps remain";
        let open = match self.missing_nm.len() {
            0 => gaps.to_string(),
            n => {
                let positions = if n == 1 { "position" } else { "positions" };
                let missing = format!("{n} {positions} still without a frame");
                if self.remaining.is_empty() {
                    missing
                } else {
                    format!("{gaps} and {missing}")
                }
            }
        };
        format!("{open} after {shot} re-shoot pass{plural}")
    }

    /// The positions still without a frame, in words; `None` when there is none.
    pub fn missing_line(&self) -> Option<String> {
        (!self.missing_nm.is_empty())
            .then(|| format!("still without a frame: {} mm", mm_list(&self.missing_nm)))
    }

    /// Every pass's lines, then the gaps and positions still open and the verdict.
    pub fn lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.passes.iter().flat_map(PassReport::lines).collect();
        lines.extend(self.remaining.iter().map(ToString::to_string));
        lines.extend(self.missing_line());
        lines.push(self.verdict());
        lines
    }
}

fn mm_list(positions_nm: &[i64]) -> String {
    let at: Vec<_> = positions_nm.iter().map(|&nm| exact_mm(nm)).collect();
    at.join(", ")
}

/// A finished stack in words: its shots and the log at `log`.
pub fn completed_line(summary: &Summary, log: &Path) -> String {
    format!(
        "completed: {total} of {total} shots ({} taken now), log {}",
        summary.taken,
        log.display(),
        total = summary.total,
    )
}

/// Millimetres exact to the nanometre, without trailing zeros.
pub fn exact_mm(nm: i64) -> String {
    let text = format!("{:.6}", nm as f64 / 1_000_000.0);
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// A finished run.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// The main pass.
    pub summary: Summary,
    /// `None` when the rig delivers no frames, so there is nothing to check.
    pub coverage: Option<Coverage>,
}

#[derive(Debug, thiserror::Error)]
pub enum ReshootError {
    #[error(transparent)]
    Sequence(#[from] SequenceError),
    #[error(transparent)]
    Score(#[from] ScoreError),
}

/// The re-shoot targets, sorted in run direction `dir` and without repeats:
/// every position in `missing` and one per gap at the middle of its rail
/// interval; and the gaps whose half interval is below the axis's minimum step
/// (below 1 nm when it reports none), which are not moved into. A gap without
/// rail positions cannot be shot and counts as too narrow. A midpoint closer
/// than that step to a missing position is left to it.
pub fn plan_pass(
    gaps: &[FocusGap],
    missing: &[i64],
    min_step_nm: Option<u64>,
    dir: i64,
) -> (Vec<i64>, Vec<FocusGap>) {
    let min_step = min_step_nm.unwrap_or(0).max(1);
    let mut targets = missing.to_vec();
    let mut too_narrow = Vec::new();
    for gap in gaps {
        match gap.positions_nm {
            Some((a, b)) if u128::from(a.abs_diff(b)) >= 2 * u128::from(min_step) => {
                let middle = ((i128::from(a) + i128::from(b)) / 2) as i64;
                if missing.iter().all(|&at| at.abs_diff(middle) >= min_step) {
                    targets.push(middle);
                }
            }
            _ => too_narrow.push(gap.clone()),
        }
    }
    sort_in_run_order(&mut targets, dir);
    (targets, too_narrow)
}

fn sort_in_run_order(positions_nm: &mut Vec<i64>, dir: i64) {
    positions_nm.sort_by_key(|&nm| i128::from(nm) * i128::from(dir));
    positions_nm.dedup();
}

/// The targets of the frame-less shots that no later shot at the same target
/// gave a frame, in run order.
fn missed_positions(shots: &[ShotRecord], dir: i64) -> Vec<i64> {
    let mut missed = BTreeSet::new();
    for shot in shots {
        match shot.frame {
            Some(_) => missed.remove(&shot.target_nm),
            None => missed.insert(shot.target_nm),
        };
    }
    let mut missed: Vec<i64> = missed.into_iter().collect();
    sort_in_run_order(&mut missed, dir);
    missed
}

/// Runs `targets`, then, when the rig delivers frames (each logged frame at
/// `out_dir/<name>`), checks them in rail order for focus gaps and shoots up to
/// `passes` re-shoot passes at the middle of each open gap and at each position
/// whose frame never arrived, checking after every pass. It ends when no gap and
/// no such position remains, the log holds `passes` passes, or every open gap is
/// too narrow for the axis and no position is missing. Every check is reported as
/// [`Event::Gaps`], and each frame it scores as [`Event::Scored`]; a stop also
/// ends the scoring, after the frame being scored. A resume finishes the main
/// pass, then plans from what the log shows.
#[allow(clippy::too_many_arguments)]
pub fn run(
    rig: &Rig,
    targets: &[i64],
    settings: &Settings,
    passes: u32,
    out_dir: &Path,
    resume: bool,
    control: &RunControl,
    mut on_event: impl FnMut(Event),
) -> Result<Outcome, ReshootError> {
    let summary = sequencer::run(
        rig,
        targets,
        settings,
        out_dir,
        resume,
        control,
        &mut on_event,
    )?;
    if rig.frames.is_none() {
        return Ok(Outcome {
            summary,
            coverage: None,
        });
    }
    let dir = sequencer::direction(targets[0], targets[targets.len() - 1]);
    let min_step_nm = rig.axis.capabilities().min_step_nm;
    let mut scored: BTreeMap<String, Vec<f32>> = BTreeMap::new();
    let mut cells = Vec::new();
    let mut reports = Vec::new();
    let (remaining, missing_nm) = loop {
        let log = capture_log::read(&summary.log).map_err(SequenceError::from)?;
        if control.is_stopped() {
            let done = log.shots.len();
            return Err(SequenceError::Stopped { done, total: done }.into());
        }
        let mut shots: Vec<&ShotRecord> = log.shots.iter().filter(|s| s.frame.is_some()).collect();
        // Stable: shots at one position keep their shot order.
        shots.sort_by_key(|s| i128::from(s.reported_nm) * i128::from(dir));
        let name = |s: &ShotRecord| s.frame.clone().expect("filtered to shots with a frame");
        let fresh: Vec<_> = shots
            .iter()
            .map(|s| name(s))
            .filter(|n| !scored.contains_key(n))
            .collect();
        let paths: Vec<_> = fresh.iter().map(|n| out_dir.join(n)).collect();
        let Some((new_cells, rows)) = score_frames(&paths, control, |done, total| {
            on_event(Event::Scored { done, total });
        })?
        else {
            let done = log.shots.len();
            return Err(SequenceError::Stopped { done, total: done }.into());
        };
        if cells.is_empty() {
            cells = new_cells;
        }
        scored.extend(fresh.into_iter().zip(rows));
        let rows: Vec<Vec<f32>> = shots.iter().map(|s| scored[&name(s)].clone()).collect();
        let positions: Vec<i64> = shots.iter().map(|s| s.reported_nm).collect();
        let gaps = focus_gaps(&cells, &rows, Some(&positions));
        let missing = missed_positions(&log.shots, dir);
        let done_passes = log.shots.iter().map(|s| s.pass).max().unwrap_or(0);
        let pass = done_passes + 1;
        if (gaps.is_empty() && missing.is_empty()) || done_passes >= passes {
            on_event(Event::Gaps(PassReport {
                pass,
                gaps: gaps.clone(),
                targets_nm: Vec::new(),
                too_narrow: Vec::new(),
                missing_nm: missing.clone(),
            }));
            break (gaps, missing);
        }
        let (pass_targets, too_narrow) = plan_pass(&gaps, &missing, min_step_nm, dir);
        let report = PassReport {
            pass,
            gaps: gaps.clone(),
            targets_nm: pass_targets.clone(),
            too_narrow,
            missing_nm: missing.clone(),
        };
        on_event(Event::Gaps(report.clone()));
        reports.push(report);
        if pass_targets.is_empty() {
            break (gaps, missing);
        }
        sequencer::reshoot(
            rig,
            targets,
            pass,
            &pass_targets,
            settings,
            out_dir,
            control,
            &mut on_event,
        )?;
    };
    Ok(Outcome {
        summary,
        coverage: Some(Coverage {
            passes: reports,
            remaining,
            missing_nm,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gap(from: i64, to: i64) -> FocusGap {
        FocusGap {
            frames: (0, 1),
            positions_nm: Some((from, to)),
            cells: Vec::new(),
            severity: 0.5,
        }
    }

    #[test]
    fn plan_pass_shoots_the_midpoints_in_run_direction() {
        let ascending = [gap(5_000, 7_000), gap(1_000, 3_000), gap(1_000, 3_000)];
        let (targets, narrow) = plan_pass(&ascending, &[], None, 1);
        assert_eq!(targets, [2_000, 6_000]);
        assert!(narrow.is_empty());

        let descending = [gap(3_000, 1_000), gap(7_000, 5_000)];
        let (targets, _) = plan_pass(&descending, &[], None, -1);
        assert_eq!(targets, [6_000, 2_000]);
    }

    #[test]
    fn plan_pass_treats_a_half_interval_at_the_minimum_step_as_shootable() {
        let gaps = [gap(0, 2_000)];
        assert_eq!(plan_pass(&gaps, &[], Some(1_000), 1).0, [1_000]);
        let (targets, narrow) = plan_pass(&gaps, &[], Some(1_001), 1);
        assert!(targets.is_empty());
        assert_eq!(narrow, gaps);
    }

    #[test]
    fn plan_pass_without_a_reported_minimum_step_needs_a_two_nm_interval() {
        assert_eq!(plan_pass(&[gap(0, 2)], &[], None, 1).0, [1]);
        assert!(plan_pass(&[gap(0, 1)], &[], None, 1).0.is_empty());
    }

    #[test]
    fn plan_pass_keeps_missed_positions_and_drops_midpoints_too_close() {
        // The midpoint is at 1000 and the minimum step is 100.
        let plan = |missing: &[i64]| plan_pass(&[gap(0, 2_000)], missing, Some(100), 1).0;
        assert_eq!(plan(&[1_099]), [1_099]);
        assert_eq!(plan(&[901]), [901]);
        assert_eq!(plan(&[1_100]), [1_000, 1_100]);
        assert_eq!(plan(&[900]), [900, 1_000]);
        assert_eq!(plan(&[1_000]), [1_000]);

        let (targets, _) = plan_pass(&[gap(3_000, 1_000)], &[500, 5_000], Some(100), -1);
        assert_eq!(targets, [5_000, 2_000, 500]);

        // A gap too narrow to shoot takes no missed position with it.
        let (targets, narrow) = plan_pass(&[gap(0, 100)], &[50], Some(100), 1);
        assert_eq!(targets, [50]);
        assert_eq!(narrow, [gap(0, 100)]);
    }

    #[test]
    fn coverage_words_name_frames_that_never_arrived() {
        let gap = gap(0, 1_000_000);
        let check = |gaps: &[FocusGap], missing: &[i64]| PassReport {
            pass: 1,
            gaps: gaps.to_vec(),
            targets_nm: vec![900_000],
            too_narrow: Vec::new(),
            missing_nm: missing.to_vec(),
        };
        let coverage = |passes, remaining: &[FocusGap], missing: &[i64]| Coverage {
            passes,
            remaining: remaining.to_vec(),
            missing_nm: missing.to_vec(),
        };
        // Only a frame was missing: no word about gaps.
        let recovered = coverage(vec![check(&[], &[900_000])], &[], &[]);
        assert!(recovered.complete());
        assert_eq!(
            recovered.lines(),
            [
                "re-shoot pass 1: 1 shot without a frame, re-shot at 0.9 mm",
                "every position has a frame",
            ]
        );
        let both = coverage(vec![check(std::slice::from_ref(&gap), &[1, 2])], &[], &[]);
        assert_eq!(
            both.lines(),
            [
                "re-shoot pass 1: 1 gap flagged, 2 shots without a frame, re-shot at 0.9 mm",
                "focus gaps closed",
            ]
        );
        let missing = coverage(Vec::new(), &[], &[900_000, 1_200_000]);
        assert!(!missing.complete());
        assert_eq!(
            missing.lines(),
            [
                "still without a frame: 0.9, 1.2 mm",
                "2 positions still without a frame after 0 re-shoot passes",
            ]
        );
        let open = coverage(
            vec![check(&[], &[900_000])],
            std::slice::from_ref(&gap),
            &[900_000],
        );
        assert_eq!(
            open.verdict(),
            "focus gaps remain and 1 position still without a frame after 1 re-shoot pass"
        );
    }

    #[test]
    fn reshoot_passes_is_an_integer_from_zero_to_ten_defaulting_to_three() {
        let desc = &RESHOOT_PARAMS[0];
        assert_eq!(desc.id, PASSES_ID);
        assert!(matches!(desc.kind, ParamKind::Int { min: 0, max: 10 }));
        assert_eq!(desc.default, ParamValue::Int(3));
    }

    #[test]
    fn coverage_lines_word_every_outcome() {
        let gap = FocusGap {
            frames: (0, 1),
            positions_nm: Some((0, 1_000_000)),
            cells: Vec::new(),
            severity: 0.5,
        };
        let pass = |pass, targets_nm: &[i64], too_narrow: Vec<FocusGap>| PassReport {
            pass,
            gaps: vec![gap.clone()],
            targets_nm: targets_nm.to_vec(),
            too_narrow,
            missing_nm: Vec::new(),
        };
        let check = |passes: Vec<PassReport>, remaining: Vec<FocusGap>| {
            Coverage {
                passes,
                remaining,
                missing_nm: Vec::new(),
            }
            .lines()
        };
        assert_eq!(check(Vec::new(), Vec::new()), ["no focus gaps"]);
        let shot = "re-shoot pass 1: 1 gap flagged, re-shot at 0.5 mm";
        assert_eq!(
            check(vec![pass(1, &[500_000], Vec::new())], Vec::new()),
            [shot, "focus gaps closed"]
        );
        let open = gap.to_string();
        assert_eq!(
            check(vec![pass(1, &[500_000], Vec::new())], vec![gap.clone()]),
            [shot, &open, "focus gaps remain after 1 re-shoot pass"]
        );
        let two = vec![
            pass(1, &[500_000], Vec::new()),
            pass(2, &[250_000, 750_000], Vec::new()),
        ];
        assert_eq!(
            check(two, vec![gap.clone()])[1..],
            [
                "re-shoot pass 2: 1 gap flagged, re-shot at 0.25, 0.75 mm",
                &open,
                "focus gaps remain after 2 re-shoot passes",
            ]
        );
        assert_eq!(
            check(Vec::new(), vec![gap.clone()]),
            [&open, "focus gaps remain after 0 re-shoot passes"]
        );
        let mut found_two = pass(1, &[], vec![gap.clone()]);
        found_two.gaps.push(gap.clone());
        assert_eq!(
            found_two.lines(),
            [
                "re-shoot pass 1: 2 gaps flagged, nothing to shoot".to_string(),
                format!("  not re-shootable, below the rail's minimum step: {gap}"),
            ]
        );
        let summary = Summary {
            taken: 1,
            total: 3,
            log: std::path::PathBuf::new(),
        };
        assert_eq!(
            completed_line(&summary, Path::new("run/log")),
            "completed: 3 of 3 shots (1 taken now), log run/log"
        );
    }
}
