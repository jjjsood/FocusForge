// SPDX-License-Identifier: GPL-3.0-only

//! The checkpoint dock panel: the view model in `checkpoints.rs` merged with
//! selection and materialization behind `AppController`.

use crate::common;
use focusforge_gui::Shell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{enter_editor, fused_tab, paint, record_events, scratch_controller, settle_all};
use focusforge_core::align::Registration;
use focusforge_core::io::{RawPrecision, Rect, TiffSpec, TiffStack, TiffWriter};
use focusforge_core::params::ParamValues;
use focusforge_core::project::{
    BrushMode, HeldCheckpoint, InMemoryCheckpoint, InMemoryKind, Metrics, Op, Point, Project,
    ProjectError, SealRequest, StrokeSource, append_ops_onto, render_checkpoint, seal_at_precision,
};
use focusforge_core::zmap::{ZMapInfo, ZMapWriter};
use focusforge_gui::bridge::Canvas;
use focusforge_gui::canvas::CanvasFeed;
use focusforge_gui::input_map::PointerKind;
use focusforge_gui::texts::{Text, TextKey, english, english_phrases};
use focusforge_gui::{
    AppController, AppWindow, OpenOutcome, ShellEvent, ShellMode, checkpoints, job,
};
use i_slint_backend_testing::ElementQuery;
use jiff::ToSpan;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use slint::{ComponentHandle, Model};

/// Writes a 47-checkpoint project spanning several local days to the repo's
/// own `.scratch/checkpoint-long-history/long.ffp`, for a manual scroll
/// check of the checkpoint list's four-row viewport. Not run by default:
/// `cargo test -p focusforge-gui --test it
/// checkpoint_panel::writes_a_long_history_project -- --ignored`.
#[test]
#[ignore = "writes .scratch/checkpoint-long-history/long.ffp for a manual scroll check"]
fn writes_a_long_history_project() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".scratch/checkpoint-long-history");
    fs::create_dir_all(&dir).expect("scratch dir must create");
    let project_path = dir.join("long.ffp");
    let _ = fs::remove_file(&project_path);
    write_history(&project_path, 47, 86_400 / 4);
}

/// A press on the drawn scrollbar thumb of a freshly installed window grabs
/// it instead of jumping the list: the list's fixed viewport height must
/// reach the controller at install, since a height that never changes never
/// fires a change handler.
#[test]
fn a_fresh_window_press_on_the_drawn_thumb_does_not_jump() {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));

    // Ten same-day rows: 500 px of content in the 200 px list, so the drawn
    // thumb spans [0, 80).
    let project_path = common::tree("checkpoint_panel_fresh_thumb").join("history.ffp");
    write_history(&project_path, 10, 60);
    let controller = Arc::new(Mutex::new(AppController::new()));
    common::open_and_settle(&mut controller.lock().unwrap(), &[project_path]);
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );

    focusforge_gui::bridge::push_projects(&app, &controller);
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    let mut c = controller.lock().unwrap();
    assert_eq!(c.checkpoints_panel().content_height, 500.0);
    c.checkpoints_scrollbar_pointer(PointerKind::Down, 40.0);
    assert_eq!(
        c.checkpoints_scroll_y(),
        0.0,
        "a press inside the drawn thumb must not move the list"
    );
    c.checkpoints_scrollbar_pointer(PointerKind::Up, 40.0);

    // The wheel stops with the last row at the list's bottom edge.
    c.scroll_checkpoints_panel(10_000.0);
    assert_eq!(c.checkpoints_scroll_y(), 300.0);
}

/// The `Checkpoints` list's scrollbar grabs the thumb without jumping,
/// centres it on a bare-track press, drags by content over viewport, clamps at
/// both ends and re-clamps on a resize that fits the content. A press on a
/// thumb that the wheel left mid-list does not move it, and a bare-track press
/// below it clamps at the list's end.
#[test]
fn checkpoints_list_scrollbar_press_jump_drag_and_clamp() {
    let project_path = common::tree("checkpoint_panel_scrollbar_pane").join("history.ffp");
    write_history(&project_path, 10, 60);
    let mut controller = AppController::new();
    common::open_and_settle(&mut controller, &[project_path]);
    controller.set_checkpoints_viewport_height(200.0);
    let content = controller.checkpoints_panel().content_height;
    common::assert_scrollbar_pane(
        &mut controller,
        &common::ScrollbarPane {
            press: AppController::checkpoints_scrollbar_pointer,
            drag: AppController::checkpoints_scrollbar_dragged,
            offset: AppController::checkpoints_scroll_y,
            resize: AppController::set_checkpoints_viewport_height,
            content,
            viewport: 200.0,
        },
        "Checkpoints list",
    );

    // A 500 px list in a 100 px viewport, scrolled to its midpoint: the thumb
    // is 20 px tall and spans [40, 60).
    controller.set_checkpoints_viewport_height(100.0);
    controller.scroll_checkpoints_panel(200.0 - controller.checkpoints_scroll_y());
    assert_eq!(controller.checkpoints_scroll_y(), 200.0);
    controller.checkpoints_scrollbar_pointer(PointerKind::Down, 50.0);
    assert_eq!(
        controller.checkpoints_scroll_y(),
        200.0,
        "a press on the thumb itself must not move the list"
    );
    controller.checkpoints_scrollbar_dragged(70.0);
    assert_eq!(controller.checkpoints_scroll_y(), 300.0);
    controller.checkpoints_scrollbar_pointer(PointerKind::Up, 70.0);

    controller.scroll_checkpoints_panel(200.0 - controller.checkpoints_scroll_y());
    controller.checkpoints_scrollbar_pointer(PointerKind::Down, 90.0);
    assert_eq!(
        controller.checkpoints_scroll_y(),
        400.0,
        "a bare-track press jumps, clamped to the list's end"
    );
}

/// Seals a one-checkpoint project at `project_path` over a 4x4 staged
/// composite and appends `count - 1` more, `step` seconds apart.
fn write_history(project_path: &Path, count: i64, step: i64) {
    let start = 1_756_468_800; // an arbitrary local noon
    let times: Vec<i64> = (0..count).map(|i| start + i * step).collect();
    write_chain(project_path, &times);
}

/// Seals a sourceless project at `project_path` over a 4x4 staged composite
/// at `times[0]`, then appends one op-bearing child per later time, each onto
/// the previous head.
fn write_chain(project_path: &Path, times: &[i64]) {
    let dir = project_path.parent().expect("project path has a parent");
    let composite = dir.join("composite.tif");
    let zmap = dir.join("zmap.tif");
    let full = Rect::new(0, 0, 4, 4);
    let mut writer = TiffWriter::create(
        &composite,
        TiffSpec {
            width: 4,
            height: 4,
            samples_per_pixel: 3,
            description: Some("staged".to_string()),
        },
    )
    .expect("composite must stage");
    writer
        .write_tile(full, &[0u16; 4 * 4 * 3])
        .expect("composite tile must write");
    writer.finish().expect("composite must finish");
    let mut map =
        ZMapWriter::create(&zmap, ZMapInfo::new(4, 4, 1).unwrap()).expect("zmap must stage");
    map.write_tile(full, &[0u16; 4 * 4])
        .expect("zmap tile must write");
    map.finish().expect("zmap must finish");

    seal_at_precision(
        SealRequest {
            project_path,
            staged_composite: &composite,
            staged_zmap: &zmap,
            sources: &[],
            algorithm: "laplacian-pyramid",
            params: &ParamValues::new(),
            align: None,
            registration: Registration::default(),
            composite_description: "staged".to_string(),
            label: None,
            metrics: Metrics::default(),
        },
        times[0],
        RawPrecision::default(),
    )
    .expect("root checkpoint must seal");

    for (i, &at) in times.iter().enumerate().skip(1) {
        let op = Op::frame_stroke(0, vec![Point { x: 1, y: 1 }], 0.5, 0.0);
        append_ops_onto(project_path, None, vec![op], None, at)
            .unwrap_or_else(|err| panic!("checkpoint {i} must append: {err}"));
    }
}

// ---------------------------------------------------------------------
// Rows, order and count.
// ---------------------------------------------------------------------

/// The saved rows are `History::all()`'s ids in its order over a branched
/// history -- two children of the root and a grandchild, all three at one
/// `created_at`, so both the depth and the id tie-break decide -- the tab's
/// count equals the row count, and a held checkpoint merges by time, held
/// rows newest first on a tie.
#[test]
fn rows_match_the_core_listing() {
    // `build_edited`'s root at t0 and its child at t0 + 60; a grandchild and
    // a second child of the root join at t0 + 60. Each paints a different
    // pixel: a child's id derives from its parent, map and time.
    let edited = build_edited("checkpoint_panel_rows");
    let project_path = edited.project.clone();
    let t0 = 1_756_468_800;
    for (parent, x) in [(&edited.edited, 4), (&edited.root, 0)] {
        let op = Op::frame_stroke(2, vec![Point { x, y: 0 }], 0.5, 0.0);
        append_ops_onto(&project_path, Some(parent), vec![op], None, t0 + 60).unwrap();
    }

    let mut controller = AppController::new();
    common::open_and_settle(&mut controller, std::slice::from_ref(&project_path));
    let panel = controller.checkpoints_panel();
    let project = Project::open(&project_path).unwrap();
    let saved = project.history().all();
    let listing: Vec<String> = saved.iter().map(|c| c.id.clone()).collect();
    assert_eq!(listing.len(), 4);
    assert_eq!(row_ids(&panel), listing, "rows must follow History::all()");
    assert_eq!(controller.checkpoint_count(), Some(panel.row_count));
    assert_eq!(panel.row_count, 4);

    // A held checkpoint at the newest saved time sorts first; one between
    // the root and its children sorts between them.
    let today = checkpoints::today();
    let tied = checkpoints::build_model(&saved, &[held_at(t0 + 60)], &[], today, None, 0.0);
    assert_eq!(
        row_ids(&tied)[0],
        "held:0",
        "a held row goes first on a tie"
    );
    let two = [held_at(t0 + 60), held_at(t0 + 60)];
    let ids = row_ids(&checkpoints::build_model(
        &saved,
        &two,
        &[],
        today,
        None,
        0.0,
    ));
    assert_eq!(
        ids[..2],
        ["held:1", "held:0"],
        "the newer held row is first"
    );
    assert_eq!(ids[2..], listing, "saved rows keep History::all()'s order");
    let between = checkpoints::build_model(&saved, &[held_at(t0 + 30)], &[], today, None, 0.0);
    let ids = row_ids(&between);
    assert_eq!(ids[..3], listing[..3]);
    assert_eq!(ids[3], "held:0");
    assert_eq!(ids[4], listing[3]);
}

fn row_ids(model: &checkpoints::CheckpointsModel) -> Vec<String> {
    model
        .entries
        .iter()
        .filter_map(|entry| entry.id.clone())
        .collect()
}

fn held_at(created_at: i64) -> InMemoryCheckpoint {
    let held = HeldCheckpoint {
        composite: PathBuf::from("composite.tif"),
        zmap: PathBuf::from("zmap.tif"),
        width: 4,
        height: 4,
        sources: Vec::new(),
        algorithm: "laplacian-pyramid".to_string(),
        params: ParamValues::new(),
        align: None,
        registration: Registration::default(),
        composite_description: String::new(),
        metrics: Metrics::default(),
        created_at,
        raw_precision: Default::default(),
        compressed_composite: None,
    };
    InMemoryCheckpoint {
        kind: InMemoryKind::Fused(held),
        parent: None,
    }
}

// ---------------------------------------------------------------------
// Selection and materialize.
// ---------------------------------------------------------------------

const MW: u32 = 5;
const MH: u32 = 3;
const FRAMES: usize = 3;

/// A 5 x 3 project over three real source frames: a fused root and one
/// op-bearing child, the head.
struct Edited {
    project: PathBuf,
    sources: Vec<PathBuf>,
    root: String,
    edited: String,
}

const FULL: Rect = Rect::new(0, 0, MW, MH);

fn write_rgb(path: &Path, samples: &[u16]) {
    let mut writer = TiffWriter::create(
        path,
        TiffSpec {
            width: MW,
            height: MH,
            samples_per_pixel: 3,
            description: Some("staged".to_string()),
        },
    )
    .unwrap();
    writer.write_tile(FULL, samples).unwrap();
    writer.finish().unwrap();
}

fn frame_samples(seed: usize) -> Vec<u16> {
    (0..(MW * MH * 3) as usize)
        .map(|j| ((j * 131 + seed * 977) % 65_535) as u16)
        .collect()
}

fn build_edited(name: &str) -> Edited {
    let dir = common::tree(name);
    let sources: Vec<PathBuf> = (0..FRAMES)
        .map(|i| {
            let path = dir.join(format!("frame-{i:02}.tif"));
            write_rgb(&path, &frame_samples(i));
            path
        })
        .collect();
    let composite = dir.join("composite.tif");
    write_rgb(&composite, &vec![9000; (MW * MH * 3) as usize]);
    let zmap = dir.join("zmap.tif");
    let indices: Vec<u16> = (0..(MW * MH) as usize)
        .map(|i| (i % FRAMES) as u16)
        .collect();
    let mut map = ZMapWriter::create(&zmap, ZMapInfo::new(MW, MH, FRAMES as u32).unwrap()).unwrap();
    map.write_tile(FULL, &indices).unwrap();
    map.finish().unwrap();

    let project = dir.join("edited.ffp");
    let t0 = 1_756_468_800;
    let root = seal_at_precision(
        SealRequest {
            project_path: &project,
            staged_composite: &composite,
            staged_zmap: &zmap,
            sources: &sources,
            algorithm: "laplacian-pyramid",
            params: &ParamValues::new(),
            align: None,
            registration: Registration::default(),
            composite_description: "staged".to_string(),
            label: None,
            metrics: Metrics::default(),
        },
        t0,
        RawPrecision::default(),
    )
    .unwrap()
    .checkpoint;
    let edited = append_ops_onto(
        &project,
        Some(&root),
        vec![Op::frame_stroke(1, vec![Point { x: 2, y: 1 }], 1.5, 0.0)],
        None,
        t0 + 60,
    )
    .unwrap()
    .checkpoint;
    Edited {
        project,
        sources,
        root,
        edited,
    }
}

