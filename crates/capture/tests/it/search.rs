// SPDX-License-Identifier: GPL-3.0-only
//! Start and end search: the peak rule over synthetic score tables.

use std::fs;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use focusforge_capture::search::{NoRange, SearchError, SearchReport, propose, run};
use focusforge_capture::sequencer::{Event, InvalidRun, Rig, RunControl, SequenceError, Settings};
use focusforge_capture::simulator::{SimulatedRig, SimulatorConfig, connect};
use tempfile::TempDir;

const MM: i64 = 1_000_000;
/// Carriage distance between the simulator's replayed frames.
const SPACING: i64 = 300_000;
/// Carriage position of the first and of the last replayed frame.
const FIRST: i64 = 2 * MM;
const LAST: i64 = FIRST + 7 * SPACING;

/// A per-position table from per-cell columns.
fn table(columns: &[Vec<f32>]) -> Vec<Vec<f32>> {
    (0..columns[0].len())
        .map(|p| columns.iter().map(|c| c[p]).collect())
        .collect()
}

const POSITIONS: [i64; 6] = [0, 100, 250, 400, 460, 500];

#[test]
fn start_end_search_rule_single_cell_widens_by_one_step() {
    let scores = table(&[vec![1.0, 1.0, 10.0, 1.0, 1.0, 1.0]]);
    let (counts, range) = propose(&POSITIONS, &scores, 100);
    assert_eq!(counts, [0, 0, 1, 0, 0, 0]);
    assert_eq!(range, Ok((150, 350)));
}

#[test]
fn start_end_search_rule_spans_the_earliest_to_the_latest_peak_and_clamps() {
    let scores = table(&[
        vec![1.0, 9.0, 1.0, 1.0, 1.0, 1.0],
        vec![1.0, 1.0, 1.0, 1.0, 8.0, 1.0],
        vec![1.0, 1.0, 1.0, 7.0, 1.0, 1.0],
    ]);
    let (counts, range) = propose(&POSITIONS, &scores, 100);
    assert_eq!(counts, [0, 1, 0, 1, 1, 0]);
    assert_eq!(range, Ok((0, 500)), "0 and 560 clamp to the swept span");
    let (_, narrow) = propose(&POSITIONS, &scores, 30);
    assert_eq!(narrow, Ok((70, 490)));
}

#[test]
fn start_end_search_rule_ignores_a_flat_background_cell() {
    let subject = vec![1.0, 1.0, 10.0, 1.0, 1.0, 1.0];
    // Its peak is 1.9 times its minimum, under the floor, and sits at a far position.
    let background = vec![3.0, 3.0, 3.0, 3.0, 5.7, 3.0];
    let scores = table(&[subject, background]);
    let (counts, range) = propose(&POSITIONS, &scores, 100);
    assert_eq!(counts, [0, 0, 1, 0, 0, 0]);
    assert_eq!(range, Ok((150, 350)));
}

#[test]
fn start_end_search_rule_names_a_subject_past_either_end() {
    let inside = vec![1.0, 1.0, 10.0, 1.0, 1.0, 1.0];
    let first = vec![10.0, 4.0, 1.0, 1.0, 1.0, 1.0];
    let last = vec![1.0, 1.0, 1.0, 1.0, 4.0, 10.0];
    let (_, range) = propose(&POSITIONS, &table(&[inside.clone(), first]), 100);
    assert_eq!(range, Err(NoRange::SubjectPastSpan { position_nm: 0 }));
    let (counts, range) = propose(&POSITIONS, &table(&[inside, last]), 100);
    assert_eq!(counts, [0, 0, 1, 0, 0, 0]);
    assert_eq!(range, Err(NoRange::SubjectPastSpan { position_nm: 500 }));
    assert_eq!(
        NoRange::SubjectPastSpan {
            position_nm: 2_100_000
        }
        .to_string(),
        "the subject extends past the span at 2.1 mm; widen the span"
    );
}

