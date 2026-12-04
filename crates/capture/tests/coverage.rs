// SPDX-License-Identifier: GPL-3.0-or-later
//! The focus-gap check over synthetic score tables and the fixture replay.

use std::path::PathBuf;

use focusforge_capture::coverage::{COVERAGE_FRACTION, FEATURELESS_CONTRAST, FocusGap, focus_gaps};
use focusforge_core::fuse::LiveDepthMap;
use focusforge_core::host;
use focusforge_core::io::open_frame_set;
use focusforge_core::params::{self, ParamValues};
use focusforge_core::registry;
use focusforge_core::tile::plan::DEFAULT_TILE_SIZE;
use focusforge_core::tile::{HostBudget, Rect};

fn cells(n: usize) -> Vec<Rect> {
    (0..n as u32)
        .map(|i| Rect {
            x: i * 64,
            y: 0,
            width: 64,
            height: 64,
        })
        .collect()
}

/// One cell's scores over `frames` frames: 0 everywhere but 10 at `at` and
/// `before`/`after` at its two neighbours.
fn profile(frames: usize, at: usize, before: f32, after: f32) -> Vec<f32> {
    let mut column = vec![0.0; frames];
    column[at] = 10.0;
    if at > 0 {
        column[at - 1] = before;
    }
    if at + 1 < frames {
        column[at + 1] = after;
    }
    column
}

/// Transposes per-cell columns into per-frame rows.
fn table(columns: &[Vec<f32>]) -> Vec<Vec<f32>> {
    (0..columns[0].len())
        .map(|f| columns.iter().map(|c| c[f]).collect())
        .collect()
}

fn frames_and_cells(gaps: &[FocusGap]) -> Vec<((usize, usize), Vec<u32>)> {
    gaps.iter()
        .map(|g| (g.frames, g.cells.iter().map(|c| c.x / 64).collect()))
        .collect()
}

#[test]
fn coverage_flags_only_the_missing_step() {
    // 3 cells x 5 frames: cells 0 and 2 miss the step before their peak.
    let columns = [
        profile(5, 2, 4.0, 1.0),
        profile(5, 3, 2.0, 8.0),
        profile(5, 2, 3.0, 2.0),
    ];
    let gaps = focus_gaps(&cells(3), &table(&columns), None);
    assert_eq!(frames_and_cells(&gaps), [((1, 2), vec![0, 2])]);
    assert!(
        (gaps[0].severity - 0.7).abs() < 1e-6,
        "{}",
        gaps[0].severity
    );

    // 7 cells x 9 frames: two pairs, a tie that picks the earlier
    // neighbour, one neighbour exactly at the fraction and some covered cells.
    assert_eq!(COVERAGE_FRACTION, 0.5);
    let columns = [
        profile(9, 1, 9.0, 3.0),
        profile(9, 6, 1.0, 2.0),
        profile(9, 4, 5.0, 0.0),
        profile(9, 3, 6.0, 0.0),
        profile(9, 5, 0.0, 0.0),
        profile(9, 7, 7.0, 8.0),
        profile(9, 2, 0.0, 4.9),
    ];
    let gaps = focus_gaps(&cells(7), &table(&columns), None);
    assert_eq!(
        frames_and_cells(&gaps),
        [((2, 3), vec![6]), ((4, 5), vec![4]), ((6, 7), vec![1]),]
    );
    assert_eq!(gaps[1].severity, 1.0);
    assert!((gaps[2].severity - 0.8).abs() < 1e-6);

    // Every peak has a neighbour above the fraction.
    let columns = [profile(5, 2, 6.0, 1.0), profile(5, 3, 2.0, 5.1)];
    assert!(focus_gaps(&cells(2), &table(&columns), None).is_empty());
}

#[test]
fn coverage_ignores_featureless_tiles() {
    assert_eq!(FEATURELESS_CONTRAST, 2.0);
    for scale in [1.0_f32, 1000.0] {
        let scaled = |v: [f32; 5]| v.map(|x| x * scale).to_vec();
        let columns = [
            vec![0.0; 5],
            vec![5.0 * scale; 5],
            // Peak 5.5 over a floor of 3: contrast under 2, neighbours would fail.
            scaled([3.0, 3.0, 5.5, 3.0, 3.0]),
            // The same shape with contrast over 2 is a gap.
            scaled([3.0, 3.0, 6.5, 3.0, 3.0]),
        ];
        let gaps = focus_gaps(&cells(4), &table(&columns), None);
        assert_eq!(
            frames_and_cells(&gaps),
            [((1, 2), vec![3])],
            "scale {scale}"
        );
    }
}