/// `render_checkpoint`'s own output for `id`, as samples.
fn rendered(project: &Path, id: &str, out: &Path) -> Vec<u16> {
    let mut project = Project::open(project).unwrap();
    render_checkpoint(&mut project, id, out, None, None).unwrap();
    samples(out)
}

fn samples(path: &Path) -> Vec<u16> {
    let stack = TiffStack::open_files(&[path.to_path_buf()]).unwrap();
    let (width, height) = stack.dimensions();
    stack
        .read_tile(0, Rect::new(0, 0, width, height))
        .unwrap()
        .samples
}

fn row_index(controller: &AppController, id: &str) -> usize {
    controller
        .checkpoints_panel()
        .entries
        .iter()
        .position(|entry| entry.id.as_deref() == Some(id))
        .unwrap_or_else(|| panic!("no row for {id}"))
}

fn selected_rows(controller: &AppController) -> Vec<usize> {
    controller
        .checkpoints_panel()
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.selected)
        .map(|(i, _)| i)
        .collect()
}

/// The composite the next feed loads, settling the saved-row render the
/// feed answers `Keep` or `Clear` for first.
fn loaded_composite(controller: &mut AppController, loaded: Option<usize>) -> PathBuf {
    let start = Instant::now();
    loop {
        match controller.canvas_feed(loaded) {
            CanvasFeed::Load { composite, .. } => return composite,
            other if start.elapsed() > Duration::from_secs(60) => {
                panic!("expected planes to load, got {other:?}")
            }
            _ => {
                controller.settle_checkpoint_render();
                controller.settle_edit_session();
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

/// Waits out the render, then the session it may start opening.
fn wait_for_render(controller: &mut AppController) {
    let start = Instant::now();
    while !controller.settle_checkpoint_render() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the checkpoint render did not settle"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    common::settle_session(controller);
}

#[test]
fn selecting_a_row_materializes_and_marks_it() {
    let project = build_edited("checkpoint_panel_select");
    let out = common::tree("checkpoint_panel_select_expected");
    let expected_root = rendered(&project.project, &project.root, &out.join("root.tif"));
    let expected_edited = rendered(&project.project, &project.edited, &out.join("edited.tif"));
    assert_ne!(expected_root, expected_edited);

    let mut controller = scratch_controller("checkpoint_panel_select");
    common::open_and_settle(&mut controller, std::slice::from_ref(&project.project));
    let root_row = row_index(&controller, &project.root);
    let edited_row = row_index(&controller, &project.edited);

    // A fused row loads at once.
    controller.select_checkpoint_row(root_row);
    assert_eq!(selected_rows(&controller), vec![root_row]);
    let composite = loaded_composite(&mut controller, None);
    assert_eq!(samples(&composite), expected_root);

    // An op-bearing row answers before its render settles, keeping the
    // previous image, then loads the render.
    controller.select_checkpoint_row(edited_row);
    assert_eq!(selected_rows(&controller), vec![edited_row]);
    assert!(matches!(controller.canvas_feed(Some(0)), CanvasFeed::Keep));
    wait_for_render(&mut controller);
    let composite = loaded_composite(&mut controller, Some(0));
    assert_eq!(samples(&composite), expected_edited);

    // A changed source: the op-bearing row, cached since its render, refuses
    // at once, naming that frame.
    write_rgb(&project.sources[1], &frame_samples(7));
    controller.select_checkpoint_row(root_row);
    loaded_composite(&mut controller, Some(0));
    controller.select_checkpoint_row(edited_row);
    assert!(matches!(controller.canvas_feed(Some(0)), CanvasFeed::Clear));
    assert!(
        controller.settle_checkpoint_render(),
        "no render was started"
    );
    assert!(controller.materialize_active_tab_planes().is_none());
    let lines = controller.composite_message_lines();
    assert_eq!(
        lines,
        vec![
            Text::new(TextKey::PaneCheckpointSourcesUnavailable),
            Text::plain("changed: frame-01.tif"),
        ]
    );
    assert!(
        lines
            .iter()
            .flat_map(|line| &line.values)
            .all(|value| !value.contains(&project.edited))
    );
    assert_eq!(selected_rows(&controller), vec![edited_row]);

    // A fused row renders with every source gone.
    for source in &project.sources {
        fs::remove_file(source).unwrap();
    }
    controller.select_checkpoint_row(root_row);
    let composite = loaded_composite(&mut controller, Some(0));
    assert_eq!(samples(&composite), expected_root);
    assert!(controller.composite_message_lines().is_empty());
}

// ---------------------------------------------------------------------
// Creating and restoring checkpoints.
// ---------------------------------------------------------------------

/// A stroke painting `source_id` at `(x, y)`; the map is 5 x 3 with source
/// `(y * 5 + x) % 3` at each pixel.
fn stroke(x: i32, y: i32, source_id: u16) -> Op {
    Op::frame_stroke(source_id, vec![Point { x, y }], 0.5, 0.0)
}

/// Every op the live image shows over its base, oldest first.
fn live_stack(controller: &AppController) -> Vec<Op> {
    controller.edit_session().unwrap().stack_ops()
}

fn live_ops(controller: &AppController) -> usize {
    controller.edit_session().map_or(0, |s| s.op_count())
}

fn current_row(controller: &AppController) -> Option<String> {
    controller
        .checkpoints_panel()
        .entries
        .iter()
        .find(|entry| entry.selected)
        .and_then(|entry| entry.id.clone())
}

/// Selects row `id`, then waits out the render an editor-mode restore of a
/// saved row starts and the session that opens after it.
fn click(controller: &mut AppController, id: &str) {
    let row = row_index(controller, id);
    controller.select_checkpoint_row(row);
    common::settle_render(controller);
    common::settle_session(controller);
}

fn saved_ids(project: &Path) -> Vec<String> {
    Project::open(project)
        .unwrap()
        .history()
        .all()
        .iter()
        .map(|checkpoint| checkpoint.id.clone())
        .collect()
}

fn parent_of(project: &Path, id: &str) -> Option<String> {
    Project::open(project)
        .unwrap()
        .history()
        .get(id)
        .unwrap()
        .parent
        .clone()
}

/// The one saved id of `project` that is not in `known`.
fn added_id(project: &Path, known: &[&str]) -> String {
    let added: Vec<String> = saved_ids(project)
        .into_iter()
        .filter(|id| !known.contains(&id.as_str()))
        .collect();
    assert_eq!(added.len(), 1, "exactly one checkpoint is new");
    added.into_iter().next().unwrap()
}

/// `build_edited`'s project opened with its head current and the editor on
/// it, the canvas already loaded.
fn editor_on_head(name: &str) -> (Edited, AppController) {
    let project = build_edited(name);
    let mut controller = scratch_controller(name);
    common::open_and_settle(&mut controller, std::slice::from_ref(&project.project));
    enter_editor(&mut controller);
    loaded_composite(&mut controller, None);
    (project, controller)
}

/// Two `Save checkpoint` presses inside one second list the second one
/// first, selected and the only fresh row.
#[test]
fn two_checkpoints_in_one_second_list_newest_first() {
    let (_project, mut controller) = editor_on_head("checkpoint_panel_same_second");
    paint(&mut controller, stroke(1, 1, 0));
    assert!(controller.save_checkpoint());
    paint(&mut controller, stroke(3, 1, 1));
    assert!(controller.save_checkpoint());

    let panel = controller.checkpoints_panel();
    let top = panel.entries.iter().position(|e| e.id.is_some()).unwrap();
    assert_eq!(row_ids(&panel)[..2], ["held:1", "held:0"]);
    assert_eq!(selected_rows(&controller), vec![top]);
    assert_eq!(only_fresh(&controller).0, "held:1");
}

/// Saving a checkpoint keeps live's image, makes the new row the origin and
/// parents it on the origin, whichever kind of row that is; the `.ffp` is
/// untouched until the project is saved.
#[test]
fn manual_checkpoint_is_a_child_of_the_origin() {
    let mut empty = AppController::new();
    assert!(!empty.brush_toolbar_view().can_save_checkpoint);
    assert!(!empty.save_checkpoint(), "no tab to snapshot");

    // A tab that has not entered the editor has no session to keep.
    let stacking_project = build_edited("checkpoint_panel_manual_stacking");
    let mut stacking = scratch_controller("checkpoint_panel_manual_stacking");
    common::open_and_settle(&mut stacking, &[stacking_project.project]);
    assert!(stacking.edit_session().is_none());
    assert!(!stacking.brush_toolbar_view().can_save_checkpoint);
    assert!(!stacking.save_checkpoint());

    let (project, mut controller) = editor_on_head("checkpoint_panel_manual");
    assert!(!controller.brush_toolbar_view().can_save_checkpoint);
    let rows = controller.checkpoints_panel();
    assert!(!controller.save_checkpoint(), "no ops, nothing to keep");
    assert_eq!(controller.checkpoints_panel(), rows);

    paint(&mut controller, stroke(1, 1, 0));
    paint(&mut controller, stroke(3, 1, 1));
    assert!(controller.brush_toolbar_view().can_save_checkpoint);
    controller.undo();
    controller.undo();
    assert_eq!(live_ops(&controller), 0);
    assert!(
        !controller.brush_toolbar_view().can_save_checkpoint,
        "undone back to zero ops, nothing to keep"
    );
    assert!(!controller.save_checkpoint());
    controller.redo();
    assert!(controller.brush_toolbar_view().can_save_checkpoint);
    controller.redo();
    assert_eq!(live_ops(&controller), 2);
    let live = live_stack(&controller);
    let bytes = fs::read(&project.project).unwrap();
    let before = row_ids(&controller.checkpoints_panel());

    assert!(controller.save_checkpoint());
    let panel = controller.checkpoints_panel();
    let top = panel.entries.iter().position(|e| e.id.is_some()).unwrap();
    assert_eq!(panel.entries[top].id.as_deref(), Some("held:0"));
    assert_eq!(selected_rows(&controller), vec![top]);
    assert_eq!(
        row_ids(&panel)[1..],
        before,
        "every earlier row keeps its place"
    );
    assert_eq!(live_ops(&controller), 0);
    assert!(!controller.edit_session().unwrap().can_undo());
    assert_eq!(live_stack(&controller), live);
    assert!(!controller.brush_toolbar_view().can_save_checkpoint);
    assert!(
        controller.save_enabled(),
        "an in-memory checkpoint is unsaved"
    );
    assert!(matches!(controller.canvas_feed(Some(0)), CanvasFeed::Keep));
    assert_eq!(
        fs::read(&project.project).unwrap(),
        bytes,
        "nothing written"
    );

    // A second one parents on the first, which is only in memory.
    paint(&mut controller, stroke(4, 2, 1));
    assert!(controller.save_checkpoint());
    assert_eq!(current_row(&controller).as_deref(), Some("held:1"));

    assert!(controller.save_active_project(|_| None));
    let ids = saved_ids(&project.project);
    assert_eq!(ids.len(), 4);
    let first = ids
        .iter()
        .find(|id| parent_of(&project.project, id).as_deref() == Some(project.edited.as_str()))
        .expect("one checkpoint under the head")
        .clone();
    let second = ids
        .iter()
        .find(|id| parent_of(&project.project, id).as_deref() == Some(first.as_str()))
        .expect("one checkpoint under the first")
        .clone();
    assert_eq!(current_row(&controller), Some(second.clone()));

    // From an older row the parent is that row.
    click(&mut controller, &project.root);
    paint(&mut controller, stroke(2, 0, 1));
    assert!(controller.save_checkpoint());
    assert!(controller.save_active_project(|_| None));
    let third = added_id(
        &project.project,
        &[&project.root, &project.edited, &first, &second],
    );
    assert_eq!(
        parent_of(&project.project, &third).as_deref(),
        Some(project.root.as_str())
    );
}

#[test]
fn restoring_an_older_checkpoint_then_creating_one_branches_from_it() {
    let (project, mut controller) = editor_on_head("checkpoint_panel_branch");
    click(&mut controller, &project.root);
    assert_eq!(live_ops(&controller), 0);
    paint(&mut controller, stroke(2, 0, 1));
    assert!(controller.save_checkpoint());
    assert!(controller.save_active_project(|_| None));

    let reopened = Project::open(&project.project).unwrap();
    let branch = added_id(&project.project, &[&project.root, &project.edited]);
    assert_eq!(
        reopened.history().get(&branch).unwrap().parent.as_deref(),
        Some(project.root.as_str())
    );
    let ids = saved_ids(&project.project);
    assert!(ids.contains(&project.root) && ids.contains(&project.edited));
    assert_eq!(
        reopened
            .history()
            .get(&project.edited)
            .unwrap()
            .parent
            .as_deref(),
        Some(project.root.as_str()),
        "the head keeps its own parent"
    );

    let mut again = scratch_controller("checkpoint_panel_branch_reopened");
    common::open_and_settle(&mut again, std::slice::from_ref(&project.project));
    let panel = again.checkpoints_panel();
    assert_eq!(row_ids(&panel), ids, "time-ordered rows, no branch drawn");
    assert!(
        panel
            .entries
            .iter()
            .all(|entry| entry.separator_label.is_some() || entry.id.is_some())
    );
}

#[test]
fn restore_asks_only_when_live_is_modified() {
    let (project, mut controller) = editor_on_head("checkpoint_panel_restore_asks");

    // Nothing to lose: the click restores at once.
    click(&mut controller, &project.root);
    assert!(controller.pending_restore_copy().is_none());
    assert_eq!(
        current_row(&controller).as_deref(),
        Some(project.root.as_str())
    );
    assert_eq!(live_ops(&controller), 0);

    // One op: the singular body, nothing dropped until it is answered.
    paint(&mut controller, stroke(1, 1, 0));
    click(&mut controller, &project.edited);
    let copy = controller.pending_restore_copy().expect("the dialog is up");
    let target = controller
        .checkpoints_panel()
        .entries
        .into_iter()
        .find(|entry| entry.id.as_deref() == Some(project.edited.as_str()))
        .unwrap();
    assert_eq!(english(&copy.title), "Save this state first?");
    assert_eq!(
        english(&copy.worded_context(english)),
        format!(
            "Restoring {} · {}",
            english(&target.algorithm),
            target.time_text
        )
    );
    assert_eq!(
        english_phrases(&copy.body),
        "1 brush stroke since the last checkpoint is not saved."
    );
    assert_eq!(english(&copy.secondary_label), "Save first, then restore");
    assert_eq!(english(&copy.confirm_label), "Discard and restore");
    assert_eq!(
        current_row(&controller).as_deref(),
        Some(project.root.as_str())
    );
    assert_eq!(live_ops(&controller), 1);

    // A second click while it is pending changes nothing.
    click(&mut controller, &project.root);
    click(&mut controller, &project.edited);
    assert_eq!(
        controller.pending_restore_copy().unwrap().context,
        copy.context
    );
    assert_eq!(live_ops(&controller), 1);

    // Cancel keeps row, origin and ops.
    controller.close_guard_cancelled();
    assert!(controller.pending_restore_copy().is_none());
    assert_eq!(
        current_row(&controller).as_deref(),
        Some(project.root.as_str())
    );
    assert_eq!(live_ops(&controller), 1);

    // Three ops: the plural body with its digit.
    paint(&mut controller, stroke(2, 1, 0));
    paint(&mut controller, stroke(3, 1, 1));
    click(&mut controller, &project.edited);
    let copy = controller.pending_restore_copy().unwrap();
    assert_eq!(
        english_phrases(&copy.body),
        "3 brush strokes since the last checkpoint are not saved."
    );

    // Discard and restore.
    controller.close_guard_confirmed();
    assert!(controller.pending_restore_copy().is_none());
    assert_eq!(
        current_row(&controller).as_deref(),
        Some(project.edited.as_str())
    );
    wait_for_render(&mut controller);
    assert_eq!(live_ops(&controller), 0);
    assert_eq!(saved_ids(&project.project).len(), 2, "nothing was kept");

    // Save first, then restore: one checkpoint under the old origin.
    paint(&mut controller, stroke(1, 1, 0));
    click(&mut controller, &project.root);
    assert!(!controller.close_guard_secondary_pressed(|_| None));
    assert!(controller.notifications().is_empty(), "no toast");
    assert_eq!(controller.checkpoints_panel().row_count, 3);
    assert_eq!(
        current_row(&controller).as_deref(),
        Some(project.root.as_str())
    );
    assert_eq!(live_ops(&controller), 0);
    assert!(controller.save_active_project(|_| None));
    let kept = added_id(&project.project, &[&project.root, &project.edited]);
    assert_eq!(
        parent_of(&project.project, &kept).as_deref(),
        Some(project.edited.as_str())
    );
}

#[test]
fn a_row_click_in_stacking_mode_asks_with_unsaved_ops() {
    let (project, mut controller) = editor_on_head("checkpoint_panel_stacking_click");
    paint(&mut controller, stroke(1, 1, 0));
    paint(&mut controller, stroke(3, 1, 1));
    assert!(controller.set_mode(ShellMode::Stacking));

    click(&mut controller, &project.root);
    let copy = controller
        .pending_restore_copy()
        .expect("asks in Stacking mode too");
    assert!(english_phrases(&copy.body).starts_with("2 brush strokes since"));
    assert_eq!(
        current_row(&controller).as_deref(),
        Some(project.edited.as_str())
    );
    assert_eq!(live_ops(&controller), 2);

    controller.close_guard_confirmed();
    assert_eq!(
        current_row(&controller).as_deref(),
        Some(project.root.as_str())
    );
    assert_eq!(live_ops(&controller), 0);

    // The filled answer, from the head again.
    click(&mut controller, &project.edited);
    enter_editor(&mut controller);
    paint(&mut controller, stroke(1, 1, 0));
    paint(&mut controller, stroke(3, 1, 1));
    assert!(controller.set_mode(ShellMode::Stacking));
    click(&mut controller, &project.root);
    assert!(controller.pending_restore_copy().is_some());
    assert!(!controller.close_guard_secondary_pressed(|_| None));
    assert_eq!(
        current_row(&controller).as_deref(),
        Some(project.root.as_str())
    );
    assert!(controller.save_active_project(|_| None));
    let kept = added_id(&project.project, &[&project.root, &project.edited]);
    assert_eq!(
        parent_of(&project.project, &kept).as_deref(),
        Some(project.edited.as_str())
    );
}

/// A restored in-memory stroke checkpoint shows exactly the image it had when
/// it was created: its base's planes with its strokes laid over them and
/// nothing left to undo, in either mode and through two levels of them.
#[test]
fn restoring_an_unsaved_stroke_checkpoint_shows_its_image() {
    let (project, mut controller) = editor_on_head("checkpoint_panel_restore_strokes");
    let out = common::tree("checkpoint_panel_restore_strokes_expected");
    let head_image = rendered(&project.project, &project.edited, &out.join("head.tif"));

    paint(&mut controller, stroke(1, 1, 0));
    paint(&mut controller, stroke(3, 1, 1));
    let x_ops = live_stack(&controller);
    assert!(controller.save_checkpoint());
    paint(&mut controller, stroke(4, 2, 1));
    let y_ops = live_stack(&controller);
    assert_ne!(x_ops, y_ops);
    assert!(controller.save_checkpoint());
    let (x, y) = ("held:0", "held:1");

    // Stacking mode: restore the head first (silent), then X.
    click(&mut controller, &project.edited);
    wait_for_render(&mut controller);
    assert_ne!(live_stack(&controller), x_ops);
    assert!(controller.set_mode(ShellMode::Stacking));
    click(&mut controller, x);
    wait_for_render(&mut controller);
    let session = controller
        .edit_session()
        .expect("an op row opens its session");
    assert_eq!(session.stack_ops(), x_ops);
    assert_eq!(session.op_count(), 0);
    assert!(!session.can_undo() && !session.can_redo());
    let composite = loaded_composite(&mut controller, None);
    assert_eq!(samples(&composite), head_image, "the base's planes load");
    assert_eq!(current_row(&controller).as_deref(), Some(x));

    // Entering the editor keeps the restored op list.
    enter_editor(&mut controller);
    assert_eq!(live_stack(&controller), x_ops);
    assert_eq!(live_ops(&controller), 0);

    // Two levels: Y over X over the head.
    click(&mut controller, y);
    wait_for_render(&mut controller);
    assert_eq!(live_stack(&controller), y_ops);
    assert_eq!(live_ops(&controller), 0);
    assert!(!controller.edit_session().unwrap().can_undo());
}

/// Restores `target` from Stacking mode, then enters the editor, and checks
/// live holds exactly `expected` with nothing to undo in both.
fn assert_restores_to(controller: &mut AppController, target: &str, expected: &[Op]) {
    assert!(controller.set_mode(ShellMode::Stacking));
    click(controller, target);
    wait_for_render(controller);
    let session = controller
        .edit_session()
        .expect("an op row opens its session");
    assert_eq!(session.stack_ops(), expected);
    assert_eq!(session.op_count(), 0);
    assert!(!session.can_undo() && !session.can_redo());
    enter_editor(controller);
    assert_eq!(live_stack(controller), expected);
    assert_eq!(live_ops(controller), 0);
}

/// A stroke checkpoint taken over a saved fused root, which carries no ops of
/// its own, restores to that root's map with its strokes laid over it.
#[test]
fn restoring_an_unsaved_stroke_checkpoint_over_a_saved_fused_base() {
    let (project, mut controller) = editor_on_head("checkpoint_panel_restore_over_root");
    click(&mut controller, &project.root);
    assert_eq!(live_ops(&controller), 0);
    let root_ops = live_stack(&controller);
    paint(&mut controller, stroke(1, 1, 0));
    paint(&mut controller, stroke(3, 1, 1));
    let expected = live_stack(&controller);
    assert_ne!(expected, root_ops);
    assert!(controller.save_checkpoint());

    click(&mut controller, &project.edited);
    wait_for_render(&mut controller);
    assert_ne!(live_stack(&controller), expected);
    assert_restores_to(&mut controller, "held:0", &expected);
}

/// The same over a fused checkpoint that exists only in memory: a fuse run on
/// the fixture frames, two stroke levels above it.
#[test]
fn restoring_an_unsaved_stroke_checkpoint_over_an_in_memory_fused_base() {
    let name = "checkpoint_panel_restore_over_fused";
    let frames = common::tree(&format!("{name}_frames"));
    for i in 0..3 {
        fs::copy(
            common::fixture_frame("mantis-64", i),
            frames.join(format!("{i:02}.tif")),
        )
        .expect("fixture frame must copy");
    }
    let mut controller = scratch_controller(name);
    common::open_and_settle(&mut controller, &[frames]);
    controller.set_align_algorithm("dummy-align");
    assert!(controller.start_fuse());
    while common::wait_for_settle(&mut controller, Duration::from_secs(60)).is_some() {}
    assert_eq!(controller.checkpoint_count(), Some(1), "the fuse commits");
    enter_editor(&mut controller);
    let base = live_stack(&controller);

    paint(&mut controller, stroke(10, 10, 1));
    paint(&mut controller, stroke(20, 12, 2));
    let x_ops = live_stack(&controller);
    assert_ne!(x_ops, base);
    assert!(controller.save_checkpoint());
    paint(&mut controller, stroke(30, 30, 1));
    let y_ops = live_stack(&controller);
    assert_ne!(y_ops, x_ops);
    assert!(controller.save_checkpoint());

    click(&mut controller, "held:0");
    assert_eq!(live_stack(&controller), base);
    assert_restores_to(&mut controller, "held:1", &x_ops);
    assert_restores_to(&mut controller, "held:2", &y_ops);
}

/// The canvas and the session follow the row live stands on, not the
/// highlighted one: a create moves the highlight to a row with no planes of
/// its own, and a stroke row's image is its base's.
#[test]
fn live_keeps_its_own_planes_when_the_highlight_moves() {
    let (project, mut controller) = editor_on_head("checkpoint_panel_live_planes");
    let second = build_edited("checkpoint_panel_live_planes_other");
    common::open_and_settle(&mut controller, std::slice::from_ref(&second.project));
    controller.select_project(0);
    let out = common::tree("checkpoint_panel_live_planes_expected");
    let head_image = rendered(&project.project, &project.edited, &out.join("head.tif"));
    let root_image = rendered(&project.project, &project.root, &out.join("root.tif"));
    assert_ne!(head_image, root_image);
    loaded_composite(&mut controller, None);

    paint(&mut controller, stroke(1, 1, 0));
    paint(&mut controller, stroke(3, 1, 1));
    let live = live_stack(&controller);
    assert!(controller.save_checkpoint());
    assert_eq!(current_row(&controller).as_deref(), Some("held:0"));
    let composite = loaded_composite(&mut controller, None);
    assert_eq!(samples(&composite), head_image, "live's planes, not Clear");
    assert_eq!(live_stack(&controller), live);

    controller.select_project(1);
    controller.select_project(0);
    let composite = loaded_composite(&mut controller, None);
    assert_eq!(samples(&composite), head_image, "after a tab round trip");
    assert_eq!(live_stack(&controller), live);
    enter_editor(&mut controller);

    // Over the root instead of the head.
    click(&mut controller, &project.root);
    paint(&mut controller, stroke(2, 0, 1));
    assert!(controller.save_checkpoint());
    let x = current_row(&controller).unwrap();
    click(&mut controller, &project.edited);
    wait_for_render(&mut controller);
    assert!(controller.set_mode(ShellMode::Stacking));
    click(&mut controller, &x);
    wait_for_render(&mut controller);
    let composite = loaded_composite(&mut controller, None);
    assert_eq!(samples(&composite), root_image);
    assert_eq!(current_row(&controller).as_deref(), Some(x.as_str()));
}

#[test]
fn clicking_the_current_row_with_ops_asks_to_restore_it() {
    let project = build_edited("checkpoint_panel_current_row");
    let mut controller = scratch_controller("checkpoint_panel_current_row");
    common::open_and_settle(&mut controller, std::slice::from_ref(&project.project));
    click(&mut controller, &project.root);
    enter_editor(&mut controller);
    loaded_composite(&mut controller, None);

    // Zero ops: nothing happens, nothing is emitted.
    let events = record_events(&mut controller);
    click(&mut controller, &project.root);
    assert!(controller.pending_restore_copy().is_none());
    assert!(events.lock().unwrap().is_empty());
    assert_eq!(live_ops(&controller), 0);

    // Two ops on the root: the dialog names the root; discard goes back to it.
    paint(&mut controller, stroke(1, 1, 0));
    paint(&mut controller, stroke(3, 1, 1));
    click(&mut controller, &project.root);
    let copy = controller.pending_restore_copy().expect("the dialog is up");
    assert!(
        !events.lock().unwrap().is_empty(),
        "opening the question emits, so the empty recorder above was connected"
    );
    let target = controller
        .checkpoints_panel()
        .entries
        .into_iter()
        .find(|entry| entry.id.as_deref() == Some(project.root.as_str()))
        .unwrap();
    assert_eq!(
        english(&copy.worded_context(english)),
        format!(
            "Restoring {} · {}",
            english(&target.algorithm),
            target.time_text
        )
    );
    controller.close_guard_confirmed();
    common::settle_session(&mut controller);
    assert_eq!(live_ops(&controller), 0);
    assert!(live_stack(&controller).is_empty());
    assert_eq!(
        current_row(&controller).as_deref(),
        Some(project.root.as_str())
    );

    // The filled answer: one checkpoint under the root, the root current again.
    paint(&mut controller, stroke(1, 1, 0));
    click(&mut controller, &project.root);
    assert!(!controller.close_guard_secondary_pressed(|_| None));
    common::settle_session(&mut controller);
    assert_eq!(controller.checkpoints_panel().row_count, 3);
    assert_eq!(
        current_row(&controller).as_deref(),
        Some(project.root.as_str())
    );
    assert!(live_stack(&controller).is_empty());
    assert!(controller.save_active_project(|_| None));
    let kept = added_id(&project.project, &[&project.root, &project.edited]);
    assert_eq!(
        parent_of(&project.project, &kept).as_deref(),
        Some(project.root.as_str())
    );
}

/// While the restore question is open the window and the tab cannot be
/// closed, and the shell reports a modal.
#[test]
fn an_open_restore_question_blocks_closing() {
    let project = build_edited("checkpoint_panel_restore_blocks_close");
    let mut controller = scratch_controller("checkpoint_panel_restore_blocks_close");
    common::open_and_settle(&mut controller, std::slice::from_ref(&project.project));
    click(&mut controller, &project.root);
    enter_editor(&mut controller);
    paint(&mut controller, stroke(1, 1, 0));
    assert!(!controller.modal_open());
    click(&mut controller, &project.root);
    assert!(controller.pending_restore_copy().is_some());
    assert!(controller.modal_open());

    let events = record_events(&mut controller);
    let tabs = controller.project_tabs().len();
    controller.window_close();
    controller.request_close_at(0, Instant::now() + Duration::from_secs(10));
    assert!(events.lock().unwrap().is_empty());
    assert!(controller.pending_quit_copy().is_none());
    assert!(controller.pending_close().is_none());
    assert_eq!(controller.project_tabs().len(), tabs);
    assert!(controller.pending_restore_copy().is_some());

    // Answering the question does emit, so the empty recorder above is not
    // an unconnected one.
    controller.close_guard_confirmed();
    assert!(!events.lock().unwrap().is_empty());
}

/// Switching, in editor mode, to a tab whose current row still renders keeps
/// editor mode; the session opens once the render settles.
#[test]
fn switching_to_a_rendering_tab_keeps_editor_mode() {
    let first = build_edited("checkpoint_panel_switch_a");
    let second = build_edited("checkpoint_panel_switch_b");
    let mut controller = scratch_controller("checkpoint_panel_switch");
    common::open_and_settle(&mut controller, std::slice::from_ref(&first.project));
    common::open_and_settle(&mut controller, std::slice::from_ref(&second.project));
    controller.select_project(0);
    controller.select_checkpoint_row(row_index(&controller, &first.root));
    enter_editor(&mut controller);

    controller.select_project(1);
    assert_eq!(controller.mode(), ShellMode::Editor);
    wait_for_render(&mut controller);
    assert_eq!(controller.mode(), ShellMode::Editor);
    assert!(controller.edit_session().is_some());
}

/// An Editor entry waiting on a render the sources then refuse drops back to
/// Stacking with one more `ModeChanged`.
#[test]
fn a_refused_render_under_a_pending_editor_entry_drops_to_stacking() {
    let project = build_edited("checkpoint_panel_refused_entry");
    let mut controller = scratch_controller("checkpoint_panel_refused_entry");
    common::open_and_settle(&mut controller, std::slice::from_ref(&project.project));
    click(&mut controller, &project.root);
    write_rgb(&project.sources[1], &frame_samples(7));
    controller.select_checkpoint_row(row_index(&controller, &project.edited));
    let events = record_events(&mut controller);

    assert!(controller.set_mode(ShellMode::Editor));
    wait_for_render(&mut controller);
    assert_eq!(controller.mode(), ShellMode::Stacking);
    assert!(controller.edit_session().is_none());
    let modes: Vec<ShellMode> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            ShellEvent::ModeChanged(mode) => Some(*mode),
            _ => None,
        })
        .collect();
    assert_eq!(modes, vec![ShellMode::Editor, ShellMode::Stacking]);
}

// ---------------------------------------------------------------------
// Refusals.
// ---------------------------------------------------------------------

/// A render that fails for any reason but its frames, or whose worker
/// panics, shows the generic line.
#[test]
fn other_render_failures_show_the_generic_line() {
    let generic = vec![Text::new(TextKey::PaneCheckpointUnavailable)];
    let err = job::PlaneCacheError::Project(ProjectError::Container {
        path: PathBuf::from("p.ffp"),
        message: "abc".to_string(),
    });
    assert_eq!(job::render_refusal_lines(&err), generic);
    assert_eq!(
        job::render_outcome(Err(Box::new("the worker panicked"))),
        Err(generic)
    );
}

/// The left pane names a frame it cannot open as missing or changed, and
/// does not reopen a failed frame until the frame selection changes.
#[test]
fn a_failed_frame_is_named_and_not_reopened_per_repaint() {
    let dir = common::tree("checkpoint_panel_frame_refusal");
    let path = dir.join("00.tif");
    let mut canvas = Canvas::default();
    let missing = vec![
        Text::new(TextKey::PaneFrameUnavailable),
        Text::plain("missing: 00.tif"),
    ];
    canvas.set_frame(Some(&path), None);
    assert_eq!(canvas.frame_refusal(), missing.as_slice());

    fs::copy(common::fixture_frame("mantis-64", 0), &path).unwrap();
    canvas.set_frame(Some(&path), None);
    assert_eq!(
        canvas.frame_refusal(),
        missing.as_slice(),
        "a repaint of the same selection must not reopen the frame"
    );
    canvas.set_frame(None, None);
    canvas.set_frame(Some(&path), None);
    assert!(canvas.frame_refusal().is_empty());

    let junk = dir.join("01.tif");
    fs::write(&junk, b"not a tiff").unwrap();
    canvas.set_frame(Some(&junk), None);
    assert_eq!(
        canvas.frame_refusal(),
        [
            Text::new(TextKey::PaneFrameUnavailable),
            Text::plain("changed: 01.tif")
        ]
        .as_slice()
    );
}

// ---------------------------------------------------------------------
// Day separators, empty states, the four-row list.
// ---------------------------------------------------------------------

/// Local noon `days_ago` days before today, so no time zone moves a row
/// across midnight.
fn local_noon(days_ago: i64) -> (Date, i64) {
    let date = checkpoints::today().checked_sub(days_ago.days()).unwrap();
    let at = date
        .at(12, 0, 0, 0)
        .to_zoned_datetime(TimeZone::system())
        .unwrap()
        .timestamp()
        .as_second();
    (date, at)
}

fn separator_labels(controller: &AppController) -> Vec<String> {
    controller
        .checkpoints_panel()
        .entries
        .iter()
        .filter_map(|entry| entry.separator_label.as_ref().map(english))
        .collect()
}

#[test]
fn day_separator_appears_only_across_days() {
    let dir = common::tree("checkpoint_panel_days");
    let (_, today) = local_noon(0);
    let one_day = dir.join("one-day.ffp");
    write_chain(&one_day, &[today - 60, today]);
    let mut controller = AppController::new();
    common::open_and_settle(&mut controller, &[one_day]);
    assert!(separator_labels(&controller).is_empty());

    let (_, yesterday) = local_noon(1);
    let (older_date, older) = local_noon(3);
    let three_days = dir.join("three-days.ffp");
    write_chain(&three_days, &[older, yesterday, today]);
    let mut controller = AppController::new();
    common::open_and_settle(&mut controller, &[three_days]);
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let absolute = format!(
        "{:02} {} {}",
        older_date.day(),
        MONTHS[older_date.month() as usize - 1],
        older_date.year()
    );
    assert_eq!(
        separator_labels(&controller),
        vec!["Today".to_string(), "Yesterday".to_string(), absolute]
    );
}

// tier: synthetic; layer: GUI view
#[test]
fn a_retouch_row_name_is_worded_in_the_window_language() {
    let (project, mut controller) = editor_on_head("checkpoint_panel_retouch_language");
    click(&mut controller, &project.root);
    paint(&mut controller, stroke(1, 1, 0));
    click(&mut controller, &project.edited);
    assert!(controller.pending_restore_copy().is_some());
    let target = row_index(&controller, &project.edited);
    let (app, controller, _installed) = installed_window(controller);
    focusforge_gui::window_language::apply(Some("qps"));
    focusforge_gui::bridge::push_projects(&app, &controller);

    let shell = app.global::<Shell>();
    let row = shell.get_checkpoint_rows().row_data(target).unwrap();
    let context = shell.get_close_guard_context();
    assert!(!row.algorithm.contains("Retouch on"), "{}", row.algorithm);
    assert!(
        context.contains(row.algorithm.as_str()),
        "{context:?} names {:?}",
        row.algorithm
    );
}

/// A 1440 x 900 app window installed over `controller`.
fn installed_window(
    controller: AppController,
) -> (
    AppWindow,
    Arc<Mutex<AppController>>,
    focusforge_gui::bridge::Installed,
) {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let controller = Arc::new(Mutex::new(controller));
    let installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    focusforge_gui::bridge::push_projects(&app, &controller);
    app.global::<Shell>().set_project_loaded(true);
    // The list reports its viewport height once its layout has run.
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    (app, controller, installed)
}

fn has_element(app: &AppWindow, id: &str) -> bool {
    ElementQuery::from_root(app)
        .match_id(id)
        .find_first()
        .is_some()
}

#[test]
fn single_checkpoint_and_empty_states() {
    let dir = common::tree("checkpoint_panel_single");
    let project_path = dir.join("single.ffp");
    write_chain(&project_path, &[1_756_468_800]);
    let mut controller = AppController::new();
    common::open_and_settle(&mut controller, &[project_path]);
    let panel = controller.checkpoints_panel();
    assert_eq!(panel.entries.len(), 1, "one row and no separator");
    assert!(panel.entries[0].selected);
    assert!(
        controller.export_enabled(),
        "a saved row's current position must be exportable"
    );
    let (app, _controller, _installed) = installed_window(controller);
    assert!(!has_element(&app, "FFCheckpointPanel::empty-note"));

    let frames = common::tree("checkpoint_panel_unsaved");
    for i in 0..2 {
        fs::copy(
            common::fixture_frame("mantis-64", i),
            frames.join(format!("{i:02}.tif")),
        )
        .unwrap();
    }
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[frames]),
        OpenOutcome::Opened(_)
    ));
    assert!(controller.checkpoints_panel().entries.is_empty());
    assert!(!controller.export_enabled());
    assert!(!controller.editor_enabled());
    let (app, _controller, _installed) = installed_window(controller);
    assert!(has_element(&app, "FFCheckpointPanel::empty-note"));
}