#[test]
fn start_end_search_rule_finds_no_subject_in_featureless_columns() {
    let zero = vec![0.0; 6];
    let flat = vec![2.0, 2.2, 2.9, 2.1, 2.0, 2.3];
    for columns in [vec![zero.clone()], vec![flat.clone()], vec![zero, flat]] {
        let (counts, range) = propose(&POSITIONS, &table(&columns), 100);
        assert_eq!(counts, [0; 6]);
        assert_eq!(range, Err(NoRange::NoSubject));
    }
    assert_eq!(
        NoRange::NoSubject.to_string(),
        "no subject found: no cell has a sharpness peak inside the span"
    );
}

#[test]
fn start_end_search_rule_needs_the_fall_on_both_sides() {
    // The minimum is on the left only: the right side stays within the floor.
    let one_sided = vec![1.0, 1.0, 10.0, 9.0, 8.0, 7.0];
    let (counts, range) = propose(&POSITIONS, &table(std::slice::from_ref(&one_sided)), 100);
    assert_eq!(counts, [0; 6]);
    assert_eq!(range, Err(NoRange::NoSubject));
    let subject = vec![1.0, 1.0, 1.0, 10.0, 1.0, 1.0];
    let (_, range) = propose(&POSITIONS, &table(&[one_sided, subject]), 100);
    assert_eq!(range, Ok((300, 500)));
}

#[test]
fn start_end_search_rule_keeps_the_direction_of_a_descending_sweep() {
    let positions = [500, 460, 400, 250, 100, 0];
    let scores = table(&[vec![1.0, 1.0, 10.0, 1.0, 1.0, 1.0]]);
    let (counts, range) = propose(&positions, &scores, 100);
    assert_eq!(counts, [0, 0, 1, 0, 0, 0]);
    assert_eq!(range, Ok((500, 300)));
    let (_, wide) = propose(&positions, &scores, 700);
    assert_eq!(wide, Ok((500, 0)), "both ends clamp to the swept span");
}

#[test]
fn start_end_search_rule_takes_the_first_maximum_of_a_tie() {
    let scores = table(&[vec![1.0, 10.0, 1.0, 10.0, 1.0, 1.0]]);
    let (counts, range) = propose(&POSITIONS, &scores, 10);
    assert_eq!(counts, [0, 1, 0, 0, 0, 0]);
    assert_eq!(range, Ok((90, 110)));
}

#[test]
#[should_panic(expected = "one score per cell in every row")]
fn start_end_search_rule_rejects_ragged_rows() {
    let _ = propose(&[0, 1, 2], &[vec![1.0, 2.0], vec![1.0], vec![1.0, 2.0]], 1);
}

#[test]
#[should_panic(expected = "one position per score row")]
fn start_end_search_rule_rejects_a_position_count_mismatch() {
    let _ = propose(&[0, 1], &[vec![1.0], vec![2.0], vec![1.0]], 1);
}

fn sweep_dir(dir: &TempDir) -> PathBuf {
    dir.path().join("sweep")
}

/// A simulator replaying the fixture frames from `FIRST`, `SPACING` apart.
fn simulator(dir: &TempDir, travel: (i64, i64), min_step_nm: Option<u64>) -> SimulatedRig {
    let frames = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames");
    let mut config = SimulatorConfig::new(frames, sweep_dir(dir));
    config.axis.travel_nm = Some(travel);
    config.axis.min_step_nm = min_step_nm;
    config.sweep_start_nm = FIRST;
    config.sweep_step_nm = NonZeroU64::new(SPACING as u64).unwrap();
    connect(config).expect("simulator connects")
}

fn rig_of(sim: &SimulatedRig) -> Rig {
    Rig {
        axis: sim.axis(),
        second_axis: None,
        trigger: sim.trigger(),
        frames: Some(sim.frame_source()),
    }
}

fn settings() -> Settings {
    Settings {
        settle: Duration::ZERO,
        prerun_nm: 0,
        post_shot: Duration::ZERO,
        frame_timeout: Duration::from_secs(5),
    }
}

fn sweep(dir: &TempDir, from: i64, to: i64, step: i64) -> Result<SearchReport, SearchError> {
    let sim = simulator(dir, (0, 10 * MM), None);
    let control = RunControl::new(sim.axis());
    run(
        &rig_of(&sim),
        from,
        to,
        step,
        &settings(),
        &sweep_dir(dir),
        &control,
        |_| {},
    )
}