#[test]
fn coverage_ignores_peaks_at_stack_ends() {
    let columns = [
        vec![10.0, 0.0, 0.0, 0.0, 0.0],
        vec![0.0, 0.0, 0.0, 0.0, 10.0],
    ];
    assert!(focus_gaps(&cells(2), &table(&columns), None).is_empty());
}

#[test]
fn coverage_locates_gaps_by_position_or_index() {
    let columns = [profile(6, 2, 4.0, 1.0), profile(6, 4, 3.0, 1.0)];
    let scores = table(&columns);
    let positions = [0, 90_000, 180_000, 270_000, 3_420_000, 3_510_000];
    let by_index = focus_gaps(&cells(2), &scores, None);
    let by_position = focus_gaps(&cells(2), &scores, Some(&positions));
    assert_eq!(
        frames_and_cells(&by_index),
        [((1, 2), vec![0]), ((3, 4), vec![1])]
    );
    assert_eq!(frames_and_cells(&by_index), frames_and_cells(&by_position));
    assert!(by_index.iter().all(|g| g.positions_nm.is_none()));
    assert_eq!(by_position[0].positions_nm, Some((90_000, 180_000)));
    assert_eq!(by_position[1].positions_nm, Some((270_000, 3_420_000)));

    let json = serde_json::to_value(&by_index[0]).unwrap();
    assert_eq!(json["positions_nm"], serde_json::Value::Null);
    assert_eq!(json["frames"], serde_json::json!([1, 2]));
    assert_eq!(json["cells"][0]["width"], 64);
    assert!(
        by_index[0]
            .to_string()
            .starts_with("step too large between frame 1 and frame 2 (positions unknown): 1 cell,")
    );
    assert!(
        by_position[1]
            .to_string()
            .starts_with("step too large between frame 3 and frame 4 (rail 0.270 mm to 3.420 mm):")
    );
}

#[test]
fn coverage_report_with_too_few_frames() {
    for frames in 0..3 {
        let rows = vec![vec![1.0, 9.0]; frames];
        let positions = vec![0; frames];
        assert!(focus_gaps(&cells(2), &rows, None).is_empty());
        assert!(focus_gaps(&cells(2), &rows, Some(&positions)).is_empty());
    }
}

fn mantis_scores(frames: &[usize]) -> (Vec<Rect>, Vec<Vec<f32>>) {
    let budget = HostBudget::host_derived(&host::snapshot());
    let algorithm = registry::find_stack("depth-map").expect("depth-map is registered");
    let resolved = params::resolve_in(
        algorithm.params(),
        &ParamValues::new(),
        None,
        &host::snapshot(),
    )
    .expect("default settings resolve");
    let values = params::resolved_values(&resolved);
    let mut live: Option<LiveDepthMap> = None;
    let mut scores = Vec::new();
    for &i in frames {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../fixtures/mantis-512/frames/{i:02}.tif"));
        let opened = open_frame_set(std::slice::from_ref(&path), budget).expect("fixture opens");
        let (width, height) = opened.reader.dimensions();
        let live = live.get_or_insert_with(|| {
            LiveDepthMap::new(
                width,
                height,
                opened.reader.frame(0).samples_per_pixel,
                &values,
                DEFAULT_TILE_SIZE,
            )
            .expect("live stack")
        });
        scores.push(
            live.fold(opened.reader.as_ref(), 0)
                .expect("fold")
                .cell_scores,
        );
    }
    (live.expect("frames").cells().to_vec(), scores)
}

#[test]
fn coverage_flags_gap_at_dropped_fixture_frame() {
    let (cells, dropped) = mantis_scores(&[0, 1, 2, 3, 5, 6, 7]);
    let gaps = focus_gaps(&cells, &dropped, None);
    let widened = gaps
        .iter()
        .find(|g| g.frames == (3, 4))
        .expect("the step over the dropped frame is flagged");
    assert!(!widened.cells.is_empty());
    assert!(widened.cells.iter().all(|c| cells.contains(c)));
}