fn dock_tabs_y(app: &AppWindow) -> f32 {
    ElementQuery::from_root(app)
        .match_id("FFDock::dock-tabs")
        .find_first()
        .expect("the dock tabs are drawn")
        .absolute_position()
        .y
}

/// Forty-seven checkpoints over twelve days scroll inside a 200 px list,
/// clamped at both ends, with exactly one sticky day header at any offset,
/// and the dock tabs sit where they sit for a one-row project.
#[test]
fn long_history_scrolls_in_a_four_row_list() {
    let dir = common::tree("checkpoint_panel_long");
    let one_row = dir.join("one.ffp");
    write_chain(&one_row, &[1_756_468_800]);
    let long = dir.join("long.ffp");
    write_history(&long, 47, 86_400 / 4);

    let mut controller = AppController::new();
    common::open_and_settle(&mut controller, &[one_row]);
    let (app, _controller, _installed) = installed_window(controller);
    let one_row_tabs_y = dock_tabs_y(&app);

    let mut controller = AppController::new();
    common::open_and_settle(&mut controller, &[long]);
    let (app, controller, _installed) = installed_window(controller);
    assert_eq!(app.get_checkpoint_viewport_height(), 200.0);
    assert_eq!(dock_tabs_y(&app), one_row_tabs_y);

    let mut c = controller.lock().unwrap();
    let panel = c.checkpoints_panel();
    assert_eq!(panel.row_count, 47);
    assert!(panel.content_height > 200.0);
    c.scroll_checkpoints_panel(-10_000.0);
    assert_eq!(c.checkpoints_scroll_y(), 0.0);
    c.scroll_checkpoints_panel(100_000.0);
    let bottom = panel.content_height - 200.0;
    assert_eq!(c.checkpoints_scroll_y(), bottom);

    // The sticky header: at every offset exactly one day's separator is
    // current -- at or above the list's top, its successor still below.
    let separators: Vec<_> = panel
        .entries
        .iter()
        .filter(|entry| entry.separator_label.is_some())
        .collect();
    assert!(separators.len() > 1);
    let mut offset = 0.0;
    while offset <= bottom {
        let current = separators
            .iter()
            .filter(|entry| {
                entry.top <= offset && offset < entry.next_separator_top.unwrap_or(f32::INFINITY)
            })
            .count();
        assert_eq!(current, 1, "one sticky header at offset {offset}");
        offset += 7.0;
    }
}