/// Checks a sweep of the replayed subject from `FIRST - 3 * SPACING` to
/// `LAST + 3 * SPACING` at `step` against its measured range and subject cells.
fn assert_finds_the_replayed_subject(
    dir: &TempDir,
    report: &SearchReport,
    step: i64,
    (start, end): (i64, i64),
    counts: &[usize],
) {
    assert_eq!(report.range, Ok((start, end)), "step {step}");
    assert!(start <= FIRST + step && end >= LAST - step, "step {step}");
    if step == SPACING {
        assert!((start - FIRST).abs() <= step && (end - LAST).abs() <= step);
    }
    let seen: Vec<usize> = report.visits.iter().map(|v| v.subject_cells).collect();
    assert_eq!(seen, counts, "step {step}");
    for visit in &report.visits {
        assert!(visit.frame.starts_with(sweep_dir(dir)), "step {step}");
        if visit.position_nm < FIRST || visit.position_nm > LAST {
            assert_eq!(
                visit.subject_cells, 0,
                "step {step}: at {} nm",
                visit.position_nm
            );
        }
    }
    assert_eq!(
        report.visits[0].position_nm,
        FIRST - 3 * SPACING,
        "step {step}"
    );
}

#[test]
fn start_end_search_finds_the_replayed_subject() {
    // At the 1.5-spacing step the same check runs on the sweep of
    // `start_end_search_reports_each_scored_frame`.
    let dir = TempDir::new().unwrap();
    let report = sweep(&dir, FIRST - 3 * SPACING, LAST + 3 * SPACING, SPACING).expect("sweeps");
    // Proposed range and subject cells per visited position, as measured.
    assert_finds_the_replayed_subject(
        &dir,
        &report,
        SPACING,
        (1_700_000, 4_400_000),
        &[0, 0, 0, 4, 0, 30, 14, 2, 4, 4, 6, 0, 0, 0],
    );
}

fn frame_count(dir: &TempDir) -> usize {
    fs::read_dir(sweep_dir(dir))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "tif"))
        .count()
}

#[test]
fn start_end_search_refuses_a_span_outside_travel() {
    let dir = TempDir::new().unwrap();
    let sim = simulator(&dir, (0, 3 * MM), Some(100_000));
    let control = RunControl::new(sim.axis());
    let before = sim.axis().position().unwrap();
    let go = |from, to, step, rig: &Rig| {
        run(
            rig,
            from,
            to,
            step,
            &settings(),
            &sweep_dir(&dir),
            &control,
            |_| {},
        )
    };
    let err = go(0, 5 * MM, SPACING, &rig_of(&sim)).unwrap_err();
    assert!(
        matches!(
            err,
            SearchError::Sweep(SequenceError::Invalid(InvalidRun::TargetOutOfTravel {
                position_nm,
                ..
            })) if position_nm > 3 * MM
        ),
        "{err}"
    );
    let err = go(0, MM, 50_000, &rig_of(&sim)).unwrap_err();
    assert!(
        matches!(
            err,
            SearchError::Sweep(SequenceError::Invalid(InvalidRun::StepBelowMinimum {
                step_nm: 50_000,
                min_step_nm: 100_000
            }))
        ),
        "{err}"
    );
    let mut bare = rig_of(&sim);
    bare.frames = None;
    let err = go(0, MM, SPACING, &bare).unwrap_err();
    assert!(matches!(err, SearchError::NoFrameSource), "{err}");
    assert_eq!(
        sim.axis().position().unwrap(),
        before,
        "the axis never moved"
    );
    assert_eq!(frame_count(&dir), 0);
}

#[test]
fn start_end_search_reports_no_subject() {
    // Four sweep steps past the last replayed frame every frame is alike.
    let dir = TempDir::new().unwrap();
    let from = LAST + 4 * SPACING;
    let report = sweep(&dir, from, from + 4 * SPACING, SPACING).expect("sweeps");
    assert_eq!(report.range, Err(NoRange::NoSubject));
    assert_eq!(report.visits.len(), 5);
    assert!(report.visits.iter().all(|v| v.subject_cells == 0));

    // Starting on the first replayed frame, the subject continues below the span.
    let dir = TempDir::new().unwrap();
    let report = sweep(&dir, FIRST, LAST + 3 * SPACING, SPACING).expect("sweeps");
    assert_eq!(
        report.range,
        Err(NoRange::SubjectPastSpan { position_nm: FIRST })
    );
}