// ---------------------------------------------------------------------
// Deleting a checkpoint.
// ---------------------------------------------------------------------

const T0: i64 = 1_756_468_800;

/// `build_edited`'s root and head plus one more child of the root, newest of
/// the three; returns the project and that child's id.
fn three_saved(name: &str) -> (Edited, String) {
    let edited = build_edited(name);
    let child = append_ops_onto(
        &edited.project,
        Some(&edited.root),
        vec![stroke(4, 0, 2)],
        None,
        T0 + 120,
    )
    .unwrap()
    .checkpoint;
    (edited, child)
}

fn open_three(name: &str) -> (Edited, String, AppController) {
    let (edited, child) = three_saved(name);
    let mut controller = scratch_controller(name);
    common::open_and_settle(&mut controller, std::slice::from_ref(&edited.project));
    (edited, child, controller)
}

/// Opens the delete question on row `id`.
fn request(controller: &mut AppController, id: &str) {
    let row = row_index(controller, id);
    controller.request_checkpoint_delete(row);
}

/// Opens the delete question on row `id` and answers `Delete`.
fn confirm(controller: &mut AppController, id: &str) {
    request(controller, id);
    assert!(
        controller.pending_checkpoint_delete_copy().is_some(),
        "the question for {id} opens"
    );
    controller.confirm_checkpoint_delete();
    assert!(!controller.modal_open());
}

/// The names of the directories directly under `dir`, sorted.
fn subdirs(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The directories under the tab-level directory of `kind` (`held` or
/// `planes`) in the scratch root `scratch_controller(name)` made.
fn cache_dirs(name: &str, kind: &str) -> Vec<String> {
    let kind_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("{name}_scratch"))
        .join(kind);
    let mut dirs: Vec<String> = subdirs(&kind_dir)
        .iter()
        .flat_map(|tab| subdirs(&kind_dir.join(tab)))
        .collect();
    dirs.sort();
    dirs
}

/// Clicks row `id` and waits until its planes are ready; returns their
/// composite's samples.
fn settled_image(controller: &mut AppController, id: &str) -> Vec<u16> {
    click(controller, id);
    for _ in 0..2 {
        if let Some((composite, _)) = controller.materialize_active_tab_planes() {
            return samples(&composite);
        }
        wait_for_render(controller);
    }
    let (composite, _) = controller
        .materialize_active_tab_planes()
        .expect("the planes settle");
    samples(&composite)
}

/// The panel's rows, request by request: every row of a list of two or more
/// opens the question, a list of one opens nothing.
#[test]
fn every_row_is_deletable_until_one_is_left() {
    let name = "checkpoint_panel_delete_rows";
    let (project, child, mut controller) = open_three(name);
    enter_editor(&mut controller);
    paint(&mut controller, stroke(1, 1, 0));
    assert!(controller.save_checkpoint());
    let rows = ["held:0", &child, &project.edited, &project.root];
    let current = current_row(&controller);
    assert_eq!(current.as_deref(), Some("held:0"));
    for id in rows {
        request(&mut controller, id);
        assert!(
            controller.pending_checkpoint_delete_copy().is_some(),
            "{id}"
        );
        assert!(controller.modal_open());
        assert_eq!(
            current_row(&controller),
            current,
            "a request selects nothing"
        );
        controller.cancel_checkpoint_delete();
        assert!(!controller.modal_open());
    }

    let mut lone = fused_tab("checkpoint_panel_delete_lone", 1);
    request(&mut lone, "held:0");
    assert!(lone.pending_checkpoint_delete_copy().is_none());
    assert!(!lone.modal_open());

    for id in [&project.root, &project.edited, &child] {
        confirm(&mut controller, id);
    }
    request(&mut controller, "held:0");
    assert!(controller.pending_checkpoint_delete_copy().is_none());
    assert!(!controller.modal_open());
}

/// The question's words: the row's own `algorithm · time`, no body for a
/// checkpoint no stroke paints from, and no word about how anything is kept.
#[test]
fn deleting_asks_one_quiet_question() {
    let name = "checkpoint_panel_delete_copy";
    let (project, child, mut controller) = open_three(name);
    enter_editor(&mut controller);
    paint(&mut controller, stroke(1, 1, 0));
    assert!(controller.save_checkpoint());
    let words = ["delta", "snapshot", "blob", "stored", "hidden"];
    let check = |controller: &mut AppController, id: &str| {
        request(controller, id);
        let (context, body) = controller
            .pending_checkpoint_delete_copy()
            .expect("the question is open");
        let row = controller
            .checkpoints_panel()
            .entries
            .into_iter()
            .find(|entry| entry.id.as_deref() == Some(id))
            .unwrap();
        assert_eq!(
            context,
            [row.algorithm.clone(), Text::plain(row.time_text.clone())]
        );
        assert_eq!(body, None);
        for text in context.iter().map(english) {
            assert!(words.iter().all(|word| !text.to_lowercase().contains(word)));
        }
        controller.cancel_checkpoint_delete();
    };
    check(&mut controller, &project.root);
    check(&mut controller, "held:0");
    confirm(&mut controller, &child);
    confirm(&mut controller, &project.edited);
    check(&mut controller, &project.root);

    // The dialog itself: plain, no divider, no info line, 560 x 316.
    let source = fs::read_to_string(common::ui_dir().join("shell/dialogs.slint")).unwrap();
    let dialog = source
        .split("export component FFCheckpointDelete")
        .nth(1)
        .and_then(|rest| rest.split("\n}").next())
        .expect("the dialog is declared");
    for needle in [
        "tone: \"plain\"",
        "divider: false",
        "panel-width: 560px",
        "panel-height: 316px",
        "title: @tr(\"Checkpoint delete dialog, title\" => \"Delete this checkpoint?\")",
        "confirm-label: @tr(\"Checkpoint delete dialog, confirm button\" => \"Delete\")",
        "confirm-kind: \"danger\"",
    ] {
        assert!(dialog.contains(needle), "{needle}");
    }
    assert!(!dialog.contains("info:"));
    assert!(
        words
            .iter()
            .all(|word| !dialog.to_lowercase().contains(word))
    );
}

/// A stroke painting from checkpoint `source` at `(x, y)`.
fn stroke_from(source: &str, x: i32, y: i32) -> Op {
    Op::BrushStroke {
        source: StrokeSource::Checkpoint(source.to_string()),
        path: vec![Point { x, y }],
        radius: 0.5,
        softness: 0.0,
        mode: BrushMode::Normal,
        opacity: 1.0,
    }
}

/// A new saved checkpoint under `parent` holding `ops`, `at` seconds after
/// `T0`.
fn append_under(project: &Path, parent: &str, ops: Vec<Op>, at: i64) -> String {
    append_ops_onto(project, Some(parent), ops, None, T0 + at)
        .unwrap()
        .checkpoint
}

/// The question's body for row `id`, closed again without an answer.
fn body_of(controller: &mut AppController, id: &str) -> String {
    request(controller, id);
    let (_, body) = controller
        .pending_checkpoint_delete_copy()
        .expect("the question is open");
    controller.cancel_checkpoint_delete();
    body.as_ref().map(english).unwrap_or_default()
}

/// The question's body for a checkpoint `strokes` strokes use.
fn used_body(strokes: usize) -> String {
    if strokes == 1 {
        "1 brush stroke paints from this checkpoint. It is hidden, not deleted, so it keeps \
         working."
            .to_string()
    } else {
        format!(
            "{strokes} brush strokes paint from this checkpoint. It is hidden, not deleted, so \
             they keep working."
        )
    }
}

/// The question for a checkpoint that strokes paint from: how many strokes
/// and in how many other checkpoints, counted over the stored checkpoints,
/// the unsaved ones a save would write and the open edit.
#[test]
fn delete_dialog_counts_the_strokes_that_use_it() {
    let name = "checkpoint_panel_delete_count";
    let (project, child) = three_saved(name);
    let (root, edited) = (project.root.clone(), project.edited.clone());
    // Under the root: one stroke from `edited`, two from it, two from `child`.
    let one = append_under(
        &project.project,
        &root,
        vec![stroke_from(&edited, 1, 1)],
        180,
    );
    let two = append_under(
        &project.project,
        &root,
        vec![stroke_from(&edited, 2, 1), stroke_from(&edited, 3, 1)],
        240,
    );
    append_under(
        &project.project,
        &root,
        vec![stroke_from(&child, 1, 0), stroke_from(&child, 2, 0)],
        300,
    );
    let mut controller = scratch_controller(name);
    common::open_and_settle(&mut controller, std::slice::from_ref(&project.project));

    // Stored users: the used-case body, singular and plural.
    assert_eq!(body_of(&mut controller, &edited), used_body(3));
    assert_eq!(body_of(&mut controller, &child), used_body(2));
    // A checkpoint no stroke uses keeps the plain body.
    assert_eq!(body_of(&mut controller, &root), "");

    // A stored checkpoint already queued for deletion is not a user.
    confirm(&mut controller, &two);
    assert_eq!(body_of(&mut controller, &edited), used_body(1));
    confirm(&mut controller, &one);
    assert_eq!(body_of(&mut controller, &edited), "");

    // The open edit's strokes sit in no checkpoint and are worded apart.
    enter_editor(&mut controller);
    paint(&mut controller, stroke_from(&root, 1, 1));
    assert_eq!(body_of(&mut controller, &root), used_body(1));
    paint(&mut controller, stroke_from(&root, 2, 1));
    assert_eq!(body_of(&mut controller, &root), used_body(2));
    // Stored and live users together.
    paint(&mut controller, stroke_from(&child, 3, 0));
    assert_eq!(body_of(&mut controller, &child), used_body(3));

    // The live strokes become a held entry that paints from the root; the
    // next ones paint from that entry.
    assert!(controller.save_checkpoint());
    assert_eq!(body_of(&mut controller, &root), used_body(2));
    paint(&mut controller, stroke_from("held:0", 1, 2));
    assert_eq!(body_of(&mut controller, "held:0"), used_body(1));
    assert!(controller.save_checkpoint());
    assert_eq!(body_of(&mut controller, "held:0"), used_body(1));

    // A held entry the save will not write counts no stroke: `held:1`, the
    // current row, is deleted and nothing builds on it.
    confirm(&mut controller, "held:1");
    assert_eq!(body_of(&mut controller, "held:0"), "");
}

/// Deleting a saved checkpoint that a stroke paints from takes its row off
/// the panel; after the save it is stored hidden, the stroke renders the same
/// and compacting the file keeps it.
#[test]
fn a_used_saved_checkpoint_survives_its_delete() {
    let name = "checkpoint_panel_used_saved";
    let (project, _child) = three_saved(name);
    let user = append_under(
        &project.project,
        &project.root,
        vec![stroke_from(&project.edited, 2, 1)],
        180,
    );
    let out = common::tree(&format!("{name}_out"));
    let before = rendered(&project.project, &user, &out.join("before.tif"));

    let mut controller = scratch_controller(name);
    common::open_and_settle(&mut controller, std::slice::from_ref(&project.project));
    confirm(&mut controller, &project.edited);
    assert!(!row_ids(&controller.checkpoints_panel()).contains(&project.edited));
    assert!(controller.save_active_project(|_| None));

    let assert_kept = |after: &str| {
        let reopened = Project::open(&project.project).unwrap();
        let history = reopened.history();
        assert!(
            history.get(&project.edited).unwrap().hidden,
            "{after}: still stored, hidden"
        );
        assert!(
            history
                .visible()
                .iter()
                .all(|checkpoint| checkpoint.id != project.edited),
            "{after}: not in the visible listing"
        );
        let again = rendered(&project.project, &user, &out.join(format!("{after}.tif")));
        assert!(again == before, "{after}: the stroke renders the same");
    };
    assert_kept("saved");
    focusforge_core::project::container::compact(&project.project).unwrap();
    assert_kept("compacted");
}

/// An unsaved fused checkpoint that nothing built on but a stroke of the open
/// edit paints from keeps its files at the delete and is written hidden by the
/// save; the same checkpoint with no stroke on it is freed and not written.
#[test]
fn a_used_held_checkpoint_is_written_hidden() {
    let name = "checkpoint_panel_used_held";
    let mut controller = fused_tab(name, 3);
    click(&mut controller, "held:0");
    enter_editor(&mut controller);
    paint(&mut controller, stroke_from("held:2", 1, 1));
    confirm(&mut controller, "held:2");
    assert_eq!(cache_dirs(name, "held"), ["fused-0", "fused-1", "fused-2"]);
    assert!(!row_ids(&controller.checkpoints_panel()).contains(&"held:2".to_string()));
    let saved = common::save_to_proposed(&mut controller);
    let mut project = Project::open(&saved).unwrap();
    let rows: Vec<focusforge_core::project::Checkpoint> =
        project.history().all().into_iter().cloned().collect();
    assert_eq!(rows.len(), 4, "three fusions and the edit's strokes");
    let edit = rows.iter().find(|c| c.ops.len() == 1).unwrap();
    let source = edit
        .ops
        .first()
        .and_then(Op::checkpoint_source)
        .expect("the stroke names a stored checkpoint");
    assert!(
        project.history().get(source).unwrap().hidden,
        "the source is stored hidden"
    );
    let out = common::tree(&format!("{name}_out"));
    render_checkpoint(&mut project, &edit.id, &out.join("edit.tif"), None, None).unwrap();

    let name = "checkpoint_panel_unused_held";
    let mut controller = fused_tab(name, 3);
    click(&mut controller, "held:0");
    confirm(&mut controller, "held:2");
    assert_eq!(cache_dirs(name, "held"), ["fused-0", "fused-1"]);
    let saved = common::save_to_proposed(&mut controller);
    assert_eq!(Project::open(&saved).unwrap().history().all().len(), 2);
}

#[test]
fn a_confirmed_delete_removes_exactly_that_row() {
    let name = "checkpoint_panel_delete_exact";
    let project = build_edited(name);
    // `c` is created before `b`; both are children of the head `a`.
    for (at, x) in [(T0 + 180, 0), (T0 + 120, 4)] {
        append_ops_onto(
            &project.project,
            Some(&project.edited),
            vec![stroke(x, 0, 2)],
            None,
            at,
        )
        .unwrap();
    }
    let mut controller = scratch_controller(name);
    common::open_and_settle(&mut controller, std::slice::from_ref(&project.project));
    click(&mut controller, &project.edited);
    enter_editor(&mut controller);
    paint(&mut controller, stroke(1, 1, 0));
    assert!(controller.save_checkpoint());
    let before = row_ids(&controller.checkpoints_panel());
    assert_eq!(before.len(), 5);
    assert_eq!(before[0], "held:0");
    let bytes = fs::read(&project.project).unwrap();
    let mtime = fs::metadata(&project.project).unwrap().modified().unwrap();
    let panel = controller.checkpoints_panel();
    assert!(controller.save_enabled());

    request(&mut controller, &project.edited);
    controller.cancel_checkpoint_delete();
    assert_eq!(controller.checkpoints_panel(), panel);
    assert!(controller.save_enabled());
    assert_eq!(fs::read(&project.project).unwrap(), bytes);

    confirm(&mut controller, &project.edited);
    let expected: Vec<String> = before
        .iter()
        .filter(|id| **id != project.edited)
        .cloned()
        .collect();
    assert_eq!(row_ids(&controller.checkpoints_panel()), expected);
    assert_eq!(current_row(&controller).as_deref(), Some("held:0"));
    assert_eq!(fs::read(&project.project).unwrap(), bytes);
    assert_eq!(
        fs::metadata(&project.project).unwrap().modified().unwrap(),
        mtime
    );
    assert!(controller.save_enabled(), "the delete waits for a save");

    assert!(controller.save_active_project(|_| None));
    let reopened = Project::open(&project.project).unwrap();
    let visible: Vec<String> = reopened
        .history()
        .visible()
        .iter()
        .map(|checkpoint| checkpoint.id.clone())
        .collect();
    assert_eq!(row_ids(&controller.checkpoints_panel()), visible);
    assert_eq!(visible.len(), 4);
    assert!(!visible.contains(&project.edited));
    let child = current_row(&controller).expect("the entry's row stays current");
    assert_eq!(
        parent_of(&project.project, &child).as_deref(),
        Some(project.edited.as_str()),
        "the entry recorded under the deleted row is in the list"
    );

    paint(&mut controller, stroke(2, 2, 1));
    assert!(controller.save_checkpoint());
    let with_entry = row_ids(&controller.checkpoints_panel());
    confirm(&mut controller, "held:0");
    let after = row_ids(&controller.checkpoints_panel());
    assert_eq!(after, with_entry[1..], "the entry leaves at once");
    wait_for_render(&mut controller);
}

/// With live holding no ops, deleting the current row makes the newest
/// remaining row current, so the panel draws it selected without a click;
/// deleting any other row leaves the selection where it was.
#[test]
fn deleting_the_newest_row_selects_the_new_current() {
    let mut held = fused_tab("checkpoint_panel_delete_newest_held", 3);
    assert_eq!(current_row(&held).as_deref(), Some("held:2"));
    confirm(&mut held, "held:0");
    assert_eq!(current_row(&held).as_deref(), Some("held:2"), "not current");
    confirm(&mut held, "held:2");
    assert_eq!(current_row(&held).as_deref(), Some("held:1"));
    assert_eq!(selected_rows(&held).len(), 1);
    request(&mut held, "held:1");
    assert!(
        held.pending_checkpoint_delete_copy().is_none(),
        "the last row stays undeletable"
    );
    assert_eq!(current_row(&held).as_deref(), Some("held:1"));

    let (_, _, mut saved) = open_three("checkpoint_panel_delete_newest_saved");
    let current = current_row(&saved).expect("a row is current on open");
    confirm(&mut saved, &current);
    wait_for_render(&mut saved);
    let rows = row_ids(&saved.checkpoints_panel());
    assert!(!rows.contains(&current));
    assert_eq!(current_row(&saved), rows.first().cloned());
}

/// A delete is not an edit: while live holds ops, the canvas, the session and
/// its ops stay put at the answer and across the save that writes it, and the
/// row live stands on stays usable as a parent. With no ops, deleting the
/// current row restores the newest remaining one.
#[test]
fn deleting_never_changes_live_or_the_canvas() {
    let name = "checkpoint_panel_delete_live";
    let (project, child, mut controller) = open_three(name);
    controller.set_resident_tile_size_for_test(2);
    enter_editor(&mut controller);
    loaded_composite(&mut controller, None);
    paint(&mut controller, stroke(1, 1, 0));
    paint(&mut controller, stroke(3, 1, 1));
    let stack = live_stack(&controller);
    let image = {
        let (composite, _) = controller
            .materialize_active_tab_planes()
            .expect("the current row's planes are ready");
        samples(&composite)
    };
    let events = record_events(&mut controller);
    controller.take_render_started();
    let untouched = |controller: &mut AppController| {
        assert!(matches!(controller.canvas_feed(Some(0)), CanvasFeed::Keep));
        assert_eq!(live_ops(controller), 2);
        assert!(controller.edit_session().unwrap().can_undo());
        assert_eq!(live_stack(controller), stack);
        assert!(!controller.take_render_started());
        let seen = events.lock().unwrap();
        assert!(
            !seen
                .iter()
                .any(|event| matches!(event, ShellEvent::EditorChanged))
        );
    };

    confirm(&mut controller, &child);
    untouched(&mut controller);
    assert_eq!(current_row(&controller), None, "no row is highlighted");
    confirm(&mut controller, &project.edited);
    untouched(&mut controller);

    assert!(controller.save_active_project(|_| None));
    assert!(controller.edit_session().is_some());
    assert_eq!(live_stack(&controller), stack);
    let kept = saved_ids(&project.project);
    assert!(kept.contains(&child), "the row live stands on stays stored");
    let current = current_row(&controller).expect("live's row is listed again");
    let out = common::tree("checkpoint_panel_delete_live_expected");
    assert_eq!(
        rendered(&project.project, &child, &out.join("child.tif")),
        image,
        "the planes live stands on are the same bytes"
    );

    paint(&mut controller, stroke(2, 2, 1));
    assert!(controller.save_checkpoint());
    assert!(controller.save_active_project(|_| None));
    let known: Vec<&str> = kept.iter().map(String::as_str).collect();
    let newest = added_id(&project.project, &known);
    let saved = Project::open(&project.project).unwrap();
    let checkpoint = saved.history().get(&newest).unwrap();
    assert_eq!(checkpoint.ops.last(), Some(&stroke(2, 2, 1)));
    assert_eq!(checkpoint.parent.as_deref(), Some(current.as_str()));

    // Stacking mode over an in-memory fused current row: live holds no ops,
    // so the newest remaining row becomes current and the canvas follows.
    let mut stacking = fused_tab("checkpoint_panel_delete_live_stacking", 2);
    assert!(stacking.set_mode(ShellMode::Stacking));
    loaded_composite(&mut stacking, None);
    stacking.take_render_started();
    confirm(&mut stacking, "held:1");
    assert_eq!(current_row(&stacking).as_deref(), Some("held:0"));
    assert!(matches!(
        stacking.canvas_feed(Some(0)),
        CanvasFeed::Load { .. }
    ));
    assert_eq!(live_ops(&stacking), 0);
}

#[test]
fn deletes_refuse_only_unknown_queued_or_last() {
    let name = "checkpoint_panel_delete_refuse";
    let (project, child, mut controller) = open_three(name);
    enter_editor(&mut controller);
    paint(&mut controller, stroke(1, 1, 0));
    assert!(controller.save_checkpoint());
    let rows = controller.checkpoints_panel();
    assert!(!controller.queue_checkpoint_delete("nope"));
    assert!(!controller.queue_checkpoint_delete("held:9"));
    assert_eq!(controller.checkpoints_panel(), rows);
    // `child` has the in-memory row recorded under it; the root is a root.
    assert!(controller.queue_checkpoint_delete(&child));
    assert!(
        !controller.queue_checkpoint_delete(&child),
        "already queued"
    );
    assert!(controller.queue_checkpoint_delete(&project.root));
    assert!(controller.queue_checkpoint_delete(&project.edited));
    assert!(
        !controller.queue_checkpoint_delete("held:0"),
        "the last row"
    );
    assert_eq!(row_ids(&controller.checkpoints_panel()), ["held:0"]);
    assert!(controller.save_active_project(|_| None));
    assert!(
        !controller.queue_checkpoint_delete(&child),
        "a hidden row is not listed"
    );

    // Under another dialog a request opens nothing.
    let (project, _, mut controller) = open_three("checkpoint_panel_delete_modal");
    enter_editor(&mut controller);
    paint(&mut controller, stroke(1, 1, 0));
    assert!(controller.save_checkpoint());
    controller.request_close_at(0, Instant::now());
    assert!(controller.modal_open());
    request(&mut controller, &project.root);
    assert!(controller.pending_checkpoint_delete_copy().is_none());
    controller.close_guard_cancelled();
    paint(&mut controller, stroke(2, 2, 1));
    click(&mut controller, &project.root);
    assert!(controller.pending_restore_copy().is_some());
    request(&mut controller, &project.edited);
    assert!(controller.pending_checkpoint_delete_copy().is_none());
    controller.close_guard_cancelled();

    // While its own question is open the chrome is blocked.
    request(&mut controller, &project.root);
    let copy = controller.pending_checkpoint_delete_copy();
    assert!(copy.is_some() && controller.modal_open());
    request(&mut controller, &project.edited);
    assert_eq!(controller.pending_checkpoint_delete_copy(), copy);
    controller.select_checkpoint_row(row_index(&controller, &project.edited));
    assert!(controller.pending_restore_copy().is_none());
    controller.request_close_at(0, Instant::now());
    assert!(controller.pending_close().is_none());
    controller.cancel_checkpoint_delete();
    assert!(!controller.modal_open());
}

#[test]
fn deletes_and_views_leave_no_files_behind() {
    // Nothing built on a row, or live not on it: its directory goes at the answer.
    let name = "checkpoint_panel_files_free";
    let mut controller = fused_tab(name, 3);
    assert_eq!(cache_dirs(name, "held"), ["fused-0", "fused-1", "fused-2"]);
    click(&mut controller, "held:0");
    confirm(&mut controller, "held:2");
    assert_eq!(cache_dirs(name, "held"), ["fused-0", "fused-1"]);
    confirm(&mut controller, "held:1");
    assert_eq!(cache_dirs(name, "held"), ["fused-0"]);

    // A listed row built on it keeps the files; deleting the current row
    // moves live to the newest remaining row, which frees them.
    let name = "checkpoint_panel_files_keep";
    let mut controller = fused_tab(name, 3);
    confirm(&mut controller, "held:1");
    assert_eq!(cache_dirs(name, "held").len(), 3, "held:2 is built on it");
    confirm(&mut controller, "held:2");
    assert_eq!(current_row(&controller).as_deref(), Some("held:0"));
    assert_eq!(cache_dirs(name, "held"), ["fused-0"]);

    // Six viewed saved rows leave four directories; a deleted viewed row's
    // directory goes at the answer unless it is the current row's.
    let name = "checkpoint_panel_files_planes";
    let (project, child) = three_saved(name);
    let mut viewed = vec![project.root.clone(), project.edited.clone(), child];
    for (i, at) in [T0 + 180, T0 + 240, T0 + 300].into_iter().enumerate() {
        viewed.push(
            append_ops_onto(
                &project.project,
                Some(&project.root),
                vec![stroke(i as i32, 2, 2)],
                None,
                at,
            )
            .unwrap()
            .checkpoint,
        );
    }
    let mut controller = scratch_controller(name);
    common::open_and_settle(&mut controller, std::slice::from_ref(&project.project));
    for id in &viewed {
        settled_image(&mut controller, id);
    }
    let mut last_four: Vec<String> = viewed[2..].to_vec();
    last_four.sort();
    assert_eq!(cache_dirs(name, "planes"), last_four);
    confirm(&mut controller, &viewed[3]);
    assert!(!cache_dirs(name, "planes").contains(&viewed[3]));
    confirm(&mut controller, &viewed[5]);
    assert!(
        cache_dirs(name, "planes").contains(&viewed[5]),
        "the current row's planes stay"
    );
}

// ---------------------------------------------------------------------
// The fresh-row flash.
// ---------------------------------------------------------------------

/// Every entry the panel marks fresh, as `(id, generation)`.
fn fresh_entries(controller: &AppController) -> Vec<(String, u64)> {
    controller
        .checkpoints_panel()
        .entries
        .into_iter()
        .filter_map(|entry| Some((entry.id?, entry.fresh?)))
        .collect()
}

/// The one fresh entry, asserting there is exactly one.
fn only_fresh(controller: &AppController) -> (String, u64) {
    let fresh = fresh_entries(controller);
    assert_eq!(fresh.len(), 1, "exactly one fresh row, got {fresh:?}");
    fresh.into_iter().next().unwrap()
}

/// Every creation path marks exactly the row it adds, with a generation above
/// every earlier one.
#[test]
fn a_new_checkpoint_row_is_the_only_fresh_row() {
    let (project, mut controller) = editor_on_head("checkpoint_panel_fresh_paths");
    assert!(
        fresh_entries(&controller).is_empty(),
        "opening flashes nothing"
    );

    // `Save checkpoint`.
    paint(&mut controller, stroke(1, 1, 0));
    assert!(controller.save_checkpoint());
    let (key, mut last) = only_fresh(&controller);
    assert_eq!(key, "held:0");
    assert!(last > 0);
    paint(&mut controller, stroke(2, 1, 0));
    assert!(controller.save_checkpoint());
    let (key, generation) = only_fresh(&controller);
    assert_eq!(key, "held:1");
    assert!(generation > last, "a later creation has a later generation");
    last = generation;

    // A project save with modified live: the snapshot it takes is the new row.
    paint(&mut controller, stroke(3, 1, 1));
    assert!(controller.save_active_project(|_| None));
    let (key, generation) = only_fresh(&controller);
    assert!(generation > last);
    assert!(
        saved_ids(&project.project).contains(&key),
        "the fresh row carries its saved id after the save"
    );
    last = generation;

    // The restore guard's "save current" answer: the row appears while the
    // restore moves the selection elsewhere.
    paint(&mut controller, stroke(1, 2, 2));
    click(&mut controller, &project.root);
    assert!(!controller.close_guard_secondary_pressed(|_| None));
    let (key, generation) = only_fresh(&controller);
    assert!(generation > last);
    assert_eq!(key, "held:0");
    assert_eq!(
        current_row(&controller).as_deref(),
        Some(project.root.as_str()),
        "the fresh row is not the selected one"
    );
    assert!(
        controller
            .checkpoints_panel()
            .entries
            .iter()
            .all(|entry| entry.separator_label.is_none() || entry.fresh.is_none()),
        "separators are never fresh"
    );

    // A fuse finishing, then the fuse guard's "save current" answer before a
    // second fuse.
    let mut fused = fused_tab("checkpoint_panel_fresh_fuse", 1);
    let (key, first) = only_fresh(&fused);
    assert_eq!(key, "held:0");
    enter_editor(&mut fused);
    paint(&mut fused, stroke(10, 10, 1));
    assert!(!fused.start_fuse(), "unsaved strokes ask first");
    assert!(fused.close_guard_secondary_pressed(|_| None));
    let (key, snapshot) = only_fresh(&fused);
    assert_eq!(key, "held:1", "the snapshot is the fresh row");
    assert!(snapshot > first);
    settle_all(&mut fused);
    let (key, generation) = only_fresh(&fused);
    assert_eq!(key, "held:2", "the second fuse's row replaces it");
    assert!(generation > snapshot);

    // The parked divergence's `Keep`.
    let mut parked = scratch_controller("checkpoint_panel_fresh_keep");
    common::open_frames_from(&mut parked, "mantis-64", "checkpoint_panel_fresh_keep", 3);
    assert!(parked.start_fuse());
    common::wait_for_settle(&mut parked, Duration::from_secs(60));
    assert!(parked.pending_divergence().is_some());
    assert!(
        fresh_entries(&parked).is_empty(),
        "a parked run is no row yet"
    );
    assert!(parked.keep_fused().is_some());
    assert_eq!(only_fresh(&parked).0, "held:0");
}

/// Nothing that merely redraws the list starts or replays a flash.
#[test]
fn redrawing_the_list_starts_no_flash() {
    let (project, mut controller) = editor_on_head("checkpoint_panel_fresh_redraw");
    paint(&mut controller, stroke(1, 1, 0));
    assert!(controller.save_checkpoint());
    let (_, generation) = only_fresh(&controller);
    assert_eq!(controller.take_checkpoint_flash(), Some(generation));
    assert_eq!(controller.take_checkpoint_flash(), None, "once only");

    let quiet = |controller: &mut AppController, what: &str| {
        assert_eq!(
            controller.take_checkpoint_flash(),
            None,
            "{what} starts no flash"
        );
        let generations: Vec<u64> = fresh_entries(controller).iter().map(|f| f.1).collect();
        assert_eq!(generations, [generation], "{what} keeps the generation");
    };

    // A project save that writes no new snapshot converts the row to its saved
    // id and keeps its generation.
    assert!(controller.save_active_project(|_| None));
    let (key, saved_generation) = only_fresh(&controller);
    assert_eq!(saved_generation, generation);
    assert_eq!(
        key,
        added_id(&project.project, &[&project.root, &project.edited])
    );
    quiet(&mut controller, "a project save");

    // Selecting and restoring rows, scrolling and a queued delete.
    click(&mut controller, &project.root);
    quiet(&mut controller, "selecting a row");
    click(&mut controller, &key);
    quiet(&mut controller, "selecting the fresh row");
    controller.scroll_checkpoints_panel(30.0);
    quiet(&mut controller, "scrolling");
    confirm(&mut controller, &project.edited);
    quiet(&mut controller, "queuing a delete");

    // Opening another project and switching tabs.
    let other = build_edited("checkpoint_panel_fresh_redraw_other");
    common::open_and_settle(&mut controller, &[other.project]);
    assert!(fresh_entries(&controller).is_empty());
    assert_eq!(
        controller.take_checkpoint_flash(),
        None,
        "opening a project"
    );
    controller.select_project(0);
    quiet(&mut controller, "switching back to the tab");
    controller.select_project(1);
    assert_eq!(controller.take_checkpoint_flash(), None, "switching away");
}

/// A background fuse, a snapshot with nothing to keep and a failed save.
#[test]
fn flash_boundaries_background_tab_empty_snapshot_failed_save() {
    // A fuse finishing on a tab not in view marks nothing, then or later.
    let name = "checkpoint_panel_fresh_background";
    let mut controller = scratch_controller(name);
    common::open_mantis64_tab(&mut controller, &format!("{name}_a"), 3);
    common::open_mantis64_tab(&mut controller, &format!("{name}_b"), 3);
    controller.select_project(0);
    assert!(controller.start_fuse());
    controller.select_project(1);
    settle_all(&mut controller);
    assert_eq!(controller.active_project(), Some(1));
    assert!(fresh_entries(&controller).is_empty());
    assert_eq!(controller.take_checkpoint_flash(), None);
    controller.select_project(0);
    assert_eq!(controller.checkpoint_count(), Some(1), "the fuse committed");
    assert!(fresh_entries(&controller).is_empty());
    assert_eq!(
        controller.take_checkpoint_flash(),
        None,
        "switching to it shows no flash"
    );

    // Nothing to keep: no row, no marker.
    let (_project, mut empty) = editor_on_head("checkpoint_panel_fresh_empty");
    assert!(!empty.save_checkpoint());
    assert!(fresh_entries(&empty).is_empty());
    assert_eq!(empty.take_checkpoint_flash(), None);

    // A failed write keeps the snapshot row, and it flashes once.
    let mut failing = fused_tab("checkpoint_panel_fresh_failed", 1);
    enter_editor(&mut failing);
    let before = only_fresh(&failing).1;
    paint(&mut failing, stroke(10, 10, 1));
    let Some(blocked) = common::readonly_dir("fresh_failed_save", 0o555, |_| {}) else {
        return;
    };
    let target = blocked.join("project.ffp");
    assert!(!failing.save_active_project(|_| Some(target.clone())));
    assert_eq!(
        failing.checkpoint_count(),
        Some(2),
        "both rows stay in memory"
    );
    let (key, generation) = only_fresh(&failing);
    assert_eq!(key, "held:1");
    assert!(generation > before);
    assert_eq!(failing.take_checkpoint_flash(), Some(generation));
    assert_eq!(failing.take_checkpoint_flash(), None);
}

/// The tint opacity of every checkpoint row, in list order.
fn flash_tints(app: &AppWindow) -> Vec<f32> {
    ElementQuery::from_root(app)
        .match_id("FFCheckpointRow::flash-tint")
        .find_all()
        .iter()
        .map(|tint| tint.computed_opacity())
        .collect()
}

/// The model rows that carry `flash`.
fn flashing_rows(app: &AppWindow) -> Vec<usize> {
    let rows = app.global::<Shell>().get_checkpoint_rows();
    (0..rows.row_count())
        .filter(|&i| rows.row_data(i).unwrap().flash)
        .collect()
}

/// Moves the mocked clock on in 25 ms frames: one jump would start a timer's
/// animation at the end of the jump.
fn advance(ms: u64) {
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    for _ in 0..ms / 25 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(25));
    }
}