#[test]
fn start_end_search_refuses_a_folder_that_holds_a_sweep() {
    let dir = TempDir::new().unwrap();
    sweep(&dir, FIRST, FIRST + 2 * SPACING, SPACING).expect("sweeps");
    let err = sweep(&dir, FIRST, FIRST + 2 * SPACING, SPACING).unwrap_err();
    assert!(
        matches!(err, SearchError::Sweep(SequenceError::LogExists(_))),
        "{err}"
    );
}

#[test]
fn start_end_search_stops_on_panic() {
    let dir = TempDir::new().unwrap();
    let mut config = SimulatorConfig::new(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames"),
        sweep_dir(&dir),
    );
    config.axis.travel_nm = Some((0, 10 * MM));
    config.axis.speed_range_nm_per_s = Some((MM as u64, MM as u64));
    let sim = connect(config).expect("simulator connects");
    let control = RunControl::new(sim.axis());
    let began = Instant::now();
    thread::scope(|scope| {
        let handle = scope.spawn(|| {
            run(
                &rig_of(&sim),
                MM,
                5 * MM,
                SPACING,
                &settings(),
                &sweep_dir(&dir),
                &control,
                |_| {},
            )
        });
        thread::sleep(Duration::from_millis(50));
        control.stop().unwrap();
        let err = handle.join().unwrap().unwrap_err();
        assert!(
            matches!(
                err,
                SearchError::Sweep(SequenceError::Stopped { done: 0, .. })
            ),
            "{err}"
        );
    });
    assert!(
        began.elapsed() < Duration::from_secs(3),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(frame_count(&dir), 0, "nothing fired");
}

/// The coarse-step sweep of the replayed subject, with every event it emits;
/// `stop_at_first_score` stops the run from the first `Scored` event.
fn sweep_events(
    dir: &TempDir,
    stop_at_first_score: bool,
) -> (Result<SearchReport, SearchError>, Vec<Event>) {
    let sim = simulator(dir, (0, 10 * MM), None);
    let control = RunControl::new(sim.axis());
    let mut events = Vec::new();
    let result = run(
        &rig_of(&sim),
        FIRST - 3 * SPACING,
        LAST + 3 * SPACING,
        SPACING * 3 / 2,
        &settings(),
        &sweep_dir(dir),
        &control,
        |event| {
            if stop_at_first_score && matches!(event, Event::Scored { .. }) {
                let _ = control.stop();
            }
            events.push(event);
        },
    );
    (result, events)
}

#[test]
fn start_end_search_stops_during_scoring() {
    let dir = TempDir::new().unwrap();
    let (result, events) = sweep_events(&dir, true);
    let err = result.unwrap_err();
    assert!(
        matches!(err, SearchError::Sweep(SequenceError::Stopped { .. })),
        "{err}"
    );
    let scored = events
        .iter()
        .filter(|e| matches!(e, Event::Scored { .. }))
        .count();
    assert_eq!(scored, 1, "no frame is scored after the stop");
}

#[test]
fn start_end_search_reports_each_scored_frame() {
    let dir = TempDir::new().unwrap();
    let (result, events) = sweep_events(&dir, false);
    let report = result.expect("sweeps");
    // Proposed range and subject cells per visited position, as measured.
    assert_finds_the_replayed_subject(
        &dir,
        &report,
        SPACING * 3 / 2,
        (1_550_000, 4_250_000),
        &[0, 0, 4, 32, 14, 7, 7, 0, 0, 0],
    );
    let visits = report.visits.len();
    assert_eq!(visits, 10);
    let last_shot = events
        .iter()
        .rposition(|e| matches!(e, Event::Shot { .. }))
        .expect("the sweep shoots");
    let scored: Vec<(usize, usize)> = events[last_shot + 1..]
        .iter()
        .map(|e| match e {
            Event::Scored { done, total } => (*done, *total),
            other => panic!("after the last shot only scoring: {other:?}"),
        })
        .collect();
    assert_eq!(
        scored,
        (1..=visits).map(|k| (k, visits)).collect::<Vec<_>>()
    );
}