fn lit(tints: &[f32]) -> usize {
    tints.iter().filter(|opacity| **opacity > 0.0).count()
}

/// Paints one stroke and presses `Save checkpoint` on the windowed controller.
fn save_checkpoint_in_window(
    app: &AppWindow,
    controller: &Arc<Mutex<AppController>>,
    stroke_at: i32,
) {
    {
        let mut controller = controller.lock().unwrap();
        paint(&mut controller, stroke(stroke_at, 1, 0));
        assert!(controller.save_checkpoint());
    }
    focusforge_gui::bridge::push_projects(app, controller);
}

/// The tint is on the new row's first frame, still there inside the first
/// `motion-fast`, and gone by `motion-slow`; a second creation flashes only the
/// new row and a repeated push starts nothing.
#[test]
fn the_fresh_row_flash_fades_out_once() {
    let (_project, controller) = editor_on_head("checkpoint_panel_fresh_fade");
    let (app, controller, _installed) = installed_window(controller);
    advance(0);
    assert_eq!(
        lit(&flash_tints(&app)),
        0,
        "no row is tinted before a creation"
    );

    save_checkpoint_in_window(&app, &controller, 1);
    assert_eq!(flashing_rows(&app).len(), 1);
    advance(0);
    assert_eq!(lit(&flash_tints(&app)), 1, "tinted on the first frame");

    // A second push with the same rows plays and stops nothing.
    advance(75);
    focusforge_gui::bridge::push_projects(&app, &controller);
    assert!(flashing_rows(&app).is_empty(), "the flag is sent once");
    assert_eq!(lit(&flash_tints(&app)), 1, "tinted at 75 ms");
    advance(325);
    assert_eq!(lit(&flash_tints(&app)), 0, "gone at 400 ms");

    // A second creation during a flash flashes the new row only.
    save_checkpoint_in_window(&app, &controller, 2);
    advance(100);
    save_checkpoint_in_window(&app, &controller, 3);
    assert_eq!(
        flashing_rows(&app).len(),
        1,
        "only the newest row is flagged"
    );
    advance(0);
    assert_eq!(
        lit(&flash_tints(&app)),
        1,
        "only the new row is tinted, at once"
    );
    advance(400);
    assert_eq!(lit(&flash_tints(&app)), 0, "every tint is gone at 400 ms");
}

/// What a click on `id` leaves behind: the current row (the root by label,
/// since ids differ between projects), the live ops and whether a question
/// opened.
fn after_click(
    controller: &mut AppController,
    project: &Edited,
    id: &str,
) -> (String, usize, bool) {
    click(controller, id);
    let current = current_row(controller).expect("a current row");
    let label = if current == project.root {
        "root".to_string()
    } else {
        current
    };
    (
        label,
        live_ops(controller),
        controller.pending_restore_copy().is_some(),
    )
}

/// Clicks during the flash select exactly as they do when nothing flashes.
#[test]
fn clicking_during_the_flash_behaves_as_without_it() {
    let (plain_project, mut plain) = editor_on_head("checkpoint_panel_fresh_click_plain");
    paint(&mut plain, stroke(1, 1, 0));
    assert!(plain.save_checkpoint());
    let plain_selected = selected_rows(&plain);
    let plain_clicks = [
        after_click(&mut plain, &plain_project, &plain_project.root),
        after_click(&mut plain, &plain_project, "held:0"),
    ];

    let (project, controller) = editor_on_head("checkpoint_panel_fresh_click_flash");
    let (app, controller, _installed) = installed_window(controller);
    advance(0);
    save_checkpoint_in_window(&app, &controller, 1);
    advance(75);
    assert_eq!(lit(&flash_tints(&app)), 1, "the flash is playing");
    let mut controller = controller.lock().unwrap();
    assert_eq!(selected_rows(&controller), plain_selected);
    let clicks = [
        after_click(&mut controller, &project, &project.root),
        after_click(&mut controller, &project, "held:0"),
    ];
    assert_eq!(clicks, plain_clicks);
    assert_eq!(
        only_fresh(&controller).0,
        "held:0",
        "a click does not move the fresh marker"
    );
    wait_for_render(&mut controller);
}

// ---------------------------------------------------------------------
// Row notifications and the sticky day header.
// ---------------------------------------------------------------------

/// Pushes the checkpoint panel and returns how many rows the push notified.
fn checkpoint_push_updates(app: &AppWindow, controller: &Arc<Mutex<AppController>>) -> u64 {
    let notified = || {
        focusforge_core::timing::timing_snapshot()
            .expect("trace accounting is enabled")
            .row_updates
    };
    let before = notified();
    focusforge_gui::bridge::push_checkpoint_panel(app, &mut controller.lock().unwrap());
    notified() - before
}

fn pushed_checkpoint_rows(app: &AppWindow) -> Vec<focusforge_gui::CheckpointEntryView> {
    app.global::<Shell>().get_checkpoint_rows().iter().collect()
}

/// An unchanged push notifies no row and keeps the model at any checkpoint
/// count, a selection move notifies the two rows whose selection flipped, and
/// a save notifies only the rows that differ, the flashing new one included.
#[test]
fn checkpoint_rows_are_notified_only_where_they_differ() {
    if common::ran_in_child("checkpoint_panel::checkpoint_rows_are_notified_only_where_they_differ")
    {
        return;
    }
    focusforge_core::timing::enable_trace_accounting();
    for count in [1i64, 50, 300] {
        let at = format!("{count} checkpoints");
        let project_path =
            common::tree(&format!("checkpoint_rows_notified_{count}")).join("history.ffp");
        // Noon plus 60 000 s: the history spans two local days.
        write_history(&project_path, count, 60_000 / count);
        let mut controller = AppController::new();
        common::open_and_settle(&mut controller, std::slice::from_ref(&project_path));
        let (app, controller, _installed) = installed_window(controller);
        let model = app.global::<Shell>().get_checkpoint_rows();
        assert_eq!(
            checkpoint_push_updates(&app, &controller),
            0,
            "{at}: an unchanged push notifies no row"
        );
        assert!(
            app.global::<Shell>().get_checkpoint_rows() == model,
            "{at}: an unchanged push keeps the model"
        );
        if count > 1 {
            let entries = controller.lock().unwrap().checkpoints_panel().entries;
            let target = entries
                .iter()
                .rposition(|entry| entry.separator_label.is_none() && !entry.selected)
                .expect("an unselected row");
            controller.lock().unwrap().select_checkpoint_row(target);
            assert_eq!(
                checkpoint_push_updates(&app, &controller),
                2,
                "{at}: a selection move notifies the two rows it flips"
            );
            assert!(
                app.global::<Shell>().get_checkpoint_rows() == model,
                "{at}: kept model"
            );
        }
    }

    let (_project, controller) = editor_on_head("checkpoint_rows_notified_save");
    let (app, controller, _installed) = installed_window(controller);
    paint(&mut controller.lock().unwrap(), stroke(1, 1, 0));
    checkpoint_push_updates(&app, &controller);
    let before = pushed_checkpoint_rows(&app);
    assert!(controller.lock().unwrap().save_checkpoint());
    let updates = checkpoint_push_updates(&app, &controller);
    let after = pushed_checkpoint_rows(&app);
    let differing = after.iter().filter(|row| !before.contains(row)).count();
    assert_eq!(
        updates, differing as u64,
        "a save notifies only the rows whose data differs, the added one included"
    );
    assert_eq!(
        after.iter().filter(|row| row.flash).count(),
        1,
        "the new row flashes"
    );
}

/// A switch between tabs of different checkpoint counts, "+", closing every
/// tab and a reopen push the active tab's rows only, as a fresh window shows
/// them, and an empty state empties the list.
#[test]
fn panel_models_follow_tab_switch_and_empty_state() {
    let small = common::tree("checkpoint_panel_models_small").join("history.ffp");
    let large = common::tree("checkpoint_panel_models_large").join("history.ffp");
    write_history(&small, 3, 600);
    write_history(&large, 40, 1_200);
    let mut controller = AppController::new();
    common::open_and_settle(&mut controller, std::slice::from_ref(&small));
    common::open_and_settle(&mut controller, std::slice::from_ref(&large));
    let (app, controller, _installed) = installed_window(controller);
    let show = |step: &str| {
        focusforge_gui::bridge::push_projects(&app, &controller);
        let fresh = AppWindow::new().unwrap();
        focusforge_gui::bridge::push_checkpoint_panel(&fresh, &mut controller.lock().unwrap());
        let shown = pushed_checkpoint_rows(&app);
        assert_eq!(
            shown,
            pushed_checkpoint_rows(&fresh),
            "{step}: the active tab's rows"
        );
        assert_eq!(
            app.global::<Shell>().get_checkpoint_sticky(),
            fresh.global::<Shell>().get_checkpoint_sticky(),
            "{step}: its sticky heading"
        );
        shown.len()
    };

    let large_rows = show("the last opened tab");
    controller.lock().unwrap().select_project(0);
    let small_rows = show("the first tab");
    assert_ne!(small_rows, large_rows, "the tabs hold different row counts");
    controller.lock().unwrap().select_plus();
    assert_eq!(show("+"), 0, "+ empties the list");
    controller.lock().unwrap().select_project(1);
    assert_eq!(show("back to the second tab"), large_rows);
    let now = std::time::Instant::now();
    controller.lock().unwrap().close_project_at(1, now);
    assert_eq!(show("the second tab closed"), small_rows);
    controller
        .lock()
        .unwrap()
        .close_project_at(0, now + AppController::CLOSE_DEBOUNCE * 2);
    assert_eq!(show("every tab closed"), 0, "no tab empties the list");
    common::open_and_settle(
        &mut controller.lock().unwrap(),
        std::slice::from_ref(&large),
    );
    assert_eq!(show("reopened"), large_rows);
}

/// One sticky heading sits over the list at every offset, with the label and
/// `y` of the separator whose band the offset is in: stuck at the top, pushed
/// out by the next one, and replaced once that one reaches the top.
#[test]
fn sticky_separator_is_one_heading_at_every_scroll() {
    use i_slint_backend_testing::AccessibleRole;
    for (days, count, step) in [(2usize, 50i64, 1_200i64), (3, 60, 2_400)] {
        let project_path =
            common::tree(&format!("checkpoint_sticky_{days}_days")).join("history.ffp");
        write_history(&project_path, count, step);
        let mut controller = AppController::new();
        common::open_and_settle(&mut controller, std::slice::from_ref(&project_path));
        let (app, controller, _installed) = installed_window(controller);
        let separators: Vec<(f32, f32)> = controller
            .lock()
            .unwrap()
            .checkpoints_panel()
            .entries
            .iter()
            .filter(|entry| entry.separator_label.is_some())
            .map(|entry| (entry.top, entry.next_separator_top.unwrap_or(f32::MAX)))
            .collect();
        assert_eq!(separators.len(), days, "{days} days, one separator each");
        let mut offsets = vec![0.0];
        for &(top, next) in &separators[1..] {
            offsets.extend([
                top - 30.0,
                top - 10.0,
                top + 5.0,
                next.min(top + 200.0) - 10.0,
            ]);
        }
        for offset in offsets {
            let scroll_y = {
                let mut c = controller.lock().unwrap();
                let now = c.checkpoints_scroll_y();
                c.scroll_checkpoints_panel(offset - now);
                focusforge_gui::bridge::push_checkpoint_panel(&app, &mut c);
                c.checkpoints_scroll_y()
            };
            let at = format!("{days} days at {scroll_y}");
            let panel = controller.lock().unwrap().checkpoints_panel();
            let stuck = panel
                .entries
                .iter()
                .find(|entry| {
                    entry.separator_label.is_some()
                        && entry.top <= scroll_y
                        && entry.next_separator_top.is_none_or(|next| scroll_y < next)
                })
                .expect("a separator owns every offset");
            let expected_y = stuck.next_separator_top.map_or(0.0, |next| {
                (next - scroll_y - checkpoints::SEPARATOR_HEIGHT).min(0.0)
            });

            let stuck_label = stuck.separator_label.as_ref().map(english);
            let wrap = ElementQuery::from_root(&app)
                .match_id("FFCheckpointPanel::list-wrap")
                .find_first()
                .expect("the list is shown");
            let headings = wrap
                .query_descendants()
                .match_inherits("FFSectionHeading")
                .find_all();
            let sticky = ElementQuery::from_root(&app)
                .match_id("FFCheckpointPanel::sticky-heading")
                .find_all();
            assert_eq!(sticky.len(), 1, "{at}: one sticky heading");
            // The row separator the sticky heading covers reads the same day;
            // no other day's heading is drawn under it.
            let heading_text = |heading: &i_slint_backend_testing::ElementHandle| {
                heading
                    .query_descendants()
                    .match_accessible_role(AccessibleRole::Text)
                    .find_first()
                    .and_then(|text| text.accessible_label())
                    .map(|label| label.to_string())
            };
            let under_the_sticky: Vec<_> = headings
                .iter()
                .filter(|heading| heading.absolute_position() == sticky[0].absolute_position())
                .map(heading_text)
                .collect();
            assert!(
                under_the_sticky.iter().all(|label| *label == stuck_label),
                "{at}: headings under the sticky one read {under_the_sticky:?}"
            );
            let label = sticky[0]
                .query_descendants()
                .match_accessible_role(AccessibleRole::Text)
                .find_first()
                .and_then(|text| text.accessible_label())
                .map(|label| label.to_string());
            assert_eq!(label, stuck_label, "{at}: label");
            let y = sticky[0].absolute_position().y - wrap.absolute_position().y;
            assert_eq!(y, expected_y, "{at}: y");
        }
    }
}

/// The header count is the number of checkpoint rows, not entries: 0 with the
/// empty-state line, and 3 over rows that span several days.
// tier: synthetic; layer: GUI view
#[test]
fn checkpoint_header_counts_rows_not_days() {
    let (app, _controller, _installed) = installed_window(AppController::new());
    assert_eq!(app.global::<Shell>().get_checkpoint_count(), 0);
    assert!(has_element(&app, "FFCheckpointPanel::empty-note"));

    let project_path = common::tree("checkpoint_header_count").join("history.ffp");
    write_history(&project_path, 3, 86_400);
    let mut controller = AppController::new();
    common::open_and_settle(&mut controller, &[project_path]);
    let (app, _controller, _installed) = installed_window(controller);
    let shell = app.global::<Shell>();
    let separators = shell
        .get_checkpoint_rows()
        .iter()
        .filter(|row| row.kind == "separator")
        .count();
    assert!(separators >= 2, "the rows span at least two days");
    assert_eq!(shell.get_checkpoint_rows().row_count(), 3 + separators);
    assert_eq!(shell.get_checkpoint_count(), 3);
}

fn handle_rect(handle: &i_slint_backend_testing::ElementHandle) -> (f32, f32, f32, f32) {
    let (p, s) = (handle.absolute_position(), handle.size());
    (p.x, p.y, s.width, s.height)
}

/// Save checkpoint and Export image sit side by side beneath the list, each
/// enabled by its own flag and firing its own callback; Save follows the
/// active tab. A language whose two labels do not fit side by side puts them
/// in two rows, both inside the dock.
// tier: synthetic; layer: GUI view
#[test]
fn checkpoint_actions_beneath_the_list() {
    use i_slint_backend_testing::AccessibleRole;
    use slint::platform::PointerEventButton::Left;
    common::init_window_backend();
    for (code, rows, (width, height)) in [
        ("en", 1, (1440u32, 900u32)),
        ("en", 1, (1200, 760)),
        ("es", 2, (1440, 900)),
        ("es", 2, (1200, 760)),
    ] {
        focusforge_gui::window_language::apply(Some(code));
        let app = AppWindow::new().unwrap();
        app.window()
            .set_size(slint::PhysicalSize::new(width, height));
        app.global::<Shell>().set_project_loaded(true);
        let find = |id: &str| {
            ElementQuery::from_root(&app)
                .match_id(id)
                .find_first()
                .unwrap_or_else(|| panic!("{id} is drawn"))
        };
        let save = find("FFCheckpointPanel::save-checkpoint");
        let export = find("FFCheckpointPanel::checkpoint-export");
        let (save_rect, export_rect) = (handle_rect(&save), handle_rect(&export));
        let switch = handle_rect(&find("FFDock::mode-switch"));
        let case = format!("{code} {width}x{height}");
        assert_eq!((save_rect.3, export_rect.3), (28.0, 28.0), "{case}");
        assert_eq!(save_rect.0, switch.0, "{case}");
        if rows == 1 {
            assert_eq!(save_rect.1, height as f32 - 84.0, "{case}");
            assert_eq!(export_rect.0 - (save_rect.0 + save_rect.2), 8.0, "{case}");
            assert_eq!(export_rect.0 + export_rect.2, switch.0 + switch.2, "{case}");
        } else {
            assert_eq!(export_rect.1, height as f32 - 84.0, "{case}");
            assert_eq!(export_rect.1 - (save_rect.1 + save_rect.3), 8.0, "{case}");
            assert_eq!(export_rect.0, switch.0, "{case}");
            for rect in [save_rect, export_rect] {
                assert_eq!(rect.0 + rect.2, switch.0 + switch.2, "{case}");
            }
        }
        assert_eq!(save.accessible_role(), Some(AccessibleRole::Button));
        assert_eq!(export.accessible_role(), Some(AccessibleRole::Button));

        let saved = std::rc::Rc::new(std::cell::Cell::new(0));
        let exported = std::rc::Rc::new(std::cell::Cell::new(0));
        let (s, e) = (saved.clone(), exported.clone());
        app.global::<Shell>()
            .on_save_checkpoint_requested(move || s.set(s.get() + 1));
        app.global::<Shell>()
            .on_checkpoint_export_requested(move || e.set(e.get() + 1));
        for (can_save, can_export) in [(false, false), (true, false), (false, true), (true, true)] {
            app.global::<Shell>().set_can_save_checkpoint(can_save);
            app.global::<Shell>()
                .set_checkpoint_export_enabled(can_export);
            assert_eq!(save.accessible_enabled(), Some(can_save), "{case}");
            assert_eq!(export.accessible_enabled(), Some(can_export), "{case}");
            let before = (saved.get(), exported.get());
            save.mock_single_click(Left);
            export.mock_single_click(Left);
            assert_eq!(
                (saved.get() - before.0, exported.get() - before.1),
                (i32::from(can_save), i32::from(can_export)),
                "{case}: a click fires only an enabled pill's callback"
            );
        }
    }
    focusforge_gui::window_language::apply(Some("en"));

    // Save follows the active tab: tab 0 holds an unsaved stroke, tab 1 none.
    let (_project, mut controller) = editor_on_head("checkpoint_actions_tabs");
    paint(&mut controller, stroke(1, 1, 0));
    let other = common::tree("checkpoint_actions_second_tab").join("other.ffp");
    write_history(&other, 1, 60);
    common::open_and_settle(&mut controller, &[other]);
    let (app, controller, _installed) = installed_window(controller);
    let save_enabled = |app: &AppWindow| {
        ElementQuery::from_root(app)
            .match_id("FFCheckpointPanel::save-checkpoint")
            .find_first()
            .unwrap()
            .accessible_enabled()
    };
    assert_eq!(
        save_enabled(&app),
        Some(false),
        "the second tab has no unsaved edit"
    );
    controller.lock().unwrap().select_project(0);
    focusforge_gui::bridge::push_projects(&app, &controller);
    assert_eq!(save_enabled(&app), Some(true), "back on the edited tab");
    controller.lock().unwrap().select_project(1);
    focusforge_gui::bridge::push_projects(&app, &controller);
    assert_eq!(
        save_enabled(&app),
        Some(false),
        "a tab switch never leaves a stale Save"
    );
}
