// SPDX-License-Identifier: GPL-3.0-only

//! The `Images` dock panel, driven through `AppController` -- fast, no
//! window: the model over `fixtures/mantis-64` and small synthetic timed
//! frame sets, mirroring `tests/job.rs`'s own fixture-copy shape.

use crate::common;
use focusforge_gui::Shell;
use slint::ComponentHandle as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use focusforge_core::io::test_frames::write_frame_with_capture_time;
use focusforge_core::tile::HostBudget;
use focusforge_gui::appearance_settings::{AppearanceSettings, SourcePresentation};
use focusforge_gui::images::{
    DefaultButton, FrameSort, IMAGE_LIST_ROW_HEIGHT, ImageRow, ImagesModel, ROW_HEIGHT,
};
use focusforge_gui::input_map::PointerKind;
use focusforge_gui::job;
use focusforge_gui::source_previews::{self, PreviewError};
use focusforge_gui::texts::{Text, TextKey, english};
use focusforge_gui::{AppController, FramePane, LabelMark, OpenAs, OpenOutcome, ShellMode};

use common::{
    controller_with_frames, controller_with_frames_from, copy_frame, element_center, fuse,
    open_session, panel_ids, panel_selected, retouch, save_to_proposed, select_panel_row,
    stop_editing, tree,
};

fn write_timed(dir: &Path, name: &str, when: Option<&str>) -> PathBuf {
    let path = dir.join(name);
    write_frame_with_capture_time(&path, 4, 4, when).expect("a synthetic frame must write");
    path
}

/// A controller with one unsaved project open over `count` tiny synthetic
/// frames, each carrying the same real capture time -- fast, and real enough
/// for `TiffStack`/grouping to open (`crate::io::test_frames`'s own
/// contract), unlike the committed fixture, which carries no capture time
/// at all.
fn controller_with_timed_frames(name: &str, count: usize) -> AppController {
    let root = tree(&format!("{name}_frames"));
    for i in 0..count {
        write_timed(&root, &format!("{i:02}.tif"), Some("2026:08:29 10:00:00"));
    }
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root]),
        OpenOutcome::Opened(_)
    ));
    controller
}

/// Whether the row of frame `frame` meets the list viewport.
fn frame_row_visible(controller: &AppController, frame: usize) -> bool {
    let panel = controller.images_panel();
    let row = panel
        .row_of_frame(frame)
        .expect("the frame has a row in the list");
    controller.visible_image_rows(&panel).contains(&row)
}

fn controller_with_list_frames(name: &str, count: usize) -> AppController {
    let mut controller = controller_with_timed_frames(name, count);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::List,
        ..AppearanceSettings::default()
    });
    controller
}

#[test]
fn source_preview_renders_original_rgb_without_crop_and_honours_limits() {
    let root = tree("source_preview_original_rgb");
    let path = write_timed(&root, "edge.tif", Some("2026:08:29 10:00:00"));
    let (preview, reservation) =
        source_previews::render(&path, HostBudget::explicit(32 * 1024 * 1024))
            .expect("a valid TIFF renders off the UI thread");
    assert_eq!((preview.width, preview.height), (4, 4));
    assert_eq!(preview.rgba.len(), 4 * 4 * 4);
    assert!(reservation.total <= 32 * 1024 * 1024);
    assert!(reservation.reduced_samples > 0);

    assert!(matches!(
        source_previews::render(&path, HostBudget::explicit(1)),
        Err(PreviewError::OverBudget)
    ));
    assert!(matches!(
        source_previews::render_cancellable(
            &path,
            HostBudget::explicit(32 * 1024 * 1024),
            &AtomicBool::new(true)
        ),
        Err(PreviewError::Cancelled)
    ));
}

#[test]
fn image_list_queues_only_the_visible_window_plus_two_rows() {
    let mut controller = controller_with_timed_frames("preview_visible_window", 8);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.set_images_viewport_height(IMAGE_LIST_ROW_HEIGHT);
    let snapshot = controller.source_preview_snapshot();
    assert_eq!(snapshot.scheduled, 3);
    assert!(frame_row_visible(&controller, 0));
    assert!(!frame_row_visible(&controller, 1));
    controller.images_viewport_scrolled(3.0 * IMAGE_LIST_ROW_HEIGHT);
    assert_eq!(controller.source_preview_snapshot().scheduled, 5);
    assert!(frame_row_visible(&controller, 3));
    assert!(!frame_row_visible(&controller, 4));
}

#[test]
fn image_list_keeps_a_fractional_thousand_row_viewport_to_the_two_row_margin() {
    let mut controller = controller_with_timed_frames("preview_fractional_thousand", 1000);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });

    controller.set_images_viewport_height(IMAGE_LIST_ROW_HEIGHT + 0.5);
    assert_eq!(
        controller.source_preview_snapshot().scheduled,
        4,
        "the two visible top rows retain two prefetched rows below"
    );
    assert!(frame_row_visible(&controller, 0));
    assert!(frame_row_visible(&controller, 1));
    assert!(!frame_row_visible(&controller, 2));

    controller.images_viewport_scrolled(500.0 * IMAGE_LIST_ROW_HEIGHT + 0.25);
    assert_eq!(
        controller.source_preview_snapshot().scheduled,
        6,
        "an interior fractional viewport schedules its two visible rows plus two on each side"
    );
    assert!(frame_row_visible(&controller, 500));
    assert!(frame_row_visible(&controller, 501));
    assert!(!frame_row_visible(&controller, 499));
    assert!(!frame_row_visible(&controller, 502));
}

#[test]
fn every_directed_source_presentation_transition_preserves_identity_and_tab_state() {
    let mut controller = controller_with_timed_frames("presentation_transition_pairs", 5);
    controller.set_images_viewport_height(120.0);
    controller.select_frame(3);
    controller.toggle_frame_excluded(1);
    let expected = |controller: &AppController| {
        controller
            .images_panel()
            .rows
            .into_iter()
            .map(|row| (row.path, row.excluded, row.selected))
            .collect::<Vec<_>>()
    };
    let before = expected(&controller);
    let selected = before
        .iter()
        .find(|(_, _, selected)| *selected)
        .map(|(path, _, _)| path.clone())
        .expect("one selected source");

    let pairs = [
        (SourcePresentation::List, SourcePresentation::ImageList),
        (SourcePresentation::List, SourcePresentation::Large),
        (SourcePresentation::ImageList, SourcePresentation::List),
        (SourcePresentation::ImageList, SourcePresentation::Large),
        (SourcePresentation::Large, SourcePresentation::List),
        (SourcePresentation::Large, SourcePresentation::ImageList),
    ];
    for (from, to) in pairs {
        controller.set_source_presentation(from);
        controller.set_source_presentation(to);
        assert_eq!(
            expected(&controller),
            before,
            "{from:?} -> {to:?} keeps source identity state"
        );
        let selected_index = controller
            .images_panel()
            .rows
            .iter()
            .position(|row| row.path == selected)
            .expect("selected identity remains listed");
        assert!(
            frame_row_visible(&controller, selected_index),
            "{from:?} -> {to:?} keeps the selected source visible"
        );
        // Scrolling past the end lands on the last offset the row height allows:
        // five rows in a 120 px viewport.
        let row_height = match to {
            SourcePresentation::List => ROW_HEIGHT,
            SourcePresentation::ImageList => IMAGE_LIST_ROW_HEIGHT,
            SourcePresentation::Large => 200.0,
        };
        controller.images_viewport_scrolled(1.0e6);
        assert_eq!(
            controller.images_scroll_y(),
            5.0 * row_height - 120.0,
            "{from:?} -> {to:?} row height"
        );
    }

    let other = tree("presentation_transition_second_tab");
    write_timed(&other, "other.tif", Some("2026:08:29 10:00:00"));
    assert!(matches!(
        common::open_and_settle(&mut controller, &[other]),
        OpenOutcome::Opened(_)
    ));
    controller.select_project(0);
    assert_eq!(
        expected(&controller),
        before,
        "a tab round trip keeps the first tab's source state"
    );
}

#[test]
fn source_preview_cap_change_replaces_an_unchanged_visible_set() {
    let mut controller = controller_with_timed_frames("preview_cap_change", 8);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.set_images_viewport_height(IMAGE_LIST_ROW_HEIGHT);
    let before = controller.source_preview_snapshot();
    assert_eq!(before.scheduled, 3);
    assert!(before.admission_bytes > 1);

    controller.set_host_memory_cap("1");
    let after = controller.source_preview_snapshot();
    assert_eq!(after.scheduled, 3, "the visible identities did not change");
    assert_eq!(after.configured_cap, 1);
    assert_eq!(
        after.admission_bytes, 1,
        "the worker must receive the new cap"
    );
}

#[test]
fn processing_refuses_when_retained_preview_bytes_consume_the_host_cap() {
    let mut controller = controller_with_timed_frames("preview_processing_cap", 2);
    controller.set_host_memory_cap("1");
    controller.set_published_preview_bytes(1);

    assert!(!controller.start_fuse());
    assert!(!controller.any_job_running());
    assert_eq!(
        controller.last_refusal().map(english).as_deref(),
        Some("The image previews use all free memory. Close or change them, then try again.")
    );
}

#[test]
fn live_processing_reserves_cached_native_preview_growth_during_resize() {
    use slint::ComponentHandle;
    use std::sync::{Arc, Mutex};

    let mut controller = controller_with_timed_frames("preview_live_resize_reserve", 4);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.set_host_memory_cap("1MiB");
    controller.set_images_viewport_height(IMAGE_LIST_ROW_HEIGHT);
    let deadline = Instant::now() + Duration::from_secs(5);
    while controller.source_preview_snapshot().cache_entries < 3 {
        controller.poll_source_previews();
        assert!(
            Instant::now() < deadline,
            "the controlled visible cache did not settle"
        );
        std::thread::yield_now();
    }

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let controller = Arc::new(Mutex::new(controller));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());

    let before = controller.lock().unwrap().source_preview_snapshot();
    const PIXELS: u64 = 4 * 4 * 4;
    assert_eq!(before.cache_entries, 3);
    assert_eq!(before.resident_bytes, 3 * PIXELS);
    assert_eq!(before.conversion_bytes, 3 * PIXELS);
    assert_eq!(before.native_bytes, PIXELS);
    let running_allowance = before.host_remaining;
    assert!(controller.lock().unwrap().start_fuse());
    assert!(controller.lock().unwrap().job_running());

    controller
        .lock()
        .unwrap()
        .set_images_viewport_height(3.0 * IMAGE_LIST_ROW_HEIGHT);
    focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
    let after = controller.lock().unwrap().source_preview_snapshot();
    assert_eq!(after.native_bytes, 3 * PIXELS);
    assert_eq!(
        after.host_remaining,
        after
            .configured_cap
            .saturating_sub(after.cache_bytes)
            .saturating_sub(after.native_bytes),
        "the snapshot reports current free space; the already-started worker retains its start allowance"
    );
    assert!(
        after
            .resident_bytes
            .saturating_add(after.native_bytes)
            .saturating_add(running_allowance)
            <= after.configured_cap,
        "the live worker and every actual retained source/native buffer fit the configured cap"
    );
}

#[test]
fn an_idle_tab_cannot_schedule_source_previews_while_another_tab_processes() {
    let mut controller = controller_with_timed_frames("preview_global_job_guard", 4);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.set_images_viewport_height(IMAGE_LIST_ROW_HEIGHT);

    let other = tree("preview_global_job_guard_second_tab");
    for name in [
        "other-00.tif",
        "other-01.tif",
        "other-02.tif",
        "other-03.tif",
    ] {
        write_timed(&other, name, Some("2026:08:29 10:00:00"));
    }
    assert!(matches!(
        common::open_and_settle(&mut controller, &[other]),
        OpenOutcome::Opened(_)
    ));
    controller.select_project(0);
    assert!(controller.start_fuse());
    assert!(controller.any_job_running());

    controller.select_project(1);
    controller.set_images_viewport_height(3.0 * IMAGE_LIST_ROW_HEIGHT + 0.5);
    controller.images_viewport_scrolled(IMAGE_LIST_ROW_HEIGHT + 0.25);
    let snapshot = controller.source_preview_snapshot();
    assert_eq!(snapshot.scheduled, 0);
    assert_eq!(snapshot.admission_bytes, 0);
}

fn settle_to_stacking(controller: &mut AppController, timeout: Duration) {
    let start = Instant::now();
    loop {
        if controller.settle_job().is_some() {
            break;
        }
        if !job::is_live(&controller.job_view().state) {
            break;
        }
        assert!(
            start.elapsed() < timeout,
            "job did not settle within {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // A commit now auto-enters Editor on the viewed tab; this file's tests
    // are about Stacking-mode frame curation, so back out to a known
    // baseline (`controller_in_editor_mode` still enters Editor itself,
    // right after this call, for the few tests that want it).
    controller.set_mode(ShellMode::Stacking);
}

/// Seals a project directly (no real fuse) over `sources`, returning its
/// `.ffp` path -- reuses `entry.rs`'s sealing helper, widened to take real
/// sources so the reopened list has rows to show.
fn seal_project_with_sources(dir: &Path, sources: &[PathBuf]) -> PathBuf {
    use focusforge_core::io::{Rect, TiffSpec, TiffWriter};
    use focusforge_core::params::ParamValues;
    use focusforge_core::project::{Metrics, SealRequest, seal};
    use focusforge_core::zmap::{ZMapInfo, ZMapWriter};

    std::fs::create_dir_all(dir).unwrap();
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
    .unwrap();
    writer.write_tile(full, &[0u16; 4 * 4 * 3]).unwrap();
    writer.finish().unwrap();

    let mut map = ZMapWriter::create(
        &zmap,
        ZMapInfo::new(4, 4, sources.len().max(1) as u32).unwrap(),
    )
    .unwrap();
    map.write_tile(full, &[0u16; 4 * 4]).unwrap();
    map.finish().unwrap();

    let project_path = dir.join("test.ffp");
    seal(SealRequest {
        project_path: &project_path,
        staged_composite: &composite,
        staged_zmap: &zmap,
        sources,
        algorithm: "laplacian",
        params: &ParamValues::new(),
        align: None,
        registration: focusforge_core::align::Registration::default(),
        composite_description: "staged".to_string(),
        label: None,
        metrics: Metrics::default(),
    })
    .expect("a project with real sources must seal");
    project_path
}

// ---------------------------------------------------------------------
// The list itself.
// ---------------------------------------------------------------------

#[test]
fn list_shows_every_frame() {
    let controller = controller_with_timed_frames("list_shows_every_frame", 4);
    let panel = controller.images_panel();
    assert_eq!(panel.rows.len(), 4);
    for (i, row) in panel.rows.iter().enumerate() {
        assert_eq!(row.name, format!("{i:02}.tif"));
        assert_eq!(
            row.trailing_text, "10:00:00",
            "the row shows the time of day, not the full date"
        );
        assert!(!row.excluded);
        assert!(!row.unresolved);
    }
    assert_eq!(panel.header_count, 4);
}

#[test]
fn a_directory_with_a_prior_fuses_own_outputs_lists_only_its_real_frames() {
    let root = tree("directory_with_prior_outputs");
    for i in 0..3 {
        write_timed(&root, &format!("{i:02}.tif"), Some("2026:08:29 10:00:00"));
    }
    // A prior fuse's own outputs, sitting beside the sources exactly as a
    // real one leaves them -- never real TIFF content, since nothing here
    // reads it.
    std::fs::write(
        root.join(focusforge_core::io::COMPOSITE_FILENAME),
        b"a prior fuse's own composite",
    )
    .unwrap();
    std::fs::write(
        root.join(focusforge_core::io::ZMAP_FILENAME),
        b"a prior fuse's own zmap",
    )
    .unwrap();

    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root]),
        OpenOutcome::Opened(_)
    ));
    let panel = controller.images_panel();
    assert_eq!(
        panel.rows.len(),
        3,
        "the project's own prior outputs must not be listed as frames"
    );
    for row in &panel.rows {
        assert_ne!(row.name, focusforge_core::io::COMPOSITE_FILENAME);
        assert_ne!(row.name, focusforge_core::io::ZMAP_FILENAME);
    }
    assert_eq!(panel.header_count, 3);
}

#[test]
fn absent_capture_time_is_shown_as_absent() {
    let root = tree("absent_capture_time");
    write_timed(&root, "00.tif", Some("2026:08:29 10:00:00"));
    write_timed(&root, "01.tif", None);
    let mut controller = AppController::new();
    // An untimed frame beside a timed one proposes two groups (one timed,
    // one `Untimed` signal) -- answer straight back into a single project,
    // the same as a user choosing "One project" would.
    match common::open_and_settle(&mut controller, &[root]) {
        OpenOutcome::Opened(_) => {}
        OpenOutcome::Question(_, _) => {
            common::answer_and_settle(&mut controller, OpenAs::OneProject);
        }
        OpenOutcome::Mismatch(_) => panic!("opening a folder must never raise a mismatch"),
        OpenOutcome::Refused(_) => panic!("opening two tiny synthetic frames must not be refused"),
    }
    let panel = controller.images_panel();
    assert_eq!(panel.rows[0].trailing_text, "10:00:00");
    assert_eq!(panel.rows[1].trailing_text, "", "no fabricated time");
    // `ImagesModel` names every field it has -- there is no collective note
    // field to omit.
    let ImagesModel {
        rows: _,
        header_count: _,
        header_excluded: _,
    } = panel;
}

#[test]
fn rows_carry_the_frame_position_and_the_time_of_day() {
    let root = tree("position_text");
    write_timed(&root, "00.tif", Some("2026:08:29 10:00:00"));
    write_timed(&root, "01.tif", None);
    let mut controller = AppController::new();
    match common::open_and_settle(&mut controller, &[root]) {
        OpenOutcome::Opened(_) => {}
        OpenOutcome::Question(_, _) => {
            common::answer_and_settle(&mut controller, OpenAs::OneProject);
        }
        OpenOutcome::Mismatch(_) => panic!("opening a folder must never raise a mismatch"),
        OpenOutcome::Refused(_) => panic!("opening two tiny synthetic frames must not be refused"),
    }

    let panel = controller.images_panel();
    assert_eq!(panel.rows[0].trailing_text, "10:00:00");
    assert_eq!(panel.rows[0].frame, Some(0));
    assert_eq!(panel.rows[1].frame, Some(1));
}

#[test]
fn rows_carry_no_index() {
    // `ImageRow` names every field it has; a frame row's position is the
    // explicit `frame`, never the row's place in the list.
    let controller = controller_with_timed_frames("rows_carry_no_index", 3);
    let panel = controller.images_panel();
    for row in &panel.rows {
        // Exhaustive: if `ImageRow` ever grows another field, this
        // destructure stops compiling.
        let ImageRow {
            kind: _,
            frame: _,
            key: _,
            method: _,
            strokes: _,
            badges: _,
            reasons: _,
            collapsed: _,
            top: _,
            height: _,
            path: _,
            chip: _,
            name: _,
            trailing_text: _,
            excluded: _,
            unresolved: _,
            selected: _,
        } = row;
    }
}

// ---------------------------------------------------------------------
// Selection: exactly one frame selected, a position rather than an
// identity, driving the left canvas pane.
// ---------------------------------------------------------------------

/// The selected position, the path the canvas is fed and the panel's own
/// `selected` flags are one value -- never index 0, the last row instead.
#[test]
fn frame_selection_drives_left_pane() {
    let mut controller =
        controller_with_frames_from("mantis-64", "frame_selection_drives_left_pane", 3);
    let last = 2;
    controller.select_frame(last);

    let path = controller
        .selected_frame_path()
        .expect("a tab is open with frames to select");
    assert_eq!(path.file_name().unwrap().to_str().unwrap(), "02.tif");
    assert_eq!(controller.frame_pane_label(), "02.tif");

    let panel = controller.images_panel();
    for (i, row) in panel.rows.iter().enumerate() {
        assert_eq!(
            row.selected,
            i == last,
            "row {i}'s selected flag must match the position picked, not index 0"
        );
    }
}

/// One row carries `selected` after open, after removing the selected row,
/// after removing down to the list's last remaining row, and after the
/// post-run re-seed -- never zero, never two. Seeding a first-excluded set
/// skips the excluded position, checked directly against the seed function
/// tab creation and the post-run re-seed both call.
#[test]
fn selection_is_always_exactly_one() {
    assert_eq!(
        focusforge_gui::images::first_included(&[true, false, false]),
        1,
        "seeding must skip an excluded first frame"
    );

    fn selected_count(controller: &AppController) -> usize {
        controller
            .images_panel()
            .rows
            .iter()
            .filter(|r| r.selected)
            .count()
    }

    let mut controller = controller_with_timed_frames("selection_always_one", 3);
    assert_eq!(selected_count(&controller), 1, "after open");

    controller.select_frame(1);
    controller.remove_frame(1);
    assert_eq!(
        selected_count(&controller),
        1,
        "after removing the selected row"
    );

    // Down to the last remaining row: select it, then remove it.
    let last = controller.images_panel().rows.len() - 1;
    controller.select_frame(last);
    controller.remove_frame(last);
    assert_eq!(
        selected_count(&controller),
        1,
        "after removing the selected row when it was the list's last row"
    );

    // The post-run re-seed: a second fuse must land exactly one selected
    // row again, regardless of what was selected before it started.
    let mut controller = controller_with_frames("selection_always_one_run", 3);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    controller.select_frame(2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    assert_eq!(selected_count(&controller), 1, "after the post-run re-seed");
    assert!(
        common::frame_rows(&controller)[0].selected,
        "the re-seed lands on the first included frame"
    );
}

/// Selection is a position, not an identity: the same frame stays selected
/// across a manual reorder that moves it, and across removing a frame that
/// now sits above it.
#[test]
fn selection_survives_reorder_and_remove() {
    let mut controller = controller_with_timed_frames("selection_survives", 4);
    controller.select_frame(2);
    let selected_name = controller.frame_pane_label();
    assert_eq!(selected_name, "02.tif");

    // A manual drag from below the selection to above it.
    controller.move_frame(3, 0);
    assert_eq!(
        controller.frame_pane_label(),
        selected_name,
        "the same frame stays selected across a reorder"
    );

    let panel = controller.images_panel();
    let selected_pos = panel.rows.iter().position(|r| r.selected).unwrap();
    assert!(
        selected_pos > 0,
        "the reorder must have left at least one row above the selection"
    );

    // Removing a frame above the (moved) selection.
    controller.remove_frame(0);
    assert_eq!(
        controller.frame_pane_label(),
        selected_name,
        "the same frame stays selected across removing a frame above it"
    );
}

#[test]
fn confirming_a_reorder_keeps_the_selected_source_visible() {
    let mut controller = controller_with_frames("confirmed_reorder_selection_visibility", 3);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    controller.set_images_viewport_height(10.0);
    controller.select_frame(0);
    controller.images_viewport_scrolled(0.0);

    controller.move_frame(0, 2);
    assert!(
        controller.pending_frame_change().is_some(),
        "a checkpoint still requires confirmation before reordering"
    );
    assert!(
        controller.confirm_frame_change(),
        "confirmation applies the deferred reorder and starts the replacement run"
    );
    assert_eq!(controller.frame_pane_label(), "00.tif");
    assert!(
        frame_row_visible(&controller, 2),
        "confirmation keeps the moved selected source visible"
    );
    settle_to_stacking(&mut controller, Duration::from_secs(120));
}

// ---------------------------------------------------------------------
// Exclude: reversible, changes no index, counted.
// ---------------------------------------------------------------------

#[test]
fn exclude_does_not_repoint_indices() {
    let mut controller = controller_with_timed_frames("exclude_no_repoint", 4);
    let before = controller.images_panel();
    controller.toggle_frame_excluded(1);
    let after = controller.images_panel();

    assert_eq!(after.rows.len(), before.rows.len());
    for i in [0usize, 2, 3] {
        assert_eq!(
            after.rows[i].chip, before.rows[i].chip,
            "row {i}'s legend colour must not move"
        );
        assert_eq!(after.rows[i].name, before.rows[i].name);
    }
    assert!(!before.rows[1].excluded);
    assert!(after.rows[1].excluded);
}

#[test]
fn exclude_is_reversible_and_counted() {
    let mut controller = controller_with_timed_frames("exclude_reversible", 3);
    assert_eq!(controller.images_panel().header_count, 3);
    assert_eq!(controller.images_panel().header_excluded, Some(0));

    controller.toggle_frame_excluded(0);
    assert_eq!(controller.images_panel().header_count, 3);
    assert_eq!(controller.images_panel().header_excluded, Some(1));
    assert!(controller.images_panel().rows[0].excluded);

    controller.toggle_frame_excluded(0);
    assert_eq!(controller.images_panel().header_count, 3);
    assert_eq!(controller.images_panel().header_excluded, Some(0));
    assert!(!controller.images_panel().rows[0].excluded);
}

// ---------------------------------------------------------------------
// Add/reorder/remove: free before a checkpoint, gated once one exists.
// ---------------------------------------------------------------------

#[test]
fn curating_is_free_before_the_first_fuse() {
    let mut controller = controller_with_timed_frames("curating_is_free", 3);
    assert_eq!(controller.checkpoint_count(), Some(0));

    let extra = write_timed(&tree("curating_is_free_extra"), "extra.tif", None);
    common::add_and_settle(&mut controller, &[extra]).expect("the add must not refuse");
    assert!(controller.pending_frame_change().is_none());
    assert_eq!(controller.images_panel().rows.len(), 4);

    controller.move_frame(0, 3);
    assert!(controller.pending_frame_change().is_none());

    controller.remove_frame(0);
    assert!(controller.pending_frame_change().is_none());
    assert_eq!(controller.images_panel().rows.len(), 3);
}

#[test]
fn frame_set_change_warns_with_a_count() {
    let mut controller = controller_with_frames("frame_set_change_warns", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.checkpoint_count(), Some(1));

    controller.remove_frame(0);
    let warning = controller
        .pending_frame_change()
        .expect("a checkpoint already exists, so removing must warn first");
    assert!(
        english(&warning.body).contains('1'),
        "the warning must state the count"
    );
    // Nothing applied yet.
    assert_eq!(common::frame_rows(&controller).len(), 2);
}

#[test]
fn add_and_reorder_offer_a_new_project_with_the_same_settings() {
    let mut controller = controller_with_frames("add_reorder_new_project", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));

    let extra = write_timed(&tree("add_reorder_extra"), "extra.tif", None);
    common::add_and_settle(&mut controller, &[extra]).expect("the add must not refuse");
    let add_warning = controller.pending_frame_change().unwrap();
    assert!(add_warning.new_project_button);
    assert!(!add_warning.exclude_instead_button);
    controller.cancel_frame_change();

    controller.move_frame(0, 1);
    let move_warning = controller.pending_frame_change().unwrap();
    assert!(move_warning.new_project_button);
    assert!(!move_warning.exclude_instead_button);
}

// tier: mantis-64; layer: GUI controller
#[test]
fn sorting_by_name_after_a_checkpoint_asks_about_name() {
    let mut controller = controller_with_frames("sort_by_name_asks_about_name", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    let names = |controller: &AppController| -> Vec<String> {
        controller
            .images_panel()
            .rows
            .iter()
            .map(|row| row.name.clone())
            .collect()
    };
    let before = names(&controller);

    controller.set_frame_sort(FrameSort::Name);
    let warning = controller
        .pending_frame_change()
        .expect("sorting a checkpointed project raises the question");
    assert_eq!(english(&warning.title), "Sort by name and fuse again?");

    controller.cancel_frame_change();
    assert!(controller.pending_frame_change().is_none());
    assert_eq!(names(&controller), before);
}

#[test]
fn confirm_button_is_not_the_default() {
    let mut controller = controller_with_frames("confirm_not_default", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));

    controller.remove_frame(0);
    let warning = controller.pending_frame_change().unwrap();
    assert_eq!(warning.default_button, DefaultButton::Cancel);

    let before = controller.images_panel().rows.len();
    controller.cancel_frame_change();
    assert!(controller.pending_frame_change().is_none());
    assert_eq!(
        controller.images_panel().rows.len(),
        before,
        "Cancel leaves the project untouched"
    );
}

#[test]
fn confirming_a_pending_change_applies_it_and_re_fuses() {
    let mut controller = controller_with_frames("confirm_applies", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.checkpoint_count(), Some(1));

    controller.remove_frame(0);
    assert!(controller.pending_frame_change().is_some());
    assert!(controller.confirm_frame_change());
    assert!(controller.pending_frame_change().is_none());
    assert_eq!(common::frame_rows(&controller).len(), 1);
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    assert_eq!(
        controller.checkpoint_count(),
        Some(2),
        "confirming appends, never discards"
    );
}

// ---------------------------------------------------------------------
// Additive import: duplicate identity by content, replace/keep/cancel.
// ---------------------------------------------------------------------

/// [`controller_with_frames_from`], opened twice over two fresh trees, both
/// stacking-mode tabs -- the second one active, as any newly opened tab is.
fn controller_with_two_projects(name: &str) -> AppController {
    let root_a = tree(&format!("{name}_a"));
    for i in 0..2 {
        copy_frame(&root_a, &format!("{i:02}.tif"), i);
    }
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root_a]),
        OpenOutcome::Opened(_)
    ));
    let root_b = tree(&format!("{name}_b"));
    for i in 0..2 {
        copy_frame(&root_b, &format!("{i:02}.tif"), i);
    }
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root_b]),
        OpenOutcome::Opened(_)
    ));
    controller
}

#[test]
fn import_of_a_renamed_copy_is_a_conflict_by_content() {
    let mut controller = controller_with_frames("import_conflict_by_content", 2);
    let extra_dir = tree("import_conflict_by_content_extra");
    copy_frame(&extra_dir, "renamed.tif", 0);

    common::add_and_settle(&mut controller, &[extra_dir.join("renamed.tif")])
        .expect("the add must not refuse");

    let warning = controller
        .pending_frame_change()
        .expect("a content-identical file must ask before replacing");
    assert!(
        english(&warning.body).contains("00.tif"),
        "names the existing conflicting frame, not the incoming one"
    );
    assert_eq!(
        controller.images_panel().rows.len(),
        2,
        "nothing applied yet"
    );
}

#[test]
fn import_of_a_different_frame_under_an_existing_name_is_not_a_conflict() {
    let mut controller = controller_with_frames("import_same_name_diff_content", 2);
    let extra_dir = tree("import_same_name_diff_content_extra");
    copy_frame(&extra_dir, "00.tif", 2);

    common::add_and_settle(&mut controller, &[extra_dir.join("00.tif")])
        .expect("the add must not refuse");

    assert!(
        controller.pending_frame_change().is_none(),
        "a same-named, different-content file is not a conflict"
    );
    assert_eq!(
        controller.images_panel().rows.len(),
        3,
        "the new file was added, not merged into the existing row"
    );
}

#[test]
fn import_collapses_identical_incoming_copies_into_one_row() {
    let mut controller = controller_with_frames("import_collapse_incoming", 2);
    let extra_dir = tree("import_collapse_incoming_extra");
    copy_frame(&extra_dir, "copy-a.tif", 2);
    copy_frame(&extra_dir, "copy-b.tif", 2);

    common::add_and_settle(
        &mut controller,
        &[extra_dir.join("copy-a.tif"), extra_dir.join("copy-b.tif")],
    )
    .expect("the add must not refuse");

    assert!(controller.pending_frame_change().is_none());
    assert_eq!(
        controller.images_panel().rows.len(),
        3,
        "two identical incoming files add one row, not two"
    );
}

#[test]
fn import_replace_puts_the_new_file_at_the_same_position_and_keeps_exclusion() {
    let mut controller = controller_with_frames("import_replace_position", 2);
    controller.toggle_frame_excluded(0);
    assert!(controller.images_panel().rows[0].excluded);

    let extra_dir = tree("import_replace_position_extra");
    copy_frame(&extra_dir, "renamed-00.tif", 0);
    copy_frame(&extra_dir, "new.tif", 2);

    common::add_and_settle(
        &mut controller,
        &[extra_dir.join("renamed-00.tif"), extra_dir.join("new.tif")],
    )
    .expect("the add must not refuse");
    assert!(controller.pending_frame_change().is_some());

    assert!(
        !controller.confirm_frame_change(),
        "the duplicate question's own confirm never re-fuses directly"
    );
    assert!(controller.pending_frame_change().is_none());

    let panel = controller.images_panel();
    assert_eq!(panel.rows.len(), 3, "one replace in place, one new row");
    assert_eq!(
        panel.rows[0].name, "renamed-00.tif",
        "the replacement lands at the same position"
    );
    assert!(
        panel.rows[0].excluded,
        "a replaced excluded frame stays excluded"
    );
}

#[test]
fn import_keep_existing_retains_the_conflict_and_still_adds_new_frames() {
    let mut controller = controller_with_frames("import_keep_existing", 2);
    let extra_dir = tree("import_keep_existing_extra");
    copy_frame(&extra_dir, "renamed.tif", 0);
    copy_frame(&extra_dir, "new.tif", 2);

    common::add_and_settle(
        &mut controller,
        &[extra_dir.join("renamed.tif"), extra_dir.join("new.tif")],
    )
    .expect("the add must not refuse");
    let existing_name = controller.images_panel().rows[0].name.clone();

    assert!(controller.keep_existing());
    assert!(controller.pending_frame_change().is_none());

    let panel = controller.images_panel();
    assert_eq!(
        panel.rows.len(),
        3,
        "the new frame is added even when the conflict is declined"
    );
    assert_eq!(
        panel.rows[0].name, existing_name,
        "the existing frame is untouched"
    );
}

#[test]
fn import_cancel_leaves_the_project_unchanged() {
    let mut controller = controller_with_frames("import_cancel", 2);
    let before = controller.images_panel();

    let extra_dir = tree("import_cancel_extra");
    copy_frame(&extra_dir, "renamed.tif", 0);
    copy_frame(&extra_dir, "new.tif", 2);

    common::add_and_settle(
        &mut controller,
        &[extra_dir.join("renamed.tif"), extra_dir.join("new.tif")],
    )
    .expect("the add must not refuse");
    assert!(controller.pending_frame_change().is_some());

    controller.cancel_frame_change();
    assert!(controller.pending_frame_change().is_none());
    assert_eq!(
        controller.images_panel(),
        before,
        "cancelling changes nothing"
    );
}

#[test]
fn import_all_declined_opens_no_checkpoint_warning_and_starts_no_run() {
    let mut controller = controller_with_frames("import_all_declined", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.checkpoint_count(), Some(1));

    let extra_dir = tree("import_all_declined_extra");
    copy_frame(&extra_dir, "renamed.tif", 0);

    common::add_and_settle(&mut controller, &[extra_dir.join("renamed.tif")])
        .expect("the add must not refuse");
    assert!(controller.pending_frame_change().is_some());

    assert!(
        controller.keep_existing(),
        "declining the only conflict resolves to nothing"
    );
    assert!(
        controller.pending_frame_change().is_none(),
        "an empty resolved change never opens the checkpoint warning"
    );
    assert_eq!(controller.checkpoint_count(), Some(1), "no run started");
}

#[test]
fn import_of_the_same_paths_accepted_resolves_to_nothing_and_never_re_fuses() {
    let mut controller = controller_with_frames("import_same_paths_accepted", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.checkpoint_count(), Some(1));

    let same_path = controller
        .selected_frame_path()
        .expect("a frame is always selected");

    common::add_and_settle(&mut controller, &[same_path]).expect("the add must not refuse");
    assert!(
        controller.pending_frame_change().is_some(),
        "re-dropping the very same file still asks first"
    );

    assert!(
        !controller.confirm_frame_change(),
        "a resolved-to-nothing import never re-fuses"
    );
    assert!(controller.pending_frame_change().is_none());
    assert_eq!(controller.checkpoint_count(), Some(1), "no run started");
    assert_eq!(common::frame_rows(&controller).len(), 2, "nothing changed");
}

#[test]
fn import_with_a_checkpoint_shows_the_duplicate_question_before_the_add_warning() {
    let mut controller = controller_with_frames("import_checkpoint_order", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.checkpoint_count(), Some(1));

    let extra_dir = tree("import_checkpoint_order_extra");
    copy_frame(&extra_dir, "renamed.tif", 0);
    copy_frame(&extra_dir, "new.tif", 2);

    common::add_and_settle(
        &mut controller,
        &[extra_dir.join("renamed.tif"), extra_dir.join("new.tif")],
    )
    .expect("the add must not refuse");

    let duplicate = controller
        .pending_frame_change()
        .expect("the duplicate question comes first");
    assert!(
        duplicate.keep_existing_button,
        "this is the duplicate question, not the add warning"
    );

    assert!(
        !controller.confirm_frame_change(),
        "the duplicate question's own confirm never re-fuses directly"
    );
    let add_warning = controller
        .pending_frame_change()
        .expect("a checkpoint exists, so the ordinary add warning follows");
    assert!(
        !add_warning.keep_existing_button,
        "the add warning follows the duplicate question, and is not it"
    );
    assert!(add_warning.new_project_button);
}

#[test]
fn import_settled_after_a_tab_switch_lands_on_neither_tab() {
    let mut controller = controller_with_two_projects("import_after_tab_switch");
    assert_eq!(controller.active_project(), Some(1));

    let extra_dir = tree("import_after_tab_switch_extra");
    copy_frame(&extra_dir, "new.tif", 2);
    let handle = controller
        .add_frames(&[extra_dir.join("new.tif")])
        .expect("the add must not refuse")
        .expect("adding a real frame spawns a worker");
    handle.join().expect("the import worker did not panic");

    // The scan targeted tab 1; switch away from it before it settles.
    controller.select_project(0);
    controller.settle_import();

    assert_eq!(
        controller.images_panel().rows.len(),
        2,
        "tab 0 never asked for this import"
    );
    controller.select_project(1);
    assert_eq!(
        controller.images_panel().rows.len(),
        2,
        "the scan's own tab is no longer active, so it is discarded too"
    );
}

#[test]
fn import_settled_after_a_frame_was_removed_meanwhile_changes_nothing() {
    let mut controller = controller_with_frames("import_after_frame_removed", 2);

    let extra_dir = tree("import_after_frame_removed_extra");
    copy_frame(&extra_dir, "new.tif", 2);
    let handle = controller
        .add_frames(&[extra_dir.join("new.tif")])
        .expect("the add must not refuse")
        .expect("adding a real frame spawns a worker");
    handle.join().expect("the import worker did not panic");

    // The frame set moved on while the scan was in flight.
    controller.remove_frame(0);
    assert_eq!(controller.images_panel().rows.len(), 1);

    controller.settle_import();

    assert_eq!(
        controller.images_panel().rows.len(),
        1,
        "a scan over a since-changed frame list is discarded, not applied on top of it"
    );
    assert!(controller.pending_frame_change().is_none());
}

#[test]
fn import_wiring_shows_the_duplicate_question_and_keep_existing_button() {
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();

    let mut controller = controller_with_frames("import_wiring_duplicate", 2);
    let extra_dir = tree("import_wiring_duplicate_extra");
    copy_frame(&extra_dir, "renamed.tif", 0);
    common::add_and_settle(&mut controller, &[extra_dir.join("renamed.tif")])
        .expect("the add must not refuse");
    assert!(controller.pending_frame_change().is_some());

    let controller = Arc::new(Mutex::new(controller));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    // The bridge's sink needs a running event loop; a queue drained after
    // the callback stands in for its `ShellEvent::ImagesChanged` push.
    let queued = Arc::new(Mutex::new(Vec::new()));
    controller.lock().unwrap().set_sink(Arc::new({
        let queued = queued.clone();
        move |e| queued.lock().unwrap().push(e)
    }));
    app.global::<Shell>().set_project_loaded(true);
    focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());

    assert!(app.global::<Shell>().get_frame_warning_open());
    assert!(
        app.global::<Shell>()
            .get_frame_warning_body()
            .contains("00.tif")
    );
    assert_eq!(
        app.global::<Shell>().get_frame_warning_secondary_label(),
        "Keep existing"
    );

    app.global::<Shell>()
        .invoke_frame_warning_secondary_pressed();
    if std::mem::take(&mut *queued.lock().unwrap())
        .contains(&focusforge_gui::ShellEvent::ImagesChanged)
    {
        focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
    }
    assert!(
        !app.global::<Shell>().get_frame_warning_open(),
        "Keep existing closes the question even when it adds nothing"
    );

    let c = controller.lock().unwrap();
    assert!(
        c.pending_frame_change().is_none(),
        "Keep existing must clear the question"
    );
    assert_eq!(
        c.images_panel().rows.len(),
        2,
        "no new frame in this import, so nothing is added either"
    );
}

/// A mixed drop -- one renamed copy of an existing frame plus one new frame
/// -- answered by clicking the dialog's own "Keep existing" button in a real
/// window. The bridge's sink is swapped for a queue drained after the click,
/// standing in for the running event loop's `ShellEvent::ImagesChanged` push.
#[test]
fn import_wiring_keep_existing_click_adds_the_new_frame_and_closes_the_question() {
    use focusforge_gui::ShellEvent;
    use i_slint_backend_testing::ElementQuery;
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::{ComponentHandle, Model};
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));

    let mut controller = controller_with_frames("import_wiring_keep_click", 2);
    let extra_dir = tree("import_wiring_keep_click_extra");
    copy_frame(&extra_dir, "renamed.tif", 0);
    copy_frame(&extra_dir, "new.tif", 2);
    common::add_and_settle(
        &mut controller,
        &[extra_dir.join("renamed.tif"), extra_dir.join("new.tif")],
    )
    .expect("the add must not refuse");

    let controller = Arc::new(Mutex::new(controller));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    let queued = Arc::new(Mutex::new(Vec::new()));
    controller.lock().unwrap().set_sink(Arc::new({
        let queued = queued.clone();
        move |e| queued.lock().unwrap().push(e)
    }));
    app.global::<Shell>().set_project_loaded(true);
    focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    assert!(app.global::<Shell>().get_frame_warning_open());

    let button = ElementQuery::from_root(&app)
        .match_predicate(|e| e.accessible_label().as_deref() == Some("Keep existing"))
        .find_first()
        .expect("the duplicate question shows a Keep existing button");
    let at = element_center(&button);
    app.window().dispatch_event(WindowEvent::PointerPressed {
        position: at,
        button: PointerEventButton::Left,
    });
    app.window().dispatch_event(WindowEvent::PointerReleased {
        position: at,
        button: PointerEventButton::Left,
    });
    if std::mem::take(&mut *queued.lock().unwrap()).contains(&ShellEvent::ImagesChanged) {
        focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
    }

    assert!(
        !app.global::<Shell>().get_frame_warning_open(),
        "Keep existing closes the question"
    );
    assert_eq!(
        app.global::<Shell>().get_images_rows().row_count(),
        3,
        "the new frame is added even though the conflict is declined"
    );
}

// ---------------------------------------------------------------------
// Sorting and manual order.
// ---------------------------------------------------------------------

#[test]
fn sort_menu_has_two_entries() {
    // Exhaustive, no wildcard arm: a third `FrameSort` variant would stop
    // this file compiling, not just fail a runtime assertion.
    fn label(sort: FrameSort) -> &'static str {
        match sort {
            FrameSort::Name => "Name",
            FrameSort::CaptureTime => "Capture time",
        }
    }
    assert_eq!(label(FrameSort::Name), "Name");
    assert_eq!(label(FrameSort::CaptureTime), "Capture time");
}

#[test]
fn manual_order_clears_the_sort_selection() {
    let mut controller = controller_with_timed_frames("manual_order_clears_sort", 3);
    controller.set_frame_sort(FrameSort::Name);
    assert_eq!(controller.frame_sort(), Some(FrameSort::Name));

    controller.move_frame(0, 2);
    assert_eq!(
        controller.frame_sort(),
        None,
        "a manual drag leaves neither entry checked"
    );
}

// ---------------------------------------------------------------------
// Stacking-mode-only.
// ---------------------------------------------------------------------

/// [`controller_with_frames_from`] over `mantis-64`, fused once and switched
/// into editor mode through `set_mode`, the same path the mode switch takes.
fn controller_in_editor_mode(name: &str) -> AppController {
    let mut controller = controller_with_frames_from("mantis-64", name, 3);
    // An algorithm that always converges keeps the fuse out of the test.
    controller.set_align_algorithm("dummy-align");
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    assert!(
        controller.set_mode(ShellMode::Editor),
        "a fused tab enters editor mode"
    );
    controller
}

#[test]
fn mutations_are_stacking_mode_only() {
    let mut controller = controller_in_editor_mode("mutations_stacking_only");

    let before = controller.images_panel();
    controller.toggle_frame_excluded(0);
    controller.remove_frame(0);
    controller.move_frame(0, 1);
    controller.set_frame_sort(FrameSort::Name);
    let _ = controller.add_frames(&[PathBuf::from("/tmp/does-not-matter.tif")]);
    assert_eq!(
        controller.images_panel(),
        before,
        "no mutation reaches the model outside stacking mode"
    );
    assert!(controller.pending_frame_change().is_none());
}

#[test]
fn mutations_are_refused_while_this_tabs_job_is_running() {
    let mut controller = controller_with_frames("mutations_refused_during_job", 3);
    assert!(controller.start_fuse());
    assert!(controller.job_running());

    let before = controller.images_panel();
    controller.toggle_frame_excluded(0);
    controller.remove_frame(0);
    controller.move_frame(0, 1);
    controller.set_frame_sort(FrameSort::Name);
    let _ = controller.add_frames(&[PathBuf::from("/tmp/does-not-matter.tif")]);
    controller.frame_drag_pointer(0, PointerKind::Down, 0.0);
    assert_eq!(
        controller.images_panel(),
        before,
        "no mutation reaches the model while this tab's own job is running"
    );
    assert!(controller.pending_frame_change().is_none());
    assert_eq!(
        controller.dragging_row(),
        None,
        "a drag must not even start while the job is running"
    );

    controller.cancel_fuse();
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    assert!(!controller.work_pending(), "the cancelled run left no work");
}

// ---------------------------------------------------------------------
// The `Opened` half of the list.
// ---------------------------------------------------------------------

#[test]
fn a_reopened_project_lists_its_sources() {
    let dir = tree("reopened_lists_sources");
    let source_dir = tree("reopened_lists_sources_frames");
    let sources: Vec<PathBuf> = (0..3)
        .map(|i| {
            write_timed(
                &source_dir,
                &format!("{i:02}.tif"),
                Some("2026:08:29 10:00:00"),
            )
        })
        .collect();
    let project_path = seal_project_with_sources(&dir, &sources);

    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[project_path]),
        OpenOutcome::Opened(_)
    ));
    let rows = common::frame_rows(&controller);
    assert_eq!(rows.len(), 3);
    for row in &rows {
        assert!(!row.unresolved);
    }
}

#[test]
fn an_unreachable_source_renders_greyed() {
    let dir = tree("reopened_unreachable_source");
    let source_dir = tree("reopened_unreachable_source_frames");
    let sources: Vec<PathBuf> = (0..2)
        .map(|i| {
            write_timed(
                &source_dir,
                &format!("{i:02}.tif"),
                Some("2026:08:29 10:00:00"),
            )
        })
        .collect();
    let project_path = seal_project_with_sources(&dir, &sources);
    std::fs::remove_file(&sources[0]).unwrap();

    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[project_path]),
        OpenOutcome::Opened(_)
    ));
    let rows = common::frame_rows(&controller);
    assert!(rows[0].unresolved);
    assert!(!rows[1].unresolved);
}

#[test]
fn a_sealed_tab_reads_as_having_a_checkpoint() {
    let mut controller = controller_with_frames("sealed_tab_checkpoint_gate", 2);
    assert_eq!(controller.checkpoint_count(), Some(0));
    controller.remove_frame(0);
    assert!(
        controller.pending_frame_change().is_none(),
        "no checkpoint exists yet, so removing must act immediately"
    );

    // A fresh controller over the same fixture frames, this time actually
    // fused -- the point already made above is that `Some(0)` gates nothing.
    let mut controller = controller_with_frames("sealed_tab_checkpoint_gate", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    controller.remove_frame(0);
    let warning = controller
        .pending_frame_change()
        .expect("a checkpoint now exists, so removing must warn");
    assert!(english(&warning.body).contains('1'));

    let project_path = save_to_proposed(&mut controller);
    let mut reopened = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut reopened, &[project_path]),
        OpenOutcome::Opened(_)
    ));
    reopened.remove_frame(0);
    let reopened_warning = reopened
        .pending_frame_change()
        .expect("the count read back from disk must gate the same way");
    assert!(english(&reopened_warning.body).contains('1'));
}

// ---------------------------------------------------------------------
// Row metadata: read when a source joins, then carried with it.
// ---------------------------------------------------------------------

fn row_names_and_times(controller: &AppController) -> Vec<(String, String)> {
    controller
        .images_panel()
        .rows
        .into_iter()
        .map(|r| (r.name, r.trailing_text))
        .collect()
}

fn owned_pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(name, time)| (name.to_string(), time.to_string()))
        .collect()
}

#[test]
fn sorting_by_capture_time_uses_the_cached_times() {
    let root = tree("images_sort_cached_times_frames");
    write_timed(&root, "a.tif", Some("2026:08:29 10:00:30"));
    write_timed(&root, "b.tif", Some("2026:08:29 10:00:10"));
    write_timed(&root, "c.tif", Some("2026:08:29 10:00:20"));
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&root)),
        OpenOutcome::Opened(_)
    ));
    controller.set_frame_sort(FrameSort::Name);
    std::fs::remove_dir_all(&root).unwrap();

    controller.set_frame_sort(FrameSort::CaptureTime);
    assert_eq!(
        row_names_and_times(&controller),
        owned_pairs(&[
            ("b.tif", "10:00:10"),
            ("c.tif", "10:00:20"),
            ("a.tif", "10:00:30"),
        ])
    );
}

#[test]
fn metadata_follows_the_source_through_reorder_and_remove() {
    let root = tree("images_meta_follows_source_frames");
    for i in 0..4 {
        write_timed(
            &root,
            &format!("{i:02}.tif"),
            Some(&format!("2026:08:29 10:00:0{i}")),
        );
    }
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&root)),
        OpenOutcome::Opened(_)
    ));
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::List,
        ..AppearanceSettings::default()
    });
    std::fs::remove_dir_all(&root).unwrap();

    controller.frame_drag_pointer(0, PointerKind::Down, 10.0);
    controller.frame_drag_pointer(0, PointerKind::Up, 10.0 + 2.0 * ROW_HEIGHT);
    controller.remove_frame(0);

    assert_eq!(
        row_names_and_times(&controller),
        owned_pairs(&[
            ("02.tif", "10:00:02"),
            ("00.tif", "10:00:00"),
            ("03.tif", "10:00:03"),
        ])
    );
}

#[test]
fn added_frames_bring_their_own_capture_time() {
    let mut controller = controller_with_timed_frames("images_added_frame_time", 2);
    let extra = write_timed(
        &tree("images_added_frame_time_extra"),
        "added.tif",
        Some("2026:08:29 10:00:07"),
    );
    common::add_and_settle(&mut controller, std::slice::from_ref(&extra))
        .expect("the frame imports");

    let rows = controller.images_panel().rows;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2].name, "added.tif");
    assert!(!rows[2].unresolved);
    assert_eq!(rows[2].trailing_text, "10:00:07");
}

#[test]
fn relinking_refreshes_the_rows_metadata() {
    let dir = tree("images_relink_project");
    let old_dir = tree("images_relink_old_sources");
    let sources: Vec<PathBuf> = (0..2)
        .map(|i| {
            write_timed(
                &old_dir,
                &format!("{i:02}.tif"),
                Some(&format!("2026:08:29 10:00:0{i}")),
            )
        })
        .collect();
    let project_path = seal_project_with_sources(&dir, &sources);
    // A relink is verified by content hash, so the moved frames are the
    // sealed ones, byte for byte.
    let new_dir = tree("images_relink_new_sources");
    for source in &sources {
        std::fs::copy(source, new_dir.join(source.file_name().unwrap())).unwrap();
    }
    std::fs::remove_dir_all(&old_dir).unwrap();

    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[project_path]),
        OpenOutcome::Opened(_)
    ));
    assert!(common::frame_rows(&controller).iter().all(|r| r.unresolved));

    // The open tab itself carries the `Frames missing` failure.
    let tab_id = controller.tab_id_at(0).expect("the opened tab");
    common::locate_and_settle(
        &mut controller,
        focusforge_gui::entry::LocateTarget::Tab(tab_id),
        new_dir,
    );
    let rows = common::frame_rows(&controller);
    assert!(rows.iter().all(|r| !r.unresolved), "{rows:?}");
    assert_eq!(
        rows.iter()
            .map(|r| r.trailing_text.as_str())
            .collect::<Vec<_>>(),
        vec!["10:00:00", "10:00:01"]
    );
}

#[test]
fn a_source_deleted_after_load_is_refused_on_fuse_then_shown_unresolved() {
    use std::sync::{Arc, Mutex};

    let mut controller = controller_with_timed_frames("images_deleted_after_load", 3);
    let events = Arc::new(Mutex::new(Vec::new()));
    controller.set_sink(Arc::new({
        let events = events.clone();
        move |event| events.lock().unwrap().push(event)
    }));
    std::fs::remove_file(
        PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join("images_deleted_after_load_frames")
            .join("01.tif"),
    )
    .unwrap();

    let row = &controller.images_panel().rows[1];
    assert!(!row.unresolved, "nothing polls the disk before use");
    assert_eq!(row.trailing_text, "10:00:00");

    assert!(!controller.start_fuse());
    let refusal = english(controller.last_refusal().expect("the fuse is refused"));
    assert!(
        refusal == "01.tif is missing. Put it back to fuse again.",
        "{refusal}"
    );
    let rows = controller.images_panel().rows;
    assert!(rows[1].unresolved);
    assert!(!rows[0].unresolved && !rows[2].unresolved);
    assert!(
        events
            .lock()
            .unwrap()
            .contains(&focusforge_gui::ShellEvent::ImagesChanged)
    );
}

// ---------------------------------------------------------------------
// The sort menu's own open/closed state and a source-row drag.
// ---------------------------------------------------------------------

#[test]
fn the_sort_menu_toggles_open_and_closed() {
    let mut controller = controller_with_timed_frames("sort_menu_toggles", 3);
    assert!(!controller.images_sort_menu_open());
    controller.toggle_images_sort_menu();
    assert!(controller.images_sort_menu_open());
    controller.toggle_images_sort_menu();
    assert!(!controller.images_sort_menu_open());
}

#[test]
fn selecting_a_sort_closes_the_menu() {
    let mut controller = controller_with_timed_frames("sort_menu_closes_on_pick", 3);
    controller.toggle_images_sort_menu();
    assert!(controller.images_sort_menu_open());
    controller.set_frame_sort(FrameSort::Name);
    assert!(!controller.images_sort_menu_open());
}

#[test]
fn dragging_reports_a_live_pixel_offset_clamped_to_the_list_bounds() {
    let mut controller = controller_with_list_frames("source_drag_live_offset", 4);
    assert_eq!(controller.drag_offset(), 0.0, "no drag yet");

    controller.frame_drag_pointer(0, PointerKind::Down, 10.0);
    assert_eq!(controller.drag_offset(), 0.0, "no movement since the press");

    controller.frame_drag_pointer(0, PointerKind::Move, 10.0 + 1.6 * ROW_HEIGHT);
    assert_eq!(
        controller.drag_offset(),
        1.6 * ROW_HEIGHT,
        "the offset follows the pointer continuously, not in whole-row steps"
    );

    // Row 0 dragged toward the end of a 4-row list cannot float past the
    // last row's own slot.
    controller.frame_drag_pointer(0, PointerKind::Move, 10.0 + 50.0 * ROW_HEIGHT);
    assert_eq!(controller.drag_offset(), 3.0 * ROW_HEIGHT);

    controller.frame_drag_pointer(0, PointerKind::Up, 10.0 + 50.0 * ROW_HEIGHT);
    assert_eq!(
        controller.drag_offset(),
        0.0,
        "the release clears the offset"
    );
}

#[test]
fn dragging_reports_its_live_landing_row() {
    let mut controller = controller_with_list_frames("source_drag_live_target", 4);
    assert_eq!(controller.drag_target_row(), None, "no drag yet");

    controller.frame_drag_pointer(0, PointerKind::Down, 10.0);
    assert_eq!(
        controller.drag_target_row(),
        Some(0),
        "releasing now would land it back where it started"
    );

    // The same halfway-point rounding `a_source_drag_moves_the_row_by_whole_row_steps`
    // proves against the release path.
    controller.frame_drag_pointer(0, PointerKind::Move, 10.0 + 1.6 * ROW_HEIGHT);
    assert_eq!(controller.drag_target_row(), Some(2));

    // Row 0 dragged toward the end of a 4-row list cannot target past the
    // last row.
    controller.frame_drag_pointer(0, PointerKind::Move, 10.0 + 50.0 * ROW_HEIGHT);
    assert_eq!(controller.drag_target_row(), Some(3));

    controller.frame_drag_pointer(0, PointerKind::Up, 10.0 + 50.0 * ROW_HEIGHT);
    assert_eq!(
        controller.drag_target_row(),
        None,
        "the release ends the drag"
    );
}

#[test]
fn presentation_switches_drag_and_scroll_geometry_without_reusing_list_height() {
    let mut controller = controller_with_timed_frames("presentation_drag_geometry", 4);
    controller.set_images_viewport_height(240.0);

    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.frame_drag_pointer(0, PointerKind::Down, 10.0);
    controller.frame_drag_pointer(0, PointerKind::Move, 10.0 + 1.6 * IMAGE_LIST_ROW_HEIGHT);
    assert_eq!(controller.drag_target_row(), Some(2));
    assert_eq!(controller.drag_offset(), 1.6 * IMAGE_LIST_ROW_HEIGHT);

    controller.set_source_presentation(SourcePresentation::Large);
    assert_eq!(
        controller.dragging_row(),
        None,
        "a geometry change cancels a live drag"
    );
    assert!(
        controller.images_viewport_scrolled(f32::MAX),
        "the large layout has scrollable content"
    );
    assert_eq!(controller.images_scroll_y(), 560.0);

    controller.frame_drag_pointer(0, PointerKind::Down, 10.0);
    controller.frame_drag_pointer(0, PointerKind::Move, 310.0);
    assert_eq!(controller.drag_target_row(), Some(2));
    assert_eq!(controller.drag_offset(), 300.0);

    controller.frame_drag_pointer(0, PointerKind::Up, 310.0);
    controller.select_frame(3);
    controller.set_source_presentation(SourcePresentation::List);
    assert_eq!(
        controller.images_scroll_y(),
        0.0,
        "the selected final List row remains visible after shrinking geometry"
    );
}

#[test]
fn a_source_drag_moves_the_row_by_whole_row_steps() {
    let mut controller = controller_with_list_frames("source_drag_moves_row", 4);
    let before: Vec<String> = controller
        .images_panel()
        .rows
        .iter()
        .map(|r| r.name.clone())
        .collect();
    assert_eq!(before, vec!["00.tif", "01.tif", "02.tif", "03.tif"]);

    controller.frame_drag_pointer(0, PointerKind::Down, 10.0);
    assert_eq!(controller.dragging_row(), Some(0));
    controller.frame_drag_pointer(0, PointerKind::Move, 10.0 + ROW_HEIGHT * 1.6);
    // A drag past the halfway point of the second row's own step commits to
    // moving two rows down once released.
    controller.frame_drag_pointer(0, PointerKind::Up, 10.0 + ROW_HEIGHT * 1.6);
    assert_eq!(controller.dragging_row(), None);

    let after: Vec<String> = controller
        .images_panel()
        .rows
        .iter()
        .map(|r| r.name.clone())
        .collect();
    assert_eq!(after, vec!["01.tif", "02.tif", "00.tif", "03.tif"]);
}

#[test]
fn releasing_a_source_drag_on_the_same_row_moves_nothing() {
    let mut controller = controller_with_list_frames("source_drag_no_move", 3);
    controller.frame_drag_pointer(1, PointerKind::Down, 5.0);
    controller.frame_drag_pointer(1, PointerKind::Up, 5.0 + ROW_HEIGHT * 0.2);
    let names: Vec<String> = controller
        .images_panel()
        .rows
        .iter()
        .map(|r| r.name.clone())
        .collect();
    assert_eq!(names, vec!["00.tif", "01.tif", "02.tif"]);
}

#[test]
fn sort_menu_and_drag_are_stacking_mode_only() {
    let mut controller = controller_in_editor_mode("sort_and_drag_stacking_only");
    controller.toggle_images_sort_menu();
    assert!(!controller.images_sort_menu_open());
    controller.frame_drag_pointer(0, PointerKind::Down, 0.0);
    assert_eq!(controller.dragging_row(), None);
}

// ---------------------------------------------------------------------
// The source row's real Slint-to-Rust wiring, through an actual window -- a
// controller-level test of `frame_drag_pointer` alone cannot see the
// pointer capture outlive the row it started on.
// ---------------------------------------------------------------------

/// A point inside the first row's source-name region at window height `y`.
fn source_drag_point(app: &focusforge_gui::AppWindow, y: f32) -> slint::LogicalPosition {
    let area = i_slint_backend_testing::ElementQuery::from_root(app)
        .match_id("FFImageRow::area")
        .find_first()
        .expect("a source row is mounted");
    slint::LogicalPosition::new(area.absolute_position().x + 40.0, y)
}

#[test]
fn row_hover_survives_image_name_timestamp_and_action_surfaces_in_every_presentation() {
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;
    use slint::platform::WindowEvent;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_images_header_count("1".into());

    let row = focusforge_gui::ImageRowView {
        kind: "frame".into(),
        method: "".into(),
        strokes: "".into(),
        badges: Default::default(),
        collapsed: false,
        warning: "".into(),
        top: 0.0,
        height: 0.0,
        index: 0,
        chip: slint::Color::from_rgb_u8(220, 201, 55),
        name: "IMG_9819-long-filename.tif".into(),
        time_text: "16:42:09".into(),
        position_text: "Frame 1".into(),
        full_name: "".into(),
        excluded: false,
        unresolved: false,
        selected: false,
        hovered: false,
        focused: false,
        job_disabled: false,
        preview: slint::Image::default(),
        preview_state: "ready".into(),
    };

    let dispatch = |position| {
        app.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    };
    let mounted = |id| {
        ElementQuery::from_root(&app)
            .match_id(id)
            .find_first()
            .expect("the requested row surface is mounted")
    };

    for (presentation, name_slot, exclude_button, remove_button) in [
        (
            "list",
            "FFImageRow::list-name-slot",
            "FFImageRow::list-exclude-button",
            "FFImageRow::list-remove-button",
        ),
        (
            "image-list",
            "FFImageRow::image-list-name-slot",
            "FFImageRow::image-list-exclude-button",
            "FFImageRow::image-list-remove-button",
        ),
        (
            "large",
            "FFImageRow::large-name-slot",
            "FFImageRow::large-exclude-button",
            "FFImageRow::large-remove-button",
        ),
    ] {
        app.global::<Shell>()
            .set_images_presentation(presentation.into());
        app.global::<Shell>().set_images_rows(
            std::rc::Rc::new(slint::VecModel::from(vec![focusforge_gui::ImageRowView {
                height: presentation_row_height(presentation),
                ..row.clone()
            }]))
            .into(),
        );
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));

        let area = mounted("FFImageRow::area");
        let row_center = element_center(&area);
        let image = slint::LogicalPosition::new(area.absolute_position().x + 16.0, row_center.y);
        let name_handle = mounted(name_slot);
        let name = element_center(&name_handle);
        let name_before = (name_handle.absolute_position(), name_handle.size());

        for position in [image, name] {
            dispatch(position);
            assert!(
                ElementQuery::from_root(&app)
                    .match_id(exclude_button)
                    .find_first()
                    .is_some(),
                "{presentation}: row actions remain visible over image and filename"
            );
        }

        let name_after = mounted(name_slot);
        if presentation == "image-list" {
            // The image-list row has no timestamp column: the filename keeps
            // its origin and stops short of the actions.
            assert_eq!(
                (name_after.absolute_position(), name_after.size().height),
                (name_before.0, name_before.1.height),
                "{presentation}: filename stays put while actions show"
            );
            let exclude_left = mounted(exclude_button).absolute_position().x;
            assert!(
                name_after.absolute_position().x + name_after.size().width <= exclude_left,
                "{presentation}: filename ends before the actions"
            );
            assert!(
                name_after.size().width < name_before.1.width,
                "{presentation}: filename gives up the width the actions take"
            );
        } else {
            assert_eq!(
                (name_after.absolute_position(), name_after.size()),
                name_before,
                "{presentation}: filename width stays fixed while actions replace the timestamp"
            );
        }

        let exclude = element_center(&mounted(exclude_button));
        let remove = element_center(&mounted(remove_button));
        let timestamp_lane = slint::LogicalPosition::new(exclude.x, exclude.y);
        let gap = slint::LogicalPosition::new((exclude.x + remove.x) / 2.0, exclude.y);
        for position in [timestamp_lane, exclude, gap, remove] {
            dispatch(position);
            assert!(
                ElementQuery::from_root(&app)
                    .match_id(exclude_button)
                    .find_first()
                    .is_some(),
                "{presentation}: action hover keeps the row controls visible"
            );
        }

        dispatch(slint::LogicalPosition::new(0.0, 0.0));
        assert!(
            ElementQuery::from_root(&app)
                .match_id(exclude_button)
                .find_first()
                .is_none(),
            "{presentation}: leaving the row hides its controls"
        );
    }
}

#[test]
fn source_rows_take_keyboard_focus_and_select_the_next_resolved_source() {
    if common::ran_in_child(
        "images::source_rows_take_keyboard_focus_and_select_the_next_resolved_source",
    ) {
        return;
    }
    use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let controller = Arc::new(Mutex::new(controller_with_list_frames(
        "images_keyboard_selection",
        100,
    )));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    let settle = || {
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
        focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    };
    settle();

    let press = |key: slint::SharedString| {
        app.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.clone() });
        app.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key });
    };
    let mut reached_sources = false;
    for _ in 0..40 {
        press(Key::Tab.into());
        press(Key::DownArrow.into());
        settle();
        if controller.lock().unwrap().frame_pane_label() == "01.tif" {
            reached_sources = true;
            break;
        }
    }
    assert!(
        reached_sources,
        "Tab navigation reaches the source keyboard scope before a pointer click"
    );
    press(Key::UpArrow.into());
    settle();
    assert_eq!(controller.lock().unwrap().frame_pane_label(), "00.tif");

    let row = ElementQuery::from_root(&app)
        .match_id("FFImageRow::area")
        .find_first()
        .expect("the first source row is mounted");
    let position = element_center(&row);
    app.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    app.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    settle();
    assert_eq!(
        controller.lock().unwrap().frame_pane_label(),
        "00.tif",
        "the clicked source is the keyboard-selection anchor"
    );

    press(Key::DownArrow.into());
    settle();
    assert_eq!(controller.lock().unwrap().frame_pane_label(), "01.tif");

    let metadata_reads_before_keys = {
        enable_trace_accounting();
        timing_snapshot()
            .expect("trace accounting is enabled")
            .metadata_reads
    };
    for presentation in [
        SourcePresentation::List,
        SourcePresentation::ImageList,
        SourcePresentation::Large,
    ] {
        {
            let mut controller = controller.lock().unwrap();
            controller.set_source_presentation(presentation);
            controller.select_frame(0);
            controller.images_viewport_scrolled(0.0);
        }
        settle();
        for _ in 0..50 {
            press(Key::DownArrow.into());
            settle();
        }
        assert_eq!(
            controller.lock().unwrap().frame_pane_label(),
            "50.tif",
            "{presentation:?}: Down selects beyond the initial viewport"
        );
        assert!(
            controller.lock().unwrap().images_scroll_y() > 0.0,
            "{presentation:?}: Down keeps the selected row visible"
        );
        let name_slot = match presentation {
            SourcePresentation::List => "FFImageRow::list-name-slot",
            SourcePresentation::ImageList => "FFImageRow::image-list-name-slot",
            SourcePresentation::Large => "FFImageRow::large-name-slot",
        };
        assert!(
            ElementQuery::from_root(&app)
                .match_id(name_slot)
                .match_descendants()
                .match_predicate(|element| {
                    element
                        .accessible_label()
                        .is_some_and(|label| label == "50.tif")
                })
                .find_first()
                .is_some(),
            "{presentation:?}: the selected row's name is mounted inside the source list"
        );

        for _ in 0..50 {
            press(Key::UpArrow.into());
            settle();
        }
        assert_eq!(
            controller.lock().unwrap().frame_pane_label(),
            "00.tif",
            "{presentation:?}: Up returns to the first source"
        );
        assert_eq!(
            controller.lock().unwrap().images_scroll_y(),
            0.0,
            "{presentation:?}: Up restores the first row"
        );
    }
    assert_eq!(
        timing_snapshot()
            .expect("trace accounting is enabled")
            .metadata_reads,
        metadata_reads_before_keys,
        "keyboard visibility changes do not read metadata"
    );
}

// tier: mantis-64; layer: GUI view
#[test]
fn image_row_ring_follows_the_keyboard() {
    if common::ran_in_child("images::image_row_ring_follows_the_keyboard") {
        return;
    }
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let mut controller = controller_with_frames("image_row_ring", 2);
    fuse(&mut controller);
    stop_editing(&mut controller);
    let controller = Arc::new(Mutex::new(controller));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    let settle = || {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_secs(1));
        focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
        i_slint_backend_testing::mock_elapsed_time(Duration::from_secs(1));
    };
    let rings = || {
        ElementQuery::from_root(&app)
            .match_id("FFImageRow::ring")
            .find_all()
            .len()
    };
    let press = |key: Key| {
        let text: slint::SharedString = key.into();
        app.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        app.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
        settle();
    };
    let click = |position: slint::LogicalPosition| {
        app.window().dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        app.window().dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
        settle();
    };
    // Top to bottom: the result row, then the two frame rows.
    let row = |index: usize| click(element_center(&common::image_row(&app, index)));
    let heading = |label: &'static str| {
        let heading = ElementQuery::from_root(&app)
            .match_descendants()
            .match_accessible_role(i_slint_backend_testing::AccessibleRole::Button)
            .match_predicate(move |element| element.accessible_label().as_deref() == Some(label))
            .find_first()
            .unwrap_or_else(|| panic!("no {label} heading"));
        click(element_center(&heading));
    };
    let frame = || controller.lock().unwrap().frame_pane_label();
    let rows = || controller.lock().unwrap().images_panel().rows.len();

    for presentation in [SourcePresentation::List, SourcePresentation::Large] {
        controller
            .lock()
            .unwrap()
            .set_source_presentation(presentation);
        settle();

        row(1);
        assert_eq!(rings(), 0, "{presentation:?}: a clicked frame row");
        row(0);
        assert_eq!(rings(), 0, "{presentation:?}: a clicked result row");
        for (folded, index, kept) in [("Results", 1, "frame"), ("Frames", 0, "result")] {
            row(index);
            let open = rows();
            heading(folded);
            assert!(rows() < open, "{presentation:?}: {folded} folds");
            assert_eq!(rings(), 0, "{presentation:?}: {folded} folded, {kept} row");
            heading(folded);
            assert_eq!(rows(), open, "{presentation:?}: {folded} opens");
            assert_eq!(rings(), 0, "{presentation:?}: {folded} opened, {kept} row");
        }

        row(1);
        press(Key::DownArrow);
        assert_eq!(frame(), "01.tif", "{presentation:?}: Down selects");
        assert_eq!(rings(), 1, "{presentation:?}: Down");
        press(Key::UpArrow);
        assert_eq!(frame(), "00.tif", "{presentation:?}: Up selects");
        assert_eq!(rings(), 1, "{presentation:?}: Up");
        row(1);
        assert_eq!(rings(), 0, "{presentation:?}: a click after the keyboard");
        press(Key::Tab);
        assert_eq!(rings(), 0, "{presentation:?}: the keyboard left the list");
        press(Key::Backtab);
        assert_eq!(rings(), 1, "{presentation:?}: Tab back into the list");
    }

    let reached = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    app.on_canvas_key_pressed({
        let reached = reached.clone();
        move |text, _, _, _| reached.borrow_mut().push(text.to_string())
    });
    app.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "x".into() });
    assert_eq!(
        *reached.borrow(),
        ["x"],
        "other keys still reach the window"
    );
}

#[test]
fn keyboard_selection_skips_missing_reanchors_at_edges_and_stays_read_only_in_editor() {
    let mut controller = controller_with_timed_frames("keyboard_visible_selection", 3);
    controller.set_images_viewport_height(10.0);
    std::fs::remove_file(
        PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join("keyboard_visible_selection_frames")
            .join("01.tif"),
    )
    .expect("the middle source exists");
    assert!(!controller.start_fuse(), "the missing source is refused");
    assert!(controller.images_panel().rows[1].unresolved);

    controller.select_frame(0);
    controller.images_viewport_scrolled(0.0);
    controller.select_adjacent_image_row(1);
    assert_eq!(
        controller.frame_pane_label(),
        "02.tif",
        "keyboard selection skips an unresolved source"
    );
    assert!(
        frame_row_visible(&controller, 2),
        "the resolved target is visible after the keyboard step"
    );

    controller.images_viewport_scrolled(0.0);
    controller.select_adjacent_image_row(1);
    assert!(
        frame_row_visible(&controller, 2),
        "a last-row key press reanchors a manually displaced viewport"
    );
    controller.select_frame(0);
    controller.images_viewport_scrolled(f32::MAX);
    controller.select_adjacent_image_row(-1);
    assert!(
        frame_row_visible(&controller, 0),
        "a first-row key press reanchors a manually displaced viewport"
    );

    let mut editor = controller_in_editor_mode("keyboard_visible_selection_editor");
    editor.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    editor.set_images_viewport_height(10.0);
    editor.select_frame(0);
    editor.select_adjacent_image_row(1);
    assert_eq!(editor.mode(), ShellMode::Editor);
    assert_eq!(editor.source_presentation(), SourcePresentation::ImageList);
    assert!(
        frame_row_visible(&editor, 1),
        "the read-only editor list follows keyboard selection in the Appearance presentation"
    );
}

#[test]
fn editor_source_list_follows_appearance_presentation() {
    let mut editor = controller_in_editor_mode("editor_follows_presentation");
    assert_eq!(editor.mode(), ShellMode::Editor);
    for (presentation, row_height, queues_previews) in [
        (SourcePresentation::List, 26.0, false),
        (SourcePresentation::ImageList, IMAGE_LIST_ROW_HEIGHT, true),
        (SourcePresentation::Large, 200.0, true),
    ] {
        editor.install_appearance(AppearanceSettings {
            presentation,
            ..AppearanceSettings::default()
        });
        editor.set_images_viewport_height(10.0);
        assert_eq!(editor.source_presentation(), presentation);

        editor.select_frame(0);
        editor.images_viewport_scrolled(0.0);
        editor.select_adjacent_image_row(1);
        editor.select_adjacent_image_row(1);
        assert!(
            frame_row_visible(&editor, 2),
            "{presentation:?}: keyboard selection keeps the third row visible"
        );
        assert!(
            !frame_row_visible(&editor, 0),
            "{presentation:?}: the first row has scrolled out of the viewport"
        );
        assert!(
            editor.images_scroll_y() > row_height,
            "{presentation:?}: scroll moved by whole {row_height}px rows"
        );
        assert_eq!(
            editor.source_preview_snapshot().scheduled > 0,
            queues_previews,
            "{presentation:?}: preview requests"
        );
        let panel = editor.images_panel();
        let frame_rows = panel.rows.iter().filter(|row| row.kind == RowKind::Frame);
        for (index, row) in frame_rows.enumerate() {
            assert_eq!(
                row.trailing_text,
                (index + 1).to_string(),
                "{presentation:?}: legend rows carry the source number"
            );
        }
    }
}

#[test]
fn editor_legend_rows_stay_read_only_in_every_presentation() {
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let controller = Arc::new(Mutex::new(controller_in_editor_mode(
        "editor_legend_read_only",
    )));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_mode("editor".into());
    app.global::<Shell>().set_dock_tab("images".into());
    let settle = || {
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
        focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    };
    let selected_row = || {
        controller
            .lock()
            .unwrap()
            .images_panel()
            .rows
            .iter()
            .position(|row| row.selected)
    };
    let names = || {
        controller
            .lock()
            .unwrap()
            .images_panel()
            .rows
            .iter()
            .map(|row| row.name.clone())
            .collect::<Vec<_>>()
    };

    for (presentation, name_slot) in [
        (SourcePresentation::List, "FFImageRow::list-name-slot"),
        (
            SourcePresentation::ImageList,
            "FFImageRow::image-list-name-slot",
        ),
        (SourcePresentation::Large, "FFImageRow::large-name-slot"),
    ] {
        {
            let mut controller = controller.lock().unwrap();
            controller.set_source_presentation(presentation);
            controller.select_frame(0);
        }
        settle();
        assert!(
            ElementQuery::from_root(&app)
                .match_id(name_slot)
                .find_first()
                .is_some(),
            "{presentation:?}: the editor rows use the chosen layout"
        );
        let rows = ElementQuery::from_root(&app)
            .match_id("FFImageRow::area")
            .find_all();
        let results = controller
            .lock()
            .unwrap()
            .images_panel()
            .rows
            .iter()
            .filter(|row| row.kind == RowKind::Checkpoint)
            .count();
        let position = element_center(&rows[results + 1]);
        app.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
        for control in [
            "FFImageRow::list-exclude-button",
            "FFImageRow::list-remove-button",
            "FFImageRow::image-list-exclude-button",
            "FFImageRow::image-list-remove-button",
            "FFImageRow::large-exclude-button",
            "FFImageRow::large-remove-button",
        ] {
            assert!(
                ElementQuery::from_root(&app)
                    .match_id(control)
                    .find_first()
                    .is_none(),
                "{presentation:?}: a hovered editor row shows no {control}"
            );
        }

        let before = names();
        let dragged_to = slint::LogicalPosition::new(position.x, position.y + 150.0);
        app.window().dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        app.window().dispatch_event(WindowEvent::PointerMoved {
            position: dragged_to,
        });
        app.window().dispatch_event(WindowEvent::PointerReleased {
            position: dragged_to,
            button: PointerEventButton::Left,
        });
        settle();
        assert_eq!(names(), before, "{presentation:?}: a drag reorders nothing");
        assert!(
            controller.lock().unwrap().pending_frame_change().is_none(),
            "{presentation:?}: a drag starts no frame change"
        );

        controller.lock().unwrap().select_frame(0);
        settle();
        for event in [
            WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            },
            WindowEvent::PointerReleased {
                position,
                button: PointerEventButton::Left,
            },
        ] {
            app.window().dispatch_event(event);
        }
        settle();
        assert_eq!(
            selected_row(),
            controller.lock().unwrap().images_panel().row_of_frame(1),
            "{presentation:?}: a click selects the frame"
        );
    }
}

#[test]
fn selecting_a_hovered_source_keeps_its_hover_actions_mounted() {
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let controller = Arc::new(Mutex::new(controller_with_list_frames(
        "images_hover_selection_reuse",
        3,
    )));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    let settle = || {
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
        focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    };
    settle();

    let row = ElementQuery::from_root(&app)
        .match_id("FFImageRow::area")
        .find_all()
        .into_iter()
        .nth(1)
        .expect("a second resolved source row is mounted");
    let position = element_center(&row);
    app.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    assert!(
        ElementQuery::from_root(&app)
            .match_id("FFImageRow::list-exclude-button")
            .find_first()
            .is_some(),
        "hover exposes the second source actions"
    );

    for event in [
        WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        },
        WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        },
    ] {
        app.window().dispatch_event(event);
    }
    settle();

    assert_eq!(
        controller
            .lock()
            .unwrap()
            .images_panel()
            .rows
            .iter()
            .position(|row| row.selected),
        Some(1)
    );
    assert!(
        ElementQuery::from_root(&app)
            .match_id("FFImageRow::list-exclude-button")
            .find_first()
            .is_some(),
        "selection updates the marker without replacing the hovered row's input tree"
    );

    let toggle = || {
        let button = ElementQuery::from_root(&app)
            .match_id("FFImageRow::list-exclude-button")
            .find_first()
            .expect("the hovered source action remains mounted");
        let position = element_center(&button);
        for event in [
            WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            },
            WindowEvent::PointerReleased {
                position,
                button: PointerEventButton::Left,
            },
        ] {
            app.window().dispatch_event(event);
        }
        settle();
    };
    toggle();
    assert!(controller.lock().unwrap().images_panel().rows[1].excluded);
    assert!(
        ElementQuery::from_root(&app)
            .match_id("FFImageRow::list-exclude-button")
            .find_first()
            .is_some(),
        "exclude keeps the stationary-pointer action mounted"
    );
    toggle();
    assert!(!controller.lock().unwrap().images_panel().rows[1].excluded);
}

#[test]
fn elided_filename_tooltip_uses_available_window_width_before_wrapping() {
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;
    use slint::platform::WindowEvent;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(720, 480));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_images_presentation("list".into());
    app.global::<Shell>().set_images_header_count("1".into());
    app.global::<Shell>().set_images_rows(
        std::rc::Rc::new(slint::VecModel::from(vec![focusforge_gui::ImageRowView {
            kind: "frame".into(),
            method: "".into(),
            strokes: "".into(),
            badges: Default::default(),
            collapsed: false,
            warning: "".into(),
            top: 0.0,
            height: ROW_HEIGHT,
            index: 0,
            chip: slint::Color::from_rgb_u8(220, 201, 55),
            name: "IMG_9819_composite-exposure-calibrated-master-source-frame.tif".into(),
            time_text: "16:42:09".into(),
            position_text: "Frame 1".into(),
            full_name: "".into(),
            excluded: false,
            unresolved: false,
            selected: false,
            hovered: false,
            focused: false,
            job_disabled: false,
            preview: slint::Image::default(),
            preview_state: "ready".into(),
        }]))
        .into(),
    );

    let name = ElementQuery::from_root(&app)
        .match_id("FFImageRow::list-name-slot")
        .find_first()
        .expect("the clipped filename is mounted");
    app.window().dispatch_event(WindowEvent::PointerMoved {
        position: element_center(&name),
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));

    let tooltip = ElementQuery::from_root(&app)
        .match_predicate(|element| element.type_name().as_deref() == Some("FFTooltip"))
        .find_first()
        .expect("the built-in Tooltip exposes its custom content after the hover delay");
    assert!(
        tooltip.size().width > 248.0,
        "a filename that fits the app viewport must not inherit the old 248px row cap"
    );
    assert!(
        tooltip.size().height < 40.0,
        "a filename that fits the app viewport remains one readable line"
    );
    assert!(
        tooltip.size().width <= app.window().size().width as f32,
        "the native tooltip popup fits inside the actual app viewport"
    );
    let tooltip_position = tooltip.absolute_position();
    assert!(
        tooltip_position.x >= 0.0 && tooltip_position.y >= 0.0,
        "custom tooltip content must stay within its popup host instead of overflowing at a negative local offset: {tooltip_position:?}"
    );
}

#[test]
fn constrained_filename_tooltip_balances_wrapped_lines_within_the_viewport() {
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;
    use slint::platform::WindowEvent;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(360, 480));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_images_presentation("list".into());
    app.global::<Shell>().set_images_header_count("1".into());
    app.global::<Shell>().set_images_rows(
        std::rc::Rc::new(slint::VecModel::from(vec![focusforge_gui::ImageRowView {
            kind: "frame".into(),
            method: "".into(),
            strokes: "".into(),
            badges: Default::default(),
            collapsed: false,
            warning: "".into(),
            top: 0.0,
            height: ROW_HEIGHT,
            index: 0,
            chip: slint::Color::from_rgb_u8(220, 201, 55),
            name: "IMG_9819_calibrated-composite-exposure-source-frame-with-reference-metadata.tif"
                .into(),
            time_text: "16:42:09".into(),
            position_text: "Frame 1".into(),
            full_name: "".into(),
            excluded: false,
            unresolved: false,
            selected: false,
            hovered: false,
            focused: false,
            job_disabled: false,
            preview: slint::Image::default(),
            preview_state: "ready".into(),
        }]))
        .into(),
    );

    let name = ElementQuery::from_root(&app)
        .match_id("FFImageRow::list-name-slot")
        .find_first()
        .expect("the clipped filename is mounted");
    app.window().dispatch_event(WindowEvent::PointerMoved {
        position: element_center(&name),
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));

    let tooltip = ElementQuery::from_root(&app)
        .match_predicate(|element| element.type_name().as_deref() == Some("FFTooltip"))
        .find_first()
        .expect("the built-in Tooltip exposes its custom content after the hover delay");
    let viewport_width = app.window().size().width as f32;
    assert!(
        tooltip.size().width <= viewport_width,
        "the constrained tooltip stays inside the usable app width"
    );
    assert!(
        tooltip.size().width > viewport_width / 2.0,
        "wrapped tooltip lines use the available width instead of leaving a tiny final fragment"
    );
    assert!(
        tooltip.size().height >= 40.0,
        "a filename larger than the viewport wraps rather than clipping"
    );
}

#[test]
fn dragging_a_row_by_its_source_reorders_it_through_the_real_window() {
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));

    let controller = Arc::new(Mutex::new(controller_with_list_frames(
        "images_source_drag_wire",
        5,
    )));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
    common::republish_after_layout(&app, &controller);

    // The headless backend neither re-renders nor pumps the event loop on
    // its own: `mock_elapsed_time` instantiates any conditional element the
    // event just made true, and the state push below stands in for the
    // `invoke_from_event_loop` callback this backend never runs.
    let dispatch = |event: WindowEvent| {
        app.window().dispatch_event(event);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
        let c = controller.lock().unwrap();
        focusforge_gui::bridge::push_images_panel(&app, &c);
    };

    let mut rows = ElementQuery::from_root(&app)
        .match_id("FFImageRow::area")
        .find_all();
    rows.sort_by(|a, b| {
        a.absolute_position()
            .y
            .partial_cmp(&b.absolute_position().y)
            .unwrap()
    });
    assert_eq!(rows.len(), 5, "all five rows must be on screen");
    let row0_center = element_center(&rows[0]);

    let press_pos = source_drag_point(&app, row0_center.y);

    dispatch(WindowEvent::PointerMoved {
        position: press_pos,
    });
    dispatch(WindowEvent::PointerPressed {
        position: press_pos,
        button: PointerEventButton::Left,
    });
    assert_eq!(
        controller.lock().unwrap().dragging_row(),
        Some(0),
        "the press must have started a drag"
    );

    let target = slint::LogicalPosition::new(press_pos.x, press_pos.y + 3.0 * ROW_HEIGHT);
    dispatch(WindowEvent::PointerMoved { position: target });
    dispatch(WindowEvent::PointerReleased {
        position: target,
        button: PointerEventButton::Left,
    });

    assert_eq!(
        controller.lock().unwrap().dragging_row(),
        None,
        "the release must have ended the drag"
    );
    let after: Vec<String> = controller
        .lock()
        .unwrap()
        .images_panel()
        .rows
        .iter()
        .map(|r| r.name.clone())
        .collect();
    assert_eq!(
        after,
        vec!["01.tif", "02.tif", "03.tif", "00.tif", "04.tif"],
        "the panel's gutter capture must survive the drag it started"
    );
}

#[test]
fn installed_drag_callback_publishes_capture_before_the_next_motion() {
    use slint::ComponentHandle;
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let controller = Arc::new(Mutex::new(controller_with_list_frames(
        "installed_drag_callback_publication",
        3,
    )));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());

    app.global::<Shell>()
        .invoke_images_frame_drag_pointer(0, 0, 10.0);
    assert_eq!(controller.lock().unwrap().dragging_row(), Some(0));
    assert!(
        !app.global::<Shell>().get_images_drag_capture_active(),
        "a stationary press does not capture the whole list"
    );

    app.global::<Shell>()
        .invoke_images_frame_drag_pointer(0, 2, 10.0 + ROW_HEIGHT);
    assert!(controller.lock().unwrap().drag_capture_active());
    assert!(
        app.global::<Shell>().get_images_drag_capture_active(),
        "the installed callback publishes capture before another event-loop turn"
    );

    app.global::<Shell>()
        .invoke_images_frame_drag_pointer(0, 1, 10.0 + ROW_HEIGHT);
    assert_eq!(controller.lock().unwrap().dragging_row(), None);
    assert!(
        !app.global::<Shell>().get_images_drag_capture_active(),
        "release clears capture before another event-loop turn"
    );
}

#[test]
fn dragging_a_row_by_its_source_floats_a_copy_that_follows_the_cursor() {
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));

    let controller = Arc::new(Mutex::new(controller_with_list_frames(
        "images_source_drag_ghost",
        5,
    )));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
    common::republish_after_layout(&app, &controller);

    let dispatch = |event: WindowEvent| {
        app.window().dispatch_event(event);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
        let c = controller.lock().unwrap();
        focusforge_gui::bridge::push_images_panel(&app, &c);
    };

    let find_ghost = || {
        ElementQuery::from_root(&app)
            .match_id("FFImagesPanel::drag-ghost")
            .find_first()
    };
    let find_landing_line = || {
        ElementQuery::from_root(&app)
            .match_id("FFImagesPanel::landing-line")
            .find_first()
    };
    let find_capture = || {
        ElementQuery::from_root(&app)
            .match_id("FFImagesPanel::drag-capture")
            .find_first()
    };

    assert!(
        find_ghost().is_none(),
        "no floating copy before a drag starts"
    );
    assert!(
        find_landing_line().is_none(),
        "no landing line before a drag starts"
    );

    let mut rows = ElementQuery::from_root(&app)
        .match_id("FFImageRow::area")
        .find_all();
    rows.sort_by(|a, b| {
        a.absolute_position()
            .y
            .partial_cmp(&b.absolute_position().y)
            .unwrap()
    });
    let row0_center = element_center(&rows[0]);
    let row0_top = rows[0].absolute_position().y;
    let last_row_top = rows[4].absolute_position().y;

    let press_pos = source_drag_point(&app, row0_center.y);

    dispatch(WindowEvent::PointerMoved {
        position: press_pos,
    });
    dispatch(WindowEvent::PointerPressed {
        position: press_pos,
        button: PointerEventButton::Left,
    });
    assert!(
        find_ghost().is_none(),
        "a stationary press keeps the row input surface mounted"
    );
    assert!(
        find_capture().is_none(),
        "a stationary press must not install the full-panel capture overlay"
    );
    assert!(
        find_landing_line().is_none(),
        "releasing right after the press would move nothing, so no line is drawn yet"
    );

    let target = slint::LogicalPosition::new(press_pos.x, press_pos.y + 3.0 * ROW_HEIGHT);
    dispatch(WindowEvent::PointerMoved { position: target });
    assert!(
        find_capture().is_some(),
        "moving the pointer installs capture for a drag that leaves its row"
    );
    let at_target = find_ghost()
        .expect("the floating copy stays mounted while the drag continues")
        .absolute_position()
        .y;
    assert!(
        (at_target - row0_top - 3.0 * ROW_HEIGHT).abs() < 1.0,
        "the floating copy must have moved down by the same pixels the cursor did: \
         from {row0_top} to {at_target}"
    );

    // Row 0 dragged down past row 3 lands at index 3 in a 5-row list --
    // the boundary above the last row, where the dragged row would end up.
    let landing_y = find_landing_line()
        .expect("a 3-row move away from its own slot draws the landing line")
        .absolute_position()
        .y;
    assert!(
        (landing_y - last_row_top).abs() < 2.0,
        "the landing line must sit on the boundary above the last row: \
         line at {landing_y}, boundary at {last_row_top}"
    );

    dispatch(WindowEvent::PointerMoved {
        position: press_pos,
    });
    assert!(
        find_ghost().is_none(),
        "returning to the press position removes the floating copy"
    );
    assert!(
        find_capture().is_some(),
        "returning to the press position keeps capture for the active gesture"
    );
    assert!(
        find_landing_line().is_none(),
        "returning to the press position clears the landing line"
    );

    dispatch(WindowEvent::PointerMoved { position: target });
    assert!(
        find_ghost().is_some(),
        "the same press resumes its floating copy after returning to origin"
    );
    assert!(
        find_capture().is_some(),
        "the same press resumes capture after returning to origin"
    );
    assert_eq!(controller.lock().unwrap().dragging_row(), Some(0));

    dispatch(WindowEvent::PointerReleased {
        position: target,
        button: PointerEventButton::Left,
    });
    assert!(
        find_ghost().is_none(),
        "the floating copy stays absent after release"
    );
    assert!(
        find_landing_line().is_none(),
        "the landing line stays absent after release"
    );
    assert!(
        find_capture().is_none(),
        "release removes the active drag capture"
    );
    assert_eq!(controller.lock().unwrap().dragging_row(), None);
    let names: Vec<String> = controller
        .lock()
        .unwrap()
        .images_panel()
        .rows
        .into_iter()
        .map(|row| row.name)
        .collect();
    assert_eq!(
        names,
        vec!["01.tif", "02.tif", "03.tif", "00.tif", "04.tif"],
        "a resumed drag reorders on its release without needing a second press"
    );
}

#[test]
fn dragging_at_images_viewport_edges_auto_scrolls_and_keeps_the_selected_source_visible() {
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    for (presentation, at_bottom) in [
        (SourcePresentation::List, false),
        (SourcePresentation::List, true),
        (SourcePresentation::ImageList, false),
        (SourcePresentation::ImageList, true),
        (SourcePresentation::Large, false),
        (SourcePresentation::Large, true),
    ] {
        let app = focusforge_gui::AppWindow::new().unwrap();
        app.window().set_size(slint::PhysicalSize::new(1440, 900));
        let mut loaded = controller_with_list_frames(
            &format!("images_drag_edge_{presentation:?}_{at_bottom}"),
            40,
        );
        loaded.set_source_presentation(presentation);
        let row_height = match presentation {
            SourcePresentation::List => ROW_HEIGHT,
            SourcePresentation::ImageList => IMAGE_LIST_ROW_HEIGHT,
            SourcePresentation::Large => 200.0,
        };
        let controller = Arc::new(Mutex::new(loaded));
        let _installed = focusforge_gui::bridge::install(
            &app,
            controller.clone(),
            common::empty_canvas(),
            std::rc::Rc::new(std::cell::RefCell::new(None)),
        );
        app.global::<Shell>().set_project_loaded(true);
        app.global::<Shell>().set_dock_tab("images".into());
        let settle = || {
            i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
            focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
            i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
        };
        let dispatch = |event: WindowEvent| {
            app.window().dispatch_event(event);
            settle();
        };
        settle();
        if !at_bottom {
            let mut controller = controller.lock().unwrap();
            controller.select_frame(20);
            controller.images_viewport_scrolled(20.0 * row_height);
            drop(controller);
            settle();
        }

        let list = mounted(&app, "FFImagesPanel::list");
        let expected_dragged_name = {
            let controller = controller.lock().unwrap();
            let first_visible = (controller.images_scroll_y() / row_height).floor() as usize;
            if !at_bottom {
                assert!(
                    controller.images_scroll_y() > 0.0,
                    "{presentation:?}: the top-edge case starts away from the content bound"
                );
            }
            controller.images_panel().rows[first_visible].name.clone()
        };
        let selected_name_before = controller
            .lock()
            .unwrap()
            .images_panel()
            .rows
            .into_iter()
            .find(|row| row.selected)
            .expect("one selected source before drag")
            .name;
        let edge_y = if at_bottom {
            list.absolute_position().y + list.size().height - 1.0
        } else {
            list.absolute_position().y + 1.0
        };
        let source = source_drag_point(
            &app,
            list.absolute_position().y + (row_height / 2.0).min(list.size().height / 2.0),
        );
        dispatch(WindowEvent::PointerMoved { position: source });
        dispatch(WindowEvent::PointerPressed {
            position: source,
            button: PointerEventButton::Left,
        });
        let (dragged_name, order_before) = {
            let controller = controller.lock().unwrap();
            let dragged = controller
                .dragging_row()
                .expect("the source press starts a drag");
            (
                controller.images_panel().rows[dragged].name.clone(),
                controller
                    .images_panel()
                    .rows
                    .into_iter()
                    .map(|row| row.name)
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(
            dragged_name, expected_dragged_name,
            "{presentation:?}: the visible source receives the drag press"
        );
        let edge = slint::LogicalPosition::new(source.x, edge_y);
        dispatch(WindowEvent::PointerMoved { position: edge });
        assert!(
            ElementQuery::from_root(&app)
                .match_id("FFImagesPanel::drag-capture")
                .find_first()
                .is_some(),
            "{presentation:?}: a moved source drag owns capture at the viewport edge"
        );
        let before = controller.lock().unwrap().images_scroll_y();
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(90));
        let after = controller.lock().unwrap().images_scroll_y();
        assert!(
            if at_bottom {
                after > before
            } else {
                after < before
            },
            "{presentation:?}: a held edge drag scrolls without another pointer move"
        );
        for _ in 0..200 {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(30));
        }
        let bounded = controller.lock().unwrap().images_scroll_y();
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(90));
        assert_eq!(
            controller.lock().unwrap().images_scroll_y(),
            bounded,
            "{presentation:?}: edge scrolling stops at the content bound"
        );
        let target = controller
            .lock()
            .unwrap()
            .drag_target_row()
            .expect("the held drag retains a live target");

        dispatch(WindowEvent::PointerReleased {
            position: edge,
            button: PointerEventButton::Left,
        });
        let guard = controller.lock().unwrap();
        assert_eq!(
            guard.dragging_row(),
            None,
            "{presentation:?}: release clears drag"
        );
        let selected = guard
            .images_panel()
            .rows
            .iter()
            .position(|row| row.selected)
            .expect("one selected source");
        let rows = guard.images_panel().rows;
        assert_ne!(
            rows.iter().map(|row| &row.name).collect::<Vec<_>>(),
            order_before.iter().collect::<Vec<_>>(),
            "{presentation:?}: edge release reorders the dragged source"
        );
        assert_eq!(
            rows[target].name, dragged_name,
            "{presentation:?}: release places the dragged source at its live target"
        );
        assert_eq!(
            rows[selected].name, selected_name_before,
            "{presentation:?}: reordering preserves the previous selection identity"
        );
        let list = mounted(&app, "FFImagesPanel::list");
        let list_top = list.absolute_position().y;
        let list_bottom = list_top + list.size().height;
        let moved_top = list_top
            + target as f32 * row_height
            + app.global::<Shell>().get_images_list_viewport_y();
        let moved_bottom = moved_top + row_height;
        if list.size().height >= row_height {
            assert!(
                moved_top >= list_top - 1.0 && moved_bottom <= list_bottom + 1.0,
                "{presentation:?}: release fully keeps the moved source in view"
            );
        } else {
            assert!(
                moved_top < list_bottom && moved_bottom > list_top,
                "{presentation:?}: a short viewport keeps the moved source at its bounded best fit"
            );
        }
        let scroll_after_release = guard.images_scroll_y();
        let order_after_release: Vec<_> = rows.into_iter().map(|row| row.name).collect();
        drop(guard);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(90));
        let controller = controller.lock().unwrap();
        assert_eq!(
            controller.images_scroll_y(),
            scroll_after_release,
            "{presentation:?}: release stops edge auto-scroll"
        );
        assert_eq!(
            controller
                .images_panel()
                .rows
                .into_iter()
                .map(|row| row.name)
                .collect::<Vec<_>>(),
            order_after_release,
            "{presentation:?}: release leaves order stable while the timer continues"
        );
    }
}

#[test]
fn a_stationary_source_press_near_an_edge_does_not_auto_scroll_or_reorder() {
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let loaded = controller_with_list_frames("images_stationary_edge_press", 40);
    let controller = Arc::new(Mutex::new(loaded));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    let settle = || {
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
        focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    };
    settle();
    {
        let mut controller = controller.lock().unwrap();
        controller.select_frame(10);
        controller.images_viewport_scrolled(10.0 * ROW_HEIGHT);
    }
    settle();
    let expected_clicked_name = {
        let controller = controller.lock().unwrap();
        assert!(
            controller.images_scroll_y() > 0.0,
            "the stationary press starts away from the content bound"
        );
        let first_visible = (controller.images_scroll_y() / ROW_HEIGHT).floor() as usize;
        controller.images_panel().rows[first_visible].name.clone()
    };
    let names_before: Vec<_> = controller
        .lock()
        .unwrap()
        .images_panel()
        .rows
        .into_iter()
        .map(|row| row.name)
        .collect();
    let list = mounted(&app, "FFImagesPanel::list");
    let press = source_drag_point(&app, list.absolute_position().y + 1.0);
    app.window()
        .dispatch_event(WindowEvent::PointerMoved { position: press });
    app.window().dispatch_event(WindowEvent::PointerPressed {
        position: press,
        button: PointerEventButton::Left,
    });
    settle();
    let scroll_before = controller.lock().unwrap().images_scroll_y();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(90));
    assert_eq!(
        controller.lock().unwrap().images_scroll_y(),
        scroll_before,
        "a stationary press does not auto-scroll"
    );
    assert!(
        ElementQuery::from_root(&app)
            .match_id("FFImagesPanel::drag-ghost")
            .find_first()
            .is_none(),
        "a stationary press does not mount a drag ghost"
    );
    app.window().dispatch_event(WindowEvent::PointerReleased {
        position: press,
        button: PointerEventButton::Left,
    });
    settle();
    let controller = controller.lock().unwrap();
    assert_eq!(controller.dragging_row(), None);
    assert_eq!(
        controller
            .images_panel()
            .rows
            .into_iter()
            .map(|row| row.name)
            .collect::<Vec<_>>(),
        names_before,
        "a stationary press cannot reorder sources"
    );
    assert_eq!(
        controller.frame_pane_label(),
        expected_clicked_name,
        "a stationary press still selects the visible source it clicks"
    );
}

#[test]
fn closing_a_dragged_tab_retires_its_edge_scroll_state() {
    let mut controller = controller_with_list_frames("images_dragged_tab_close", 40);
    controller.set_images_viewport_height(2.0 * ROW_HEIGHT);

    let other = tree("images_dragged_tab_close_other");
    write_timed(&other, "other.tif", Some("2026:08:29 10:00:00"));
    assert!(matches!(
        common::open_and_settle(&mut controller, &[other]),
        OpenOutcome::Opened(_)
    ));
    controller.select_project(0);
    controller.images_viewport_scrolled(10.0 * ROW_HEIGHT);
    let edge = 12.0 * ROW_HEIGHT - 1.0;
    controller.frame_drag_pointer(10, PointerKind::Down, 10.0 * ROW_HEIGHT + 1.0);
    controller.frame_drag_pointer(10, PointerKind::Move, edge);
    assert!(controller.drag_capture_active());
    assert!(controller.advance_frame_drag_autoscroll());

    controller.close_project_at(0, Instant::now());

    assert_eq!(
        controller.dragging_row(),
        None,
        "closing a dragged tab clears its source gesture"
    );
    assert!(
        !controller.advance_frame_drag_autoscroll(),
        "the timer cannot scroll a replacement tab after the dragged one closed"
    );
}

#[test]
fn source_drag_retirement_paths_leave_no_stale_edge_scroll() {
    let begin_drag = |controller: &mut AppController| {
        controller.frame_drag_pointer(0, PointerKind::Down, 1.0);
        controller.frame_drag_pointer(0, PointerKind::Move, ROW_HEIGHT + 1.0);
        assert!(controller.drag_capture_active());
    };
    let assert_retired = |controller: &mut AppController, reason: &str| {
        assert_eq!(controller.dragging_row(), None, "{reason}");
        assert!(
            !controller.advance_frame_drag_autoscroll(),
            "{reason}: a retired drag cannot scroll"
        );
    };

    let mut released = controller_with_list_frames("images_drag_release", 3);
    begin_drag(&mut released);
    released.frame_drag_pointer(0, PointerKind::Up, ROW_HEIGHT + 1.0);
    assert_retired(&mut released, "release retires the drag");

    let mut removed = controller_with_list_frames("images_drag_source_retirement", 3);
    begin_drag(&mut removed);
    removed.remove_frame(0);
    assert_retired(&mut removed, "removing a source retires the drag");

    let mut switched = controller_with_list_frames("images_drag_tab_switch", 3);
    let other = tree("images_drag_tab_switch_other");
    write_timed(&other, "other.tif", Some("2026:08:29 10:00:00"));
    assert!(matches!(
        common::open_and_settle(&mut switched, &[other]),
        OpenOutcome::Opened(_)
    ));
    switched.select_project(0);
    begin_drag(&mut switched);
    switched.select_project(1);
    assert_retired(&mut switched, "switching tabs retires the drag");

    let mut mode_changed = controller_in_editor_mode("images_drag_mode_change");
    assert!(mode_changed.set_mode(ShellMode::Stacking));
    begin_drag(&mut mode_changed);
    assert!(mode_changed.set_mode(ShellMode::Editor));
    assert_retired(&mut mode_changed, "changing mode retires the drag");

    let mut running = controller_with_list_frames("images_drag_job_start", 3);
    begin_drag(&mut running);
    running.set_align_algorithm("dummy-align");
    assert!(running.start_fuse());
    assert_retired(&mut running, "starting a job retires the drag");
    settle_to_stacking(&mut running, Duration::from_secs(120));
}

#[test]
fn images_panel_disable_is_whole_panel() {
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());

    let find = |id: &str| ElementQuery::from_root(&app).match_id(id).find_first();
    let panel = || {
        find("FFDock::images-panel")
            .expect("a loaded project on the images tab always shows the panel")
    };
    let rows = || {
        ElementQuery::from_root(&app)
            .match_id("FFImageRow::area")
            .find_all()
    };

    app.global::<Shell>().set_images_enabled(true);
    assert_eq!(
        panel().computed_opacity(),
        1.0,
        "enabled draws at full opacity"
    );
    assert!(
        find("FFImagesPanel::disabled-scrim").is_none(),
        "enabled shows no scrim"
    );
    app.global::<Shell>().set_images_enabled(false);
    assert_eq!(
        panel().computed_opacity(),
        1.0,
        "disabling dims through a scrim, not a group opacity on the panel"
    );
    let empty_scrim = find("FFImagesPanel::disabled-scrim").expect("disabling shows the scrim");
    assert!(
        common::covers(&empty_scrim, &panel()),
        "the scrim covers the whole panel with no rows"
    );
    app.global::<Shell>().set_images_enabled(true);
    assert!(
        find("FFImagesPanel::disabled-scrim").is_none(),
        "re-enabling removes the scrim"
    );

    let mut controller = controller_with_frames("images_panel_disable_is_whole_panel", 3);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::List,
        ..AppearanceSettings::default()
    });
    focusforge_gui::bridge::push_images_panel(&app, &controller);
    assert!(!rows().is_empty(), "the pushed frames must show as rows");
    assert!(
        find("FFImagesPanel::disabled-scrim").is_none(),
        "a loaded, unlocked list shows no scrim"
    );

    app.global::<Shell>().set_images_enabled(false);
    assert_eq!(
        panel().computed_opacity(),
        1.0,
        "disabling keeps the panel at full opacity with rows present"
    );
    let scrim =
        find("FFImagesPanel::disabled-scrim").expect("disabling shows the scrim with rows present");
    assert!(
        rows().iter().all(|row| common::covers(&scrim, row)),
        "the scrim covers every row"
    );
    assert!(
        rows().iter().all(|row| row.computed_opacity() == 1.0),
        "no row carries a dim of its own"
    );
    app.global::<Shell>().set_images_enabled(true);
    assert!(
        find("FFImagesPanel::disabled-scrim").is_none(),
        "re-enabling removes the scrim"
    );
}

#[test]
fn images_panel_editor_mode_is_read_only_not_dimmed() {
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    app.global::<Shell>().set_mode("editor".into());

    let find = |id: &str| ElementQuery::from_root(&app).match_id(id).find_first();
    let panel_opacity = || {
        find("FFDock::images-panel")
            .expect("a loaded project on the images tab always shows the panel")
            .computed_opacity()
    };

    app.global::<Shell>().set_images_enabled(true);
    assert_eq!(
        panel_opacity(),
        1.0,
        "editor mode's read-only list is at full opacity"
    );
    assert!(
        find("FFImagesPanel::disabled-scrim").is_none(),
        "editor mode's read-only list is not shown as locked"
    );
    assert!(
        ElementQuery::from_root(&app)
            .match_id("FFImagesPanel::add-button")
            .find_first()
            .is_none(),
        "editor mode hides the mutating chrome regardless of the dim"
    );

    app.global::<Shell>().set_images_enabled(false);
    assert_eq!(
        panel_opacity(),
        1.0,
        "a job running in editor mode dims through the scrim, not a group opacity"
    );
    assert!(
        find("FFImagesPanel::disabled-scrim").is_some(),
        "a job running in editor mode still dims the panel"
    );
}

#[test]
fn a_running_job_makes_its_own_tabs_images_and_settings_non_interactive() {
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;
    use slint::platform::WindowEvent;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));

    let mut loaded = controller_with_frames("job_disables_images_and_settings", 3);
    loaded.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::List,
        ..AppearanceSettings::default()
    });
    let controller = Arc::new(Mutex::new(loaded));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    let push = |c: &AppController| {
        focusforge_gui::bridge::push_images_panel(&app, c);
        focusforge_gui::bridge::push_settings_panel(&app, c);
    };
    push(&controller.lock().unwrap());

    let mut rows = ElementQuery::from_root(&app)
        .match_id("FFImageRow::area")
        .find_all();
    rows.sort_by(|a, b| {
        a.absolute_position()
            .y
            .partial_cmp(&b.absolute_position().y)
            .unwrap()
    });
    let gutter = source_drag_point(&app, element_center(&rows[0]).y);
    app.window()
        .dispatch_event(WindowEvent::PointerMoved { position: gutter });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    assert!(
        ElementQuery::from_root(&app)
            .match_id("FFImageRow::list-exclude-button")
            .find_first()
            .is_some(),
        "hovering a row's source-name region shows its controls before any job runs"
    );
    assert!(
        ElementQuery::from_root(&app)
            .match_id("FFImagesPanel::add-button")
            .find_first()
            .is_some(),
        "the add button shows before any job runs"
    );

    assert!(controller.lock().unwrap().start_fuse());
    // The sink that would otherwise carry `ShellEvent::JobChanged` into
    // these pushes no-ops under `init_no_event_loop()` -- done by hand
    // here, exactly what a live window's own event loop does on that event.
    push(&controller.lock().unwrap());

    app.window()
        .dispatch_event(WindowEvent::PointerMoved { position: gutter });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    assert!(
        ElementQuery::from_root(&app)
            .match_id("FFImageRow::list-exclude-button")
            .find_first()
            .is_none(),
        "no row controls may show while this tab's own job is running, even hovered"
    );
    assert!(
        ElementQuery::from_root(&app)
            .match_id("FFImagesPanel::add-button")
            .find_first()
            .is_none(),
        "the add button must not show while this tab's own job is running"
    );
    let find = |id: &str| ElementQuery::from_root(&app).match_id(id).find_first();
    let images_panel =
        find("FFDock::images-panel").expect("the images panel is always in the tree");
    assert_eq!(
        images_panel.computed_opacity(),
        1.0,
        "the images panel dims through its scrim, not an opacity of its own"
    );
    let images_scrim = find("FFImagesPanel::disabled-scrim")
        .expect("the images panel shows its scrim while this tab's own job runs");
    assert!(
        common::covers(&images_scrim, &images_panel),
        "the images scrim covers the whole panel"
    );
    app.global::<Shell>().set_dock_tab("settings".into());
    let settings_panel =
        find("FFDock::settings-panel").expect("the settings panel is always in the tree");
    assert_eq!(
        settings_panel.computed_opacity(),
        1.0,
        "the settings panel dims through its scrim, not an opacity of its own"
    );
    assert!(
        find("FFSettingsPanel::disabled-scrim").is_some(),
        "the settings panel shows its scrim while this tab's own job runs"
    );

    controller.lock().unwrap().cancel_fuse();
    let start = std::time::Instant::now();
    loop {
        if controller.lock().unwrap().settle_job().is_some() {
            break;
        }
        if !job::is_live(&controller.lock().unwrap().job_view().state) {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "job did not settle in time"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !controller.lock().unwrap().work_pending(),
        "the cancelled run left no work"
    );
    push(&controller.lock().unwrap());
    app.global::<Shell>().set_dock_tab("images".into());
    assert!(
        find("FFImagesPanel::disabled-scrim").is_none(),
        "the look follows the job's end, not a ui event"
    );
    app.global::<Shell>().set_dock_tab("settings".into());
    assert!(
        find("FFSettingsPanel::disabled-scrim").is_none(),
        "the job's end removes the settings scrim too"
    );
}

// ---------------------------------------------------------------------
// The virtualized list in a real window: scrolling, instantiation and a
// drag that outlives its row.
// ---------------------------------------------------------------------

/// The first element with id `id`, which the test needs mounted.
fn mounted(app: &focusforge_gui::AppWindow, id: &str) -> i_slint_backend_testing::ElementHandle {
    i_slint_backend_testing::ElementQuery::from_root(app)
        .match_id(id)
        .find_first()
        .unwrap_or_else(|| panic!("{id} is mounted"))
}

/// The row height the dock gives a row in `presentation`.
fn presentation_row_height(presentation: &str) -> f32 {
    match presentation {
        "image-list" => IMAGE_LIST_ROW_HEIGHT,
        "large" => 200.0,
        _ => ROW_HEIGHT,
    }
}

/// How many visible elements carry `label`; element queries skip items
/// clipped away, so a row scrolled out of the list does not count.
fn labelled(app: &focusforge_gui::AppWindow, label: &str) -> usize {
    i_slint_backend_testing::ElementHandle::find_by_accessible_label(app, label).count()
}

#[test]
fn scrolling_reads_nothing_and_selection_notifies_only_changed_rows() {
    // Timing accounting is process-global, so this runs alone in a child.
    if common::ran_in_child(
        "images::scrolling_reads_nothing_and_selection_notifies_only_changed_rows",
    ) {
        return;
    }
    use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};
    use focusforge_gui::ShellEvent;
    use slint::ComponentHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::sync::{Arc, Mutex};

    enable_trace_accounting();
    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let controller = Arc::new(Mutex::new(controller_with_timed_frames(
        "images_scroll_accounting",
        100,
    )));
    controller
        .lock()
        .unwrap()
        .install_appearance(AppearanceSettings {
            presentation: SourcePresentation::List,
            ..AppearanceSettings::default()
        });
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    controller.lock().unwrap().set_sink(Arc::new({
        let events = events.clone();
        move |event| events.lock().unwrap().push(event)
    }));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    let push = || focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
    let settle = || {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
        push();
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    };
    let dispatch = |event: WindowEvent| {
        app.window().dispatch_event(event);
        settle();
    };
    let counters = || {
        let snapshot = timing_snapshot().expect("trace accounting is enabled");
        (snapshot.metadata_reads, snapshot.row_updates)
    };
    push();
    settle();
    std::fs::remove_dir_all(
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("images_scroll_accounting_frames"),
    )
    .unwrap();
    events.lock().unwrap().clear();

    let selected = || {
        controller
            .lock()
            .unwrap()
            .images_panel()
            .rows
            .iter()
            .position(|r| r.selected)
    };
    let metadata_reads_before_wheel = counters().0;
    for presentation in [
        SourcePresentation::List,
        SourcePresentation::ImageList,
        SourcePresentation::Large,
    ] {
        {
            let mut controller = controller.lock().unwrap();
            controller.set_source_presentation(presentation);
            controller.select_frame(0);
            controller.images_viewport_scrolled(0.0);
        }
        settle();
        let list_center = element_center(&mounted(&app, "FFImagesPanel::list"));
        dispatch(WindowEvent::PointerScrolled {
            position: list_center,
            delta_x: 0.0,
            delta_y: -100_000.0,
        });
        assert_eq!(
            selected(),
            Some(99),
            "{presentation:?}: wheel selects the last row"
        );
        assert!(
            controller.lock().unwrap().images_scroll_y() > 0.0,
            "{presentation:?}: wheel keeps its selected row visible"
        );
        let name_slot = match presentation {
            SourcePresentation::List => "FFImageRow::list-name-slot",
            SourcePresentation::ImageList => "FFImageRow::image-list-name-slot",
            SourcePresentation::Large => "FFImageRow::large-name-slot",
        };
        assert!(
            i_slint_backend_testing::ElementQuery::from_root(&app)
                .match_id(name_slot)
                .match_descendants()
                .match_predicate(|element| {
                    element
                        .accessible_label()
                        .is_some_and(|label| label == "99.tif")
                })
                .find_first()
                .is_some(),
            "{presentation:?}: the selected row's name is mounted inside the source list"
        );

        dispatch(WindowEvent::PointerScrolled {
            position: element_center(&mounted(&app, "FFImagesPanel::list")),
            delta_x: 0.0,
            delta_y: 100_000.0,
        });
        assert_eq!(
            selected(),
            Some(0),
            "{presentation:?}: wheel selects the first row"
        );
        assert_eq!(
            controller.lock().unwrap().images_scroll_y(),
            0.0,
            "{presentation:?}: returning selection restores the first row"
        );
    }
    assert_eq!(
        counters().0,
        metadata_reads_before_wheel,
        "wheel selection visibility does not read metadata"
    );
    let before = counters();
    events.lock().unwrap().clear();

    let bar = mounted(&app, "FFImagesPanel::scrollbar");
    let (bar_pos, bar_size) = (bar.absolute_position(), bar.size());
    let track = slint::LogicalPosition::new(
        bar_pos.x + bar_size.width / 2.0,
        bar_pos.y + bar_size.height * 0.75,
    );
    for event in [
        WindowEvent::PointerMoved { position: track },
        WindowEvent::PointerPressed {
            position: track,
            button: PointerEventButton::Left,
        },
        WindowEvent::PointerReleased {
            position: track,
            button: PointerEventButton::Left,
        },
    ] {
        dispatch(event);
    }
    let jumped = controller.lock().unwrap().images_scroll_y();
    assert!(jumped > 0.0, "a track press jumps the list");
    assert_eq!(-app.global::<Shell>().get_images_list_viewport_y(), jumped);
    assert_eq!(labelled(&app, "01.tif"), 0, "the list itself moved");

    // The jump centred the thumb on `track`; drag it back up.
    let up = slint::LogicalPosition::new(track.x, track.y - bar_size.height * 0.25);
    for event in [
        WindowEvent::PointerPressed {
            position: track,
            button: PointerEventButton::Left,
        },
        WindowEvent::PointerMoved { position: up },
        WindowEvent::PointerReleased {
            position: up,
            button: PointerEventButton::Left,
        },
    ] {
        dispatch(event);
    }
    let dragged = controller.lock().unwrap().images_scroll_y();
    assert!(dragged < jumped, "the thumb drag moved the list back up");
    assert_eq!(-app.global::<Shell>().get_images_list_viewport_y(), dragged);

    assert_eq!(counters().0, before.0, "scrolling reads no metadata");
    assert!(
        counters().1 >= before.1,
        "scrolling republishes the visible model so cached previews become native images"
    );
    {
        let seen = events.lock().unwrap();
        assert!(!seen.contains(&ShellEvent::ImagesChanged), "{seen:?}");
        assert!(seen.contains(&ShellEvent::ImagesScrolled), "{seen:?}");
    }
    let rows = controller.lock().unwrap().images_panel().rows;
    assert!(
        rows.iter()
            .all(|r| !r.unresolved && r.trailing_text == "10:00:00"),
        "deleted sources keep their cached metadata"
    );

    let row_updates = |edit: &dyn Fn(&mut AppController)| {
        edit(&mut controller.lock().unwrap());
        let before = counters().1;
        push();
        counters().1 - before
    };
    // The model holds only the rows near the viewport, so edits are made
    // where the list is looking.
    {
        let mut controller = controller.lock().unwrap();
        let top = controller.images_panel().rows[38].top;
        controller.images_viewport_scrolled(top);
    }
    settle();
    row_updates(&|c| c.select_frame(39));
    assert_eq!(row_updates(&|c| c.select_frame(40)), 2);
    assert_eq!(row_updates(&|c| c.toggle_frame_excluded(40)), 1);

    // A chip's hue is its index over the frame count, so a removal repaints
    // most chips: it notifies every published row whose shown data differs,
    // and nothing else.
    let shown = || {
        use slint::Model;
        app.global::<Shell>()
            .get_images_rows()
            .iter()
            .collect::<Vec<_>>()
    };
    let old = shown();
    let old_panel = controller.lock().unwrap().images_panel();
    let removed = row_updates(&|c| c.remove_frame(98));
    let new = shown();
    let new_panel = controller.lock().unwrap().images_panel();
    assert_eq!(new.len(), old.len(), "the window keeps its rows");
    let changed = old
        .iter()
        .map(|row| row.index as usize)
        .filter(|&index| new_panel.rows[index] != old_panel.rows[index])
        .count();
    assert_eq!(
        removed, changed as u64,
        "the bridge updates each changed published row and nothing else"
    );
    assert_eq!(counters().0, before.0, "no edit re-read the disk");
}

/// A one-row scroll of the list notifies at most the published window, and
/// the same number of rows at 61 and at 300 frames.
#[test]
fn image_scroll_step_notifies_at_most_the_published_window() {
    // Timing accounting is process-global, so this runs alone in a child.
    if common::ran_in_child("images::image_scroll_step_notifies_at_most_the_published_window") {
        return;
    }
    use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};
    use slint::ComponentHandle;
    use std::sync::{Arc, Mutex};

    enable_trace_accounting();
    common::init_window_backend();
    let row_updates = || timing_snapshot().expect("accounting is on").row_updates;
    let mut notified = Vec::new();
    for frames in [61, 300] {
        let app = focusforge_gui::AppWindow::new().unwrap();
        app.window().set_size(slint::PhysicalSize::new(1440, 900));
        let controller = Arc::new(Mutex::new(controller_with_list_frames(
            &format!("images_scroll_step_{frames}"),
            frames,
        )));
        let _installed = focusforge_gui::bridge::install(
            &app,
            controller.clone(),
            common::empty_canvas(),
            std::rc::Rc::new(std::cell::RefCell::new(None)),
        );
        app.global::<Shell>().set_project_loaded(true);
        app.global::<Shell>().set_dock_tab("images".into());
        common::republish_after_layout(&app, &controller);
        controller
            .lock()
            .unwrap()
            .images_viewport_scrolled(20.0 * ROW_HEIGHT);
        common::republish_after_layout(&app, &controller);
        let window = {
            let c = controller.lock().unwrap();
            c.published_image_rows(&c.images_panel()).len()
        };
        assert!(
            window > 2 && window < frames,
            "{frames}: the list publishes a window, {window} rows"
        );

        let before = row_updates();
        controller
            .lock()
            .unwrap()
            .images_viewport_scrolled(21.0 * ROW_HEIGHT);
        common::republish_after_layout(&app, &controller);
        let step = row_updates() - before;
        println!("{frames} frames: one row of scroll notifies {step} of {window} published rows");
        assert!(
            step <= window as u64,
            "{frames}: {step} rows notified, window {window}"
        );
        notified.push(step);
    }
    assert_eq!(
        notified[0], notified[1],
        "the rows a scroll step notifies do not grow with the frame count"
    );
}

/// Kind, name, full name, index, top, selected, excluded and badges.
type ShownImageRow = (String, String, String, i32, f32, bool, bool, Vec<String>);

/// What an images row shows, without its preview image; `badges` by content,
/// since its model compares by identity.
fn shown_image_rows(app: &focusforge_gui::AppWindow) -> Vec<ShownImageRow> {
    use slint::Model;
    app.global::<Shell>()
        .get_images_rows()
        .iter()
        .map(|row| {
            (
                row.kind.to_string(),
                row.name.to_string(),
                row.full_name.to_string(),
                row.index,
                row.top,
                row.selected,
                row.excluded,
                row.badges.iter().map(|badge| badge.to_string()).collect(),
            )
        })
        .collect()
}

/// A switch between tabs of different frame counts, "+", closing every tab
/// and a reopen push the active tab's rows only, as a fresh window shows
/// them, and an empty state empties the list.
#[test]
fn panel_models_follow_tab_switch_and_empty_state() {
    use slint::ComponentHandle;
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let name = "images_panel_models_tab_switch";
    let mut controller = common::controller_with_frames(name, 3);
    let second = common::tree(&format!("{name}_second"));
    for i in 0..2 {
        common::copy_frame(&second, &format!("s{i}.tif"), i + 1);
    }
    common::open_and_settle(&mut controller, std::slice::from_ref(&second));
    let controller = Arc::new(Mutex::new(controller));
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    let show = |step: &str| {
        common::republish_after_layout(&app, &controller);
        let fresh = focusforge_gui::AppWindow::new().unwrap();
        focusforge_gui::bridge::push_images_panel(&fresh, &controller.lock().unwrap());
        let shown = shown_image_rows(&app);
        assert_eq!(
            shown,
            shown_image_rows(&fresh),
            "{step}: the active tab's rows"
        );
        shown.len()
    };

    let second_rows = show("the last opened tab");
    controller.lock().unwrap().select_project(0);
    let first_rows = show("the first tab");
    assert_ne!(
        first_rows, second_rows,
        "the tabs hold different row counts"
    );
    controller.lock().unwrap().select_plus();
    assert_eq!(show("+"), 0, "+ empties the list");
    controller.lock().unwrap().select_project(1);
    assert_eq!(show("back to the second tab"), second_rows);
    let now = Instant::now();
    controller.lock().unwrap().close_project_at(1, now);
    assert_eq!(show("the second tab closed"), first_rows);
    controller
        .lock()
        .unwrap()
        .close_project_at(0, now + AppController::CLOSE_DEBOUNCE * 2);
    assert_eq!(show("every tab closed"), 0, "no tab empties the list");
    common::open_and_settle(
        &mut controller.lock().unwrap(),
        std::slice::from_ref(&second),
    );
    assert_eq!(show("reopened"), second_rows);
}

/// The panel's row model with every index the list reads recorded. The
/// bridge still finds and edits the retained `VecModel` inside, since
/// `as_any` forwards to it.
#[derive(Default)]
struct ReadCountingRows {
    rows: slint::VecModel<focusforge_gui::ImageRowView>,
    read: std::rc::Rc<ReadIndices>,
}

#[derive(Default)]
struct ReadIndices(std::cell::RefCell<std::collections::BTreeSet<usize>>);

impl ReadIndices {
    fn take(&self) -> std::collections::BTreeSet<usize> {
        std::mem::take(&mut self.0.borrow_mut())
    }
}

impl slint::Model for ReadCountingRows {
    type Data = focusforge_gui::ImageRowView;

    fn row_count(&self) -> usize {
        self.rows.row_count()
    }

    fn row_data(&self, row: usize) -> Option<Self::Data> {
        self.read.0.borrow_mut().insert(row);
        self.rows.row_data(row)
    }

    fn model_tracker(&self) -> &dyn slint::ModelTracker {
        self.rows.model_tracker()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        &self.rows
    }
}

#[test]
fn a_thousand_rows_instantiate_only_the_visible_window() {
    use i_slint_backend_testing::ElementQuery;
    use slint::{ComponentHandle, Model};
    use std::sync::{Arc, Mutex};

    let root = tree("images_thousand_rows_frames");
    for i in 0..1000 {
        write_timed(&root, &format!("{i:04}.tif"), Some("2026:08:29 10:00:00"));
    }
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root]),
        OpenOutcome::Opened(_)
    ));
    let last = controller
        .images_panel()
        .rows
        .last()
        .expect("a thousand rows")
        .name
        .clone();

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let controller = Arc::new(Mutex::new(controller));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    let rows = ReadCountingRows::default();
    let read = rows.read.clone();
    app.global::<Shell>()
        .set_images_rows(slint::ModelRc::new(rows));
    focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
    common::republish_after_layout(&app, &controller);

    let list = mounted(&app, "FFImagesPanel::list");
    let height = list.size().height;
    assert!(
        height > 0.0 && height < 900.0,
        "the list is bounded by the window: {height}"
    );
    let bound = (height / ROW_HEIGHT).ceil() as usize + 2;
    let instantiated = || {
        ElementQuery::from_root(&app)
            .match_id("FFImageRow::area")
            .find_all()
            .len()
    };
    let shown = instantiated();
    let at_top = read.take();
    assert!(
        !at_top.is_empty() && at_top.len() <= bound && shown <= bound,
        "{} rows read at the top, bound {bound}",
        at_top.len()
    );

    app.global::<Shell>().set_images_list_viewport_y(-1.0e7);
    common::republish_after_layout(&app, &controller);
    let shown = instantiated();
    let at_end = read.take();
    assert!(
        at_end.len() <= bound && shown <= bound,
        "{} rows read at the end, bound {bound}",
        at_end.len()
    );
    let published = app.global::<Shell>().get_images_rows();
    assert!(
        published.row_count() <= bound
            && published
                .row_data(published.row_count() - 1)
                .is_some_and(|row| row.index == 999),
        "the published window reaches the end: {} rows",
        published.row_count()
    );
    assert!(
        labelled(&app, &last) > 0,
        "the last row, {last}, is reachable"
    );
}

#[test]
fn a_source_drag_survives_leaving_the_viewport_and_row_recycling() {
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let controller = Arc::new(Mutex::new(controller_with_list_frames(
        "images_source_drag_recycling",
        40,
    )));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    let settle = || {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
        focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    };
    let dispatch = |event: WindowEvent| {
        app.window().dispatch_event(event);
        settle();
    };
    settle();

    let list = mounted(&app, "FFImagesPanel::list");
    let (top, height) = (list.absolute_position().y, list.size().height);
    let at = |y: f32| source_drag_point(&app, y);
    let press = at(top + 1.5 * ROW_HEIGHT);
    dispatch(WindowEvent::PointerMoved { position: press });
    dispatch(WindowEvent::PointerPressed {
        position: press,
        button: PointerEventButton::Left,
    });
    assert_eq!(controller.lock().unwrap().dragging_row(), Some(1));

    dispatch(WindowEvent::PointerMoved {
        position: at(top - 200.0),
    });
    assert_eq!(
        controller.lock().unwrap().drag_offset(),
        -ROW_HEIGHT,
        "moves above the list still arrive, clamped to the first slot"
    );
    dispatch(WindowEvent::PointerMoved {
        position: at(top + height + 200.0),
    });
    assert!(
        controller.lock().unwrap().drag_offset() > 0.0,
        "moves below the list still arrive"
    );
    dispatch(WindowEvent::PointerMoved { position: press });
    assert_eq!(controller.lock().unwrap().drag_offset(), 0.0);
    assert_eq!(
        labelled(&app, "01.tif"),
        1,
        "returning to origin removes the floating copy"
    );
    assert!(
        ElementQuery::from_root(&app)
            .match_id("FFImagesPanel::drag-capture")
            .find_first()
            .is_some(),
        "a drag that already moved retains capture through a zero offset"
    );

    {
        let mut c = controller.lock().unwrap();
        c.images_scrollbar_pointer(PointerKind::Down, height);
        c.images_scrollbar_pointer(PointerKind::Up, height);
    }
    settle();
    assert!(controller.lock().unwrap().images_scroll_y() > 3.0 * ROW_HEIGHT);
    assert_eq!(
        labelled(&app, "01.tif"),
        0,
        "row 1 scrolled out of the list"
    );
    assert_eq!(controller.lock().unwrap().dragging_row(), Some(1));

    let release = at(top + height - 0.5 * ROW_HEIGHT);
    dispatch(WindowEvent::PointerMoved { position: release });
    dispatch(WindowEvent::PointerReleased {
        position: release,
        button: PointerEventButton::Left,
    });
    let mut c = controller.lock().unwrap();
    assert_eq!(c.dragging_row(), None);
    let names: Vec<String> = c.images_panel().rows.into_iter().map(|r| r.name).collect();
    assert_eq!(
        names[39], "01.tif",
        "the dragged source lands on the last row"
    );
    assert_eq!(names[1], "02.tif");

    c.frame_drag_pointer(40, PointerKind::Down, 0.0);
    assert_eq!(c.dragging_row(), None, "no drag starts past the end");
    std::fs::remove_file(
        PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join("images_source_drag_recycling_frames")
            .join("00.tif"),
    )
    .unwrap();
    assert!(!c.start_fuse());
    assert!(c.images_panel().rows[0].unresolved);
    c.frame_drag_pointer(0, PointerKind::Down, 5.0);
    assert_eq!(
        c.dragging_row(),
        None,
        "no drag starts on an unresolved row"
    );
}

// ---------------------------------------------------------------------
// The two non-destructive footer alternatives.
// ---------------------------------------------------------------------

#[test]
fn exclude_instead_excludes_the_frame_and_clears_the_warning() {
    let mut controller = controller_with_frames("exclude_instead_excludes", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));

    controller.remove_frame(0);
    assert!(controller.pending_frame_change().is_some());
    assert!(controller.exclude_instead());
    assert!(controller.pending_frame_change().is_none());

    let rows = common::frame_rows(&controller);
    assert_eq!(rows.len(), 2, "excluding keeps both rows, unlike removing");
    assert!(rows[0].excluded);
    assert_eq!(
        controller.checkpoint_count(),
        Some(1),
        "excluding never re-fuses"
    );
}

#[test]
fn exclude_instead_is_a_no_op_off_a_remove_warning() {
    let mut controller = controller_with_frames("exclude_instead_wrong_kind", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));

    let extra = write_timed(&tree("exclude_instead_wrong_kind_extra"), "extra.tif", None);
    common::add_and_settle(&mut controller, &[extra]).expect("the add must not refuse");
    assert!(controller.pending_frame_change().is_some());
    assert!(!controller.exclude_instead());
    assert!(
        controller.pending_frame_change().is_some(),
        "an Add warning is untouched by Exclude instead"
    );
}

#[test]
fn new_project_instead_opens_a_second_tab_and_leaves_the_first_alone() {
    let mut controller = controller_with_frames("new_project_instead", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.checkpoint_count(), Some(1));

    controller.remove_frame(0);
    assert!(controller.pending_frame_change().is_some());
    assert!(controller.new_project_instead());
    assert!(controller.pending_frame_change().is_none());

    let tabs = controller.project_tabs();
    assert_eq!(tabs.len(), 2, "a second tab opened");
    assert!(tabs[1].unsaved);
    assert!(tabs[1].selected, "the new tab becomes active");

    // The first tab is untouched: still 2 frames, still one checkpoint.
    controller.select_project(0);
    assert_eq!(common::frame_rows(&controller).len(), 2);
    assert_eq!(controller.checkpoint_count(), Some(1));

    controller.select_project(1);
    assert_eq!(
        controller.images_panel().rows.len(),
        2,
        "the new tab starts from the same frame set"
    );
    assert_eq!(controller.checkpoint_count(), Some(0));
}

#[test]
fn switching_tabs_dismisses_a_stale_frame_set_warning() {
    let mut controller = controller_with_frames("switching_tabs_dismisses_warning", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.checkpoint_count(), Some(1));

    controller.remove_frame(0);
    assert!(
        controller.pending_frame_change().is_some(),
        "removing on a fused tab queues the warning"
    );

    let root = tree("switching_tabs_dismisses_warning_second");
    for i in 0..2 {
        copy_frame(&root, &format!("{i:02}.tif"), i);
    }
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root]),
        OpenOutcome::Opened(_)
    ));
    assert_eq!(
        controller.checkpoint_count(),
        Some(0),
        "the newly opened tab starts fresh"
    );
    assert!(
        controller.pending_frame_change().is_none(),
        "a warning queued on a different tab must not bleed into this one"
    );

    controller.select_project(0);
    assert!(
        controller.pending_frame_change().is_none(),
        "switching back does not resurrect the dismissed warning"
    );
}

/// `(x, y, width, height)` in window coordinates.
type Rect = (f32, f32, f32, f32);

/// `FFModalPanel::panel` and every `FFButton` of the open warning's footer.
fn frame_warning_rects(app: &focusforge_gui::AppWindow) -> (Rect, Vec<Rect>) {
    use i_slint_backend_testing::{ElementHandle, ElementQuery};

    let rect = |element: &ElementHandle| {
        let position = element.absolute_position();
        let size = element.size();
        (position.x, position.y, size.width, size.height)
    };
    let panel = ElementQuery::from_root(app)
        .match_id("FFModalPanel::panel")
        .find_first()
        .expect("the open warning's panel is in the tree");
    let footer = ElementQuery::from_root(app)
        .match_type_name("FFDialogFooter")
        .find_first()
        .expect("the open warning shows its footer");
    let buttons = footer
        .query_descendants()
        .match_type_name("FFButton")
        .find_all();
    (rect(&panel), buttons.iter().map(rect).collect())
}

// tier: synthetic; layer: GUI view
#[test]
fn frame_set_warning_footer_fits_every_button() {
    use slint::ComponentHandle;

    common::init_window_backend();
    // (secondary, tertiary, confirm, expected panel width)
    let cases = [
        (
            "Exclude instead",
            "New project instead",
            "Remove and fuse again",
            640.0,
        ),
        ("Keep existing", "", "Replace", 480.0),
    ];
    for (secondary, tertiary, confirm, panel_width) in cases {
        let app = focusforge_gui::AppWindow::new().unwrap();
        app.window().set_size(slint::PhysicalSize::new(1440, 900));
        app.global::<Shell>()
            .set_frame_warning_title("A frame-set question".into());
        app.global::<Shell>().set_frame_warning_body("Body".into());
        app.global::<Shell>().set_frame_warning_info("Info".into());
        app.global::<Shell>()
            .set_frame_warning_secondary_label(secondary.into());
        app.global::<Shell>()
            .set_frame_warning_tertiary_label(tertiary.into());
        app.global::<Shell>()
            .set_frame_warning_confirm_label(confirm.into());
        app.global::<Shell>().set_frame_warning_open(true);

        let (panel, buttons) = frame_warning_rects(&app);
        assert_eq!(panel.2, panel_width, "{secondary}: the panel's width");
        let expected = if tertiary.is_empty() { 3 } else { 4 };
        assert_eq!(
            buttons.len(),
            expected,
            "{secondary}: Cancel plus the labels set"
        );
        for (i, button) in buttons.iter().enumerate() {
            assert!(
                button.0 >= panel.0
                    && button.0 + button.2 <= panel.0 + panel.2
                    && button.1 >= panel.1
                    && button.1 + button.3 <= panel.1 + panel.3,
                "{secondary}: button {i} {button:?} lies inside the panel {panel:?}"
            );
            if let Some(next) = buttons.get(i + 1) {
                assert!(
                    button.0 + button.2 <= next.0,
                    "{secondary}: button {i} {button:?} ends before button {} {next:?}",
                    i + 1
                );
            }
        }
    }
}

// tier: mantis-64; layer: GUI view
#[test]
fn remove_question_new_project_button_opens_a_second_tab() {
    use slint::ComponentHandle;
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));

    let mut controller = controller_with_frames("remove_question_new_project_button", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    controller.remove_frame(0);
    assert!(controller.pending_frame_change().is_some());

    let controller = Arc::new(Mutex::new(controller));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
    assert_eq!(
        app.global::<Shell>().get_frame_warning_secondary_label(),
        "Exclude instead"
    );
    assert_eq!(
        app.global::<Shell>().get_frame_warning_tertiary_label(),
        "New project instead"
    );

    app.global::<Shell>()
        .invoke_frame_warning_tertiary_pressed();

    let mut controller = controller.lock().unwrap();
    assert!(controller.pending_frame_change().is_none());
    assert_eq!(controller.project_tabs().len(), 2, "a second tab opened");
    controller.select_project(0);
    assert_eq!(common::frame_rows(&controller).len(), 2);
    assert_eq!(controller.checkpoint_count(), Some(1));
    controller.select_project(1);
    assert_eq!(controller.checkpoint_count(), Some(0));
}

// tier: mantis-64; layer: GUI view
#[test]
fn images_scrollbar_thumb_shows_only_while_rows_overflow() {
    use slint::ComponentHandle;
    use std::sync::{Arc, Mutex};

    let thumb_shown = |app: &focusforge_gui::AppWindow| {
        i_slint_backend_testing::ElementQuery::from_root(app)
            .match_id("FFImagesPanel::scrollbar")
            .find_first()
            .expect("the Images panel mounts its scrollbar")
            .query_descendants()
            .match_id("FFScrollbar::thumb")
            .find_first()
            .is_some()
    };

    common::init_window_backend();
    for (presentation, slug, short, tall) in [
        (SourcePresentation::List, "list", 260, 1600),
        (SourcePresentation::Large, "large", 700, 1600),
    ] {
        let app = focusforge_gui::AppWindow::new().unwrap();
        app.window().set_size(slint::PhysicalSize::new(1440, short));
        let mut controller =
            controller_with_frames_from("mantis-64", &format!("images_thumb_{slug}"), 3);
        controller.install_appearance(AppearanceSettings {
            presentation,
            ..AppearanceSettings::default()
        });
        let controller = Arc::new(Mutex::new(controller));
        let _installed = focusforge_gui::bridge::install(
            &app,
            controller.clone(),
            common::empty_canvas(),
            std::rc::Rc::new(std::cell::RefCell::new(None)),
        );
        app.global::<Shell>().set_project_loaded(true);
        focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
        assert!(
            thumb_shown(&app),
            "{slug}: three rows taller than the list in a {short} px window show a thumb"
        );

        app.window().set_size(slint::PhysicalSize::new(1440, tall));
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
        assert!(
            !thumb_shown(&app),
            "{slug}: the rows fit a {tall} px window, so no thumb"
        );
    }
}

#[test]
fn the_frame_set_warnings_footer_sits_at_the_panels_bottom_edge() {
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));

    let mut controller = controller_with_frames("dialog_footer_pinned", 2);
    assert!(controller.start_fuse());
    settle_to_stacking(&mut controller, Duration::from_secs(120));
    controller.remove_frame(0);
    assert!(controller.pending_frame_change().is_some());

    let controller = Arc::new(Mutex::new(controller));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());

    let panel = ElementQuery::from_root(&app)
        .match_id("FFModalPanel::panel")
        .find_first()
        .expect("the frame-set warning's own panel must be in the tree while it is open");
    let footer = ElementQuery::from_root(&app)
        .match_type_name("FFDialogFooter")
        .find_first()
        .expect("the warning shows its own footer");

    let panel_bottom = panel.absolute_position().y + panel.size().height;
    let footer_bottom = footer.absolute_position().y + footer.size().height;
    // `Theme.space-4`, 16px -- the panel's own uniform padding, which is
    // what the footer's bottom margin must equal once it is pinned.
    assert!(
        (panel_bottom - footer_bottom - 16.0).abs() < 1.0,
        "the footer must sit flush `space-4` above the panel's own bottom edge \
         regardless of how little body content precedes it: \
         panel bottom {panel_bottom}, footer bottom {footer_bottom}"
    );
}

// ---------------------------------------------------------------------
// Manual evidence generator: a 61-frame tree with real capture times, a
// handful absent, for `--open .scratch/timed-61/ --dock-tab images`.
// ---------------------------------------------------------------------

#[test]
#[ignore = "writes the 61-frame manual-evidence tree under .scratch/timed-61"]
fn write_the_61_frame_manual_evidence_tree() {
    let dir = common::workspace_root().join(".scratch").join("timed-61");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut sources = Vec::new();
    for i in 0..61u32 {
        let name = format!("IMG_98{i:02}.tif");
        // Every fifth frame carries no capture time -- the absent state the
        // rest of the tree's timed rows sit beside.
        let when = if i % 5 == 0 {
            None
        } else {
            Some(format!(
                "2026:08:29 14:{:02}:{:02}",
                12 + i / 60,
                (12 + i) % 60
            ))
        };
        let path = dir.join(name);
        write_frame_with_capture_time(&path, 4, 4, when.as_deref()).unwrap();
        sources.push(path);
    }
    // A directory mixing timed and untimed frames always proposes more than
    // one group, since `group_one_directory` appends the untimed frames as
    // their own group. Sealing directly into a sibling directory answers
    // that grouping question as "open as one project" would, without the
    // composite/Z-Map ever sitting beside the source frames.
    seal_project_with_sources(&dir.join("sealed"), &sources);
}

/// Confirming a frame-set change in the window starts a re-fuse that settles
/// through the window's own job timer.
#[test]
fn confirming_a_frame_change_in_the_window_settles_its_refuse() {
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    let mut controller = controller_with_frames("frame_change_refuse_window", 3);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120)).expect("the fuse settles");
    controller.set_mode(ShellMode::Stacking);
    controller.remove_frame(1);
    assert!(controller.pending_frame_change().is_some());

    let controller = Arc::new(Mutex::new(controller));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
    assert!(app.global::<Shell>().get_frame_warning_open());

    app.global::<Shell>().invoke_frame_warning_confirmed();
    assert!(controller.lock().unwrap().any_job_running());
    let start = Instant::now();
    while controller.lock().unwrap().any_job_running() {
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "the window's job timer never settled the re-fuse"
        );
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(100));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(controller.lock().unwrap().checkpoint_count(), Some(2));
}

#[test]
fn source_row_actions_and_panel_header_buttons_carry_their_names() {
    use i_slint_backend_testing::{AccessibleRole, ElementQuery};
    use slint::ComponentHandle;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_project_loaded(true);
    let named = |id: &str| {
        let handle = ElementQuery::from_root(&app)
            .match_id(id)
            .find_first()
            .unwrap_or_else(|| panic!("{id} is mounted"));
        assert_eq!(
            handle.accessible_role(),
            Some(AccessibleRole::Button),
            "{id}"
        );
        handle.accessible_label().unwrap_or_default().to_string()
    };

    for presentation in ["list", "image-list", "large"] {
        app.global::<Shell>()
            .set_images_presentation(presentation.into());
        for (excluded, exclude_label) in [(false, "Exclude"), (true, "Include")] {
            let row = focusforge_gui::ImageRowView {
                kind: "frame".into(),
                method: "".into(),
                strokes: "".into(),
                badges: Default::default(),
                collapsed: false,
                warning: "".into(),
                top: 0.0,
                height: presentation_row_height(presentation),
                index: 0,
                chip: slint::Color::from_rgb_u8(220, 201, 55),
                name: "IMG_9819.tif".into(),
                time_text: "16:42:09".into(),
                position_text: "Frame 1".into(),
                full_name: "".into(),
                excluded,
                unresolved: false,
                selected: false,
                hovered: true,
                focused: false,
                job_disabled: false,
                preview: slint::Image::default(),
                preview_state: "ready".into(),
            };
            app.global::<Shell>()
                .set_images_rows(std::rc::Rc::new(slint::VecModel::from(vec![row])).into());
            i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
            assert_eq!(
                named(&format!("FFImageRow::{presentation}-exclude-button")),
                exclude_label,
                "{presentation}, excluded {excluded}"
            );
            assert_eq!(
                named(&format!("FFImageRow::{presentation}-remove-button")),
                "Remove"
            );
        }
    }
    assert_eq!(named("FFImagesPanel::add-button"), "Add images");
    assert_eq!(named("FFImagesPanel::sort-button"), "Sort");
}

// ---------------------------------------------------------------------
// The editor list's Results and Frames groups.
// ---------------------------------------------------------------------

use focusforge_core::project::Project;
use focusforge_core::project::container::{ContainerWriter, Index};
use focusforge_core::zmap::checkpoint_color;
use focusforge_gui::images::RowKind;

fn method_label(id: &str) -> String {
    focusforge_core::registry::find_stack(id)
        .map(|algorithm| algorithm.display_name().to_string())
        .unwrap_or_else(|_| id.to_string())
}

fn results_of(controller: &AppController) -> Vec<ImageRow> {
    controller
        .images_panel()
        .rows
        .into_iter()
        .filter(|row| row.kind == RowKind::Checkpoint)
        .collect()
}

fn result<'a>(rows: &'a [ImageRow], key: &str) -> &'a ImageRow {
    rows.iter()
        .find(|row| row.key.as_deref() == Some(key))
        .unwrap_or_else(|| panic!("no Results row for {key}"))
}

fn badges_of(rows: &[ImageRow], key: &str) -> Vec<String> {
    let badges = &result(rows, key).badges;
    badges
        .iter()
        .map(|&badge| english(&Text::new(badge)))
        .collect()
}

/// Three `mantis-64` frames fused twice by different methods and saved, then
/// two retouches saved on top (one stroke, then three), the second row
/// labelled and the first fuse's neighbour stripped of its colour number;
/// `head_label` names the last retouch as well.
/// Returns the edited project and its ids in creation order.
fn saved_chain(name: &str, head_label: Option<&str>) -> (PathBuf, Vec<String>) {
    let mut controller = common::controller_with_frames(name, 3);
    fuse(&mut controller);
    let (path, a, b) = common::save_two_fuses(&mut controller);
    open_session(&mut controller);
    retouch(&mut controller, &[14]);
    retouch(&mut controller, &[24, 34, 44]);
    assert!(controller.save_active_project(|_| panic!("a saved tab never asks where")));

    let ids: Vec<String> = Project::open(&path)
        .expect("the saved project opens")
        .history()
        .all()
        .into_iter()
        .rev()
        .map(|checkpoint| checkpoint.id.clone())
        .collect();
    assert_eq!(ids.len(), 4, "two fuses and two retouches");
    assert_eq!((&ids[0], &ids[1]), (&a, &b));

    let edited = path.with_file_name("edited.ffp");
    let index = Index::read(&path).unwrap();
    let mut writer = ContainerWriter::create(&edited).unwrap();
    for entry in index.names() {
        let mut bytes = index.read_entry(&path, entry).unwrap();
        if entry.starts_with("checkpoints/") {
            let mut record: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let id = record["id"].as_str().unwrap().to_string();
            if id == ids[1] {
                record.as_object_mut().unwrap().remove("colour_index");
            }
            if id == ids[2] {
                record["label"] = "Halo fix".into();
            }
            if let (true, Some(label)) = (id == ids[3], head_label) {
                record["label"] = label.into();
            }
            bytes = serde_json::to_vec(&record).unwrap();
        }
        writer.put_bytes(entry, &bytes).unwrap();
    }
    writer.finish().unwrap();
    (edited, ids)
}

/// [`saved_chain`] reopened in a fresh controller, in the editor on its head.
fn reopened_chain(name: &str) -> (AppController, PathBuf, Vec<String>) {
    reopened_chain_headed(name, None)
}

/// [`reopened_chain`] whose head carries `head_label`.
fn reopened_chain_headed(
    name: &str,
    head_label: Option<&str>,
) -> (AppController, PathBuf, Vec<String>) {
    let (path, ids) = saved_chain(name, head_label);
    let mut controller = common::scratch_controller(&format!("{name}_reopened"));
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&path)),
        OpenOutcome::Opened(_)
    ));
    open_session(&mut controller);
    (controller, path, ids)
}

/// Three frames fused in memory with the last one excluded the second time
/// (`held:0` over three frames, `held:1` over two) and, with `aligned`, a
/// third time by another aligner (`held:2`). The editor is on `held:1`.
fn grids_apart(name: &str, aligned: bool) -> AppController {
    let mut controller = common::controller_with_frames(name, 3);
    fuse(&mut controller);
    stop_editing(&mut controller);
    controller.toggle_frame_excluded(2);
    fuse(&mut controller);
    stop_editing(&mut controller);
    if aligned {
        controller.set_align_algorithm("pyramidal-ecc");
        assert!(controller.start_fuse());
        common::settle_all(&mut controller);
        if controller.pending_divergence().is_some() {
            controller.keep_fused().expect("the parked result is kept");
        }
        stop_editing(&mut controller);
    }
    assert_eq!(panel_ids(&controller).len(), 2 + usize::from(aligned));
    select_panel_row(&mut controller, "held:1");
    assert!(controller.set_mode(ShellMode::Editor));
    controller
}

/// Stages a black `side`-square composite and Z-map under `dir` for a
/// sourceless seal or append.
fn stage_square(dir: &Path, side: u32) -> (PathBuf, PathBuf) {
    use focusforge_core::io::{Rect, TiffSpec, TiffWriter};
    use focusforge_core::zmap::{ZMapInfo, ZMapWriter};

    let composite = dir.join(format!("composite-{side}.tif"));
    let zmap = dir.join(format!("zmap-{side}.tif"));
    let full = Rect::new(0, 0, side, side);
    let pixels = (side * side) as usize;
    let mut writer = TiffWriter::create(
        &composite,
        TiffSpec {
            width: side,
            height: side,
            samples_per_pixel: 3,
            description: Some("staged".to_string()),
        },
    )
    .unwrap();
    writer.write_tile(full, &vec![0u16; pixels * 3]).unwrap();
    writer.finish().unwrap();
    let mut map = ZMapWriter::create(&zmap, ZMapInfo::new(side, side, 1).unwrap()).unwrap();
    map.write_tile(full, &vec![0u16; pixels]).unwrap();
    map.finish().unwrap();
    (composite, zmap)
}

/// A sourceless project in `dir`: an 8x8 fuse with three retouches, then a
/// 4x4 fuse appended on top with a linear chain of `retouches` more. The
/// head is the chain's last retouch, so the 8x8 rows never share its grid.
fn long_op_chain(dir: &Path, retouches: usize) -> PathBuf {
    use focusforge_core::io::RawPrecision;
    use focusforge_core::params::ParamValues;
    use focusforge_core::project::{
        AppendRequest, Metrics, Op, Point, SealRequest, append_at_precision, append_op_chain,
        seal_at_precision,
    };

    let path = dir.join("chain.ffp");
    let t0 = 1_756_468_800;
    let strokes = |n: usize| -> Vec<Op> {
        (0..n)
            .map(|_| Op::frame_stroke(0, vec![Point { x: 1, y: 1 }], 0.5, 0.0))
            .collect()
    };
    let params = ParamValues::new();
    let (composite, zmap) = stage_square(dir, 8);
    seal_at_precision(
        SealRequest {
            project_path: &path,
            staged_composite: &composite,
            staged_zmap: &zmap,
            sources: &[],
            algorithm: "laplacian-pyramid",
            params: &params,
            align: None,
            registration: focusforge_core::align::Registration::default(),
            composite_description: "staged".to_string(),
            label: None,
            metrics: Metrics::default(),
        },
        t0,
        RawPrecision::default(),
    )
    .expect("the 8x8 fuse seals");
    append_op_chain(&path, None, strokes(3), None, t0 + 60).expect("the 8x8 retouches append");
    let (composite, zmap) = stage_square(dir, 4);
    append_at_precision(
        AppendRequest {
            project_path: &path,
            staged_composite: &composite,
            staged_zmap: &zmap,
            sources: &[],
            algorithm: "laplacian-pyramid",
            params: &params,
            align: None,
            registration: focusforge_core::align::Registration::default(),
            composite_description: "staged".to_string(),
            label: None,
            metrics: Metrics::default(),
        },
        t0 + 120,
        None,
    )
    .expect("the 4x4 fuse appends");
    append_op_chain(&path, None, strokes(retouches), None, t0 + 180)
        .expect("the 4x4 retouches append");
    path
}

/// FNV-1a over `rows`' debug text, with the time texts blanked because the
/// local time zone writes them and the empty lookup lists of worded texts left
/// out.
fn rows_digest(rows: &[ImageRow]) -> u64 {
    let rows: Vec<ImageRow> = rows
        .iter()
        .cloned()
        .map(|mut row| {
            row.trailing_text.clear();
            row
        })
        .collect();
    format!("{rows:?}")
        .replace(", lookups: []", "")
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

/// [`long_op_chain`] opened in the editor on its head, with the middle
/// retouch chosen as the brush source.
fn editor_on_long_chain(name: &str, retouches: usize) -> AppController {
    let path = long_op_chain(&common::tree(name), retouches);
    let mut controller = common::scratch_controller(&format!("{name}_open"));
    assert!(matches!(
        common::open_and_settle(&mut controller, &[path]),
        OpenOutcome::Opened(_)
    ));
    assert!(controller.set_mode(ShellMode::Editor), "the editor opens");
    let first = controller
        .images_panel()
        .rows
        .iter()
        .position(|row| row.kind == RowKind::Checkpoint)
        .expect("a Results row");
    controller.select_image_row(first + retouches / 2);
    controller
}

#[test]
fn editor_rows_on_a_long_op_chain_match_the_pin() {
    let mut digests = Vec::new();
    for retouches in [50, 500] {
        let controller =
            editor_on_long_chain(&format!("editor_rows_long_chain_{retouches}"), retouches);
        let rows = controller.images_panel().rows;
        let listed = rows
            .iter()
            .filter(|row| row.kind == RowKind::Checkpoint)
            .count();
        assert_eq!(
            listed,
            retouches + 1,
            "{retouches}: the 4x4 fuse and its retouches are listed"
        );
        let hidden = rows
            .iter()
            .find(|row| row.kind == RowKind::Hidden)
            .expect("the 8x8 rows are hidden");
        assert_eq!(hidden.reasons, [Text::new(TextKey::HiddenSize).count(4)]);
        assert_eq!(
            rows.iter().filter(|row| row.selected).count(),
            1,
            "{retouches}: the chosen source alone is selected"
        );
        digests.push(rows_digest(&rows));
    }
    assert_eq!(
        digests,
        [13_010_964_508_289_146_775, 2_884_994_395_740_804_587],
        "rows, hidden counts and selection match the pin at 50 and 500 retouches"
    );
}

#[test]
#[ignore = "measurement: prints the editor list's build time over 50- and 500-retouch chains"]
fn editor_rows_build_time_on_a_long_op_chain() {
    for retouches in [50, 500] {
        let controller =
            editor_on_long_chain(&format!("editor_rows_build_time_{retouches}"), retouches);
        let start = Instant::now();
        for _ in 0..5 {
            std::hint::black_box(controller.images_panel());
        }
        println!(
            "{retouches} retouches: {:.2} ms per images_panel build",
            start.elapsed().as_secs_f64() * 1000.0 / 5.0
        );
    }
}

fn frame_count(controller: &AppController) -> usize {
    controller
        .images_panel()
        .rows
        .iter()
        .filter(|row| row.kind == RowKind::Frame)
        .count()
}

#[test]
fn results_group() {
    let mut controller = common::controller_with_frames("results_group", 3);
    fuse(&mut controller);
    common::save_two_fuses(&mut controller);
    open_session(&mut controller);
    retouch(&mut controller, &[20]);
    fuse(&mut controller);

    let ids = panel_ids(&controller);
    assert_eq!(ids.len(), 4, "two saved fuses, a held retouch, a held fuse");
    assert!(ids.iter().any(|id| id == "held:0") && ids.iter().any(|id| id == "held:1"));

    let panel = controller.images_panel();
    let kinds: Vec<_> = panel.rows.iter().map(|row| row.kind).collect();
    let mut expected = vec![RowKind::ResultsHeading];
    expected.extend([RowKind::Checkpoint; 4]);
    expected.push(RowKind::FramesHeading);
    expected.extend([RowKind::Frame; 3]);
    assert_eq!(kinds, expected, "no hidden line while every grid matches");
    assert_eq!(
        panel.rows[0].trailing_text, "4",
        "the heading counts the rows"
    );
    let keys: Vec<_> = panel.rows[1..5]
        .iter()
        .map(|row| row.key.clone().unwrap())
        .collect();
    assert_eq!(keys, ids, "checkpoint-panel order");
    assert_eq!(panel.rows[5].trailing_text, "3");
    for (i, row) in panel.rows[6..].iter().enumerate() {
        assert_eq!(row.frame, Some(i), "a frame row names its frame");
        assert!(row.key.is_none());
    }

    // A row waiting to be deleted is left out and uncounted.
    assert!(controller.queue_checkpoint_delete("held:0"));
    let panel = controller.images_panel();
    assert_eq!(panel.rows[0].trailing_text, "3");
    let keys: Vec<_> = results_of(&controller)
        .into_iter()
        .map(|row| row.key.unwrap())
        .collect();
    assert_eq!(keys, panel_ids(&controller));
    assert!(!keys.iter().any(|key| key == "held:0"));
}

#[test]
fn checkpoint_row_text() {
    let (mut controller, path, ids) = reopened_chain("checkpoint_row_text");
    retouch(&mut controller, &[20]);

    let project = Project::open(&path).unwrap();
    let history = project.history();
    let [a, b, r1, r3] = [0, 1, 2, 3].map(|i| history.get(&ids[i]).unwrap());
    assert_eq!(b.colour_index, None, "the stripped record stores no number");
    assert!(a.colour_index.is_some() && r1.colour_index.is_some());
    assert_eq!(r1.ops.len(), 1);
    assert_eq!(r3.ops.len(), 3);
    assert_ne!(method_label(&a.algorithm), method_label(&b.algorithm));

    let rows = results_of(&controller);
    assert_eq!(rows.len(), 5, "four saved rows and the held retouch");
    let held_colour = history.next_colour_index();
    for (key, colour, method, strokes, name, time) in [
        ("held:0".to_string(), held_colour, &b.algorithm, 1, "", None),
        (
            ids[3].clone(),
            history.colour_index(&ids[3]).unwrap(),
            &r3.algorithm,
            3,
            "",
            Some(r3.created_at),
        ),
        (
            ids[2].clone(),
            history.colour_index(&ids[2]).unwrap(),
            &r1.algorithm,
            1,
            "Halo fix",
            Some(r1.created_at),
        ),
        // The derived number follows creation order.
        (ids[1].clone(), 1, &b.algorithm, 0, "", Some(b.created_at)),
        (
            ids[0].clone(),
            history.colour_index(&ids[0]).unwrap(),
            &a.algorithm,
            0,
            "",
            Some(a.created_at),
        ),
    ] {
        let row = result(&rows, &key);
        assert_eq!(row.chip, checkpoint_color(colour, 3), "{key}: colour");
        assert_eq!(&row.method, method, "{key}: method");
        assert_eq!(row.strokes, strokes, "{key}: strokes");
        assert_eq!(row.name, name, "{key}: name");
        assert_eq!(row.frame, None, "{key}: no position");
        if let Some(created) = time {
            assert_eq!(
                row.trailing_text,
                focusforge_gui::checkpoints::local_hhmmss(created),
                "{key}: time"
            );
        }
        assert_eq!(row.trailing_text.len(), 8, "{key}: HH:MM:SS");
        for text in [&row.method, &row.name] {
            assert!(!text.contains("Retouch"), "{key}: {text}");
        }
    }
    assert_eq!(result(&rows, &ids[2]).method, result(&rows, &ids[1]).method);
}

#[test]
fn checkpoint_badges() {
    let (mut controller, _, ids) = reopened_chain("checkpoint_badges");
    let none: [&str; 0] = [];

    // A saved retouched base marks the fuse it grew from.
    let rows = results_of(&controller);
    assert_eq!(badges_of(&rows, &ids[3]), ["Base"]);
    assert_eq!(badges_of(&rows, &ids[1]), ["Fusion"]);
    assert_eq!(badges_of(&rows, &ids[2]), none);
    assert_eq!(badges_of(&rows, &ids[0]), none);

    // A fused, unretouched base carries BASE alone.
    for fuse_id in [&ids[1], &ids[0]] {
        stop_editing(&mut controller);
        select_panel_row(&mut controller, fuse_id);
        open_session(&mut controller);
        let rows = results_of(&controller);
        for id in &ids {
            let expected: &[&str] = if id == fuse_id { &["Base"] } else { &[] };
            assert_eq!(badges_of(&rows, id), expected, "base {fuse_id}, row {id}");
        }
    }

    // A held retouch on an older saved fuse starts a branch.
    open_session(&mut controller);
    retouch(&mut controller, &[30]);
    let rows = results_of(&controller);
    assert_eq!(badges_of(&rows, "held:0"), ["Base", "Unsaved"]);
    assert_eq!(badges_of(&rows, &ids[0]), ["Fusion"]);
    for id in &ids[1..] {
        assert_eq!(badges_of(&rows, id), none, "row {id}");
    }

    // A held retouch on a held fuse.
    let mut unsaved = common::controller_with_frames("checkpoint_badges_held", 3);
    fuse(&mut unsaved);
    open_session(&mut unsaved);
    retouch(&mut unsaved, &[20]);
    let rows = results_of(&unsaved);
    assert_eq!(rows.len(), 2);
    assert_eq!(badges_of(&rows, "held:1"), ["Base", "Unsaved"]);
    assert_eq!(badges_of(&rows, "held:0"), ["Fusion", "Unsaved"]);
}

/// The hidden line's words as the window shows them.
fn shown_hidden_line(controller: &mut AppController) -> String {
    use slint::Model as _;
    common::init_window_backend();
    // Rows are published only inside the list's viewport.
    controller.set_images_viewport_height(10_000.0);
    let app = focusforge_gui::AppWindow::new().unwrap();
    focusforge_gui::bridge::push_images_panel(&app, controller);
    let rows = app.global::<Shell>().get_images_rows();
    let line = rows.iter().find(|row| row.kind == "hidden");
    line.expect("the hidden line").name.into()
}

#[test]
fn hidden_checkpoints_line() {
    // Two reasons at once, in `GridMismatch` order; the base alone is listed.
    let mut controller = grids_apart("hidden_checkpoints_line", true);
    let panel = controller.images_panel();
    assert_eq!(
        results_of(&controller)
            .iter()
            .map(|row| row.key.as_deref())
            .collect::<Vec<_>>(),
        [Some("held:1")]
    );
    let hidden: Vec<_> = panel
        .rows
        .iter()
        .filter(|row| row.kind == RowKind::Hidden)
        .collect();
    assert_eq!(hidden.len(), 1, "one combined line");
    assert_eq!(
        shown_hidden_line(&mut controller),
        "2 hidden: 1 different frames, 1 different alignment"
    );
    assert_eq!(
        hidden[0].height, 44.0,
        "several reasons wrap onto two lines"
    );
    assert_eq!(panel.rows[0].trailing_text, "1");

    // One reason names itself without a count.
    let mut controller = grids_apart("hidden_checkpoints_line_one", false);
    let panel = controller.images_panel();
    let hidden = panel
        .rows
        .iter()
        .find(|row| row.kind == RowKind::Hidden)
        .expect("the three-frame fuse is hidden");
    assert_eq!(
        shown_hidden_line(&mut controller),
        "1 hidden: different frames"
    );
    assert_eq!(hidden.height, 26.0);
    let keys: Vec<_> = results_of(&controller)
        .into_iter()
        .map(|row| row.key.unwrap())
        .collect();
    assert_eq!(keys, ["held:1"]);
}

#[test]
fn results_group_collapse() {
    let mut controller = grids_apart("results_group_collapse", true);
    let present = |controller: &mut AppController, presentation| {
        controller.install_appearance(AppearanceSettings {
            presentation,
            ..AppearanceSettings::default()
        });
    };
    present(&mut controller, SourcePresentation::ImageList);
    let open = controller.images_panel();
    let checkpoint_at = open
        .rows
        .iter()
        .position(|row| row.kind == RowKind::Checkpoint)
        .unwrap();
    controller.select_image_row(checkpoint_at);
    assert_eq!(controller.source_checkpoint().as_deref(), Some("held:1"));
    let edited = panel_selected(&controller);
    let before = controller.images_panel();
    assert!(before.rows[checkpoint_at].selected);
    assert!(
        before
            .rows
            .iter()
            .all(|row| row.kind != RowKind::Frame || !row.selected)
    );
    assert!(before.rows.iter().any(|row| row.kind == RowKind::Hidden));

    controller.select_image_row(0);
    let kinds = |controller: &AppController| {
        controller
            .images_panel()
            .rows
            .iter()
            .map(|row| row.kind)
            .collect::<Vec<_>>()
    };
    let mut collapsed = vec![RowKind::ResultsHeading, RowKind::FramesHeading];
    collapsed.extend(vec![RowKind::Frame; frame_count(&controller)]);
    assert_eq!(kinds(&controller), collapsed, "no rows, no hidden line");
    let panel = controller.images_panel();
    assert!(panel.rows[0].collapsed);
    assert_eq!(
        panel.rows[0].trailing_text, "1",
        "the heading keeps its count"
    );
    assert_eq!(controller.source_checkpoint().as_deref(), Some("held:1"));
    assert!(
        panel.rows.iter().all(|row| !row.selected),
        "no frame takes over"
    );
    assert_eq!(panel_selected(&controller), edited);
    assert_eq!(controller.images_panel(), panel, "a rebuild keeps the fold");

    for presentation in [
        SourcePresentation::List,
        SourcePresentation::Large,
        SourcePresentation::ImageList,
    ] {
        present(&mut controller, presentation);
        assert_eq!(kinds(&controller), collapsed, "{presentation:?}");
        assert_eq!(controller.source_checkpoint().as_deref(), Some("held:1"));
    }

    // Unfolding brings the selected row back.
    controller.select_image_row(0);
    assert_eq!(controller.images_panel(), before);

    // Folding Frames hides only the frame rows.
    let frames_at = before
        .rows
        .iter()
        .position(|row| row.kind == RowKind::FramesHeading)
        .unwrap();
    controller.select_image_row(frames_at);
    let panel = controller.images_panel();
    assert_eq!(panel.rows.len(), frames_at + 1);
    assert!(panel.rows[frames_at].collapsed);
    assert_eq!(controller.source_checkpoint().as_deref(), Some("held:1"));
}

#[test]
fn results_group_geometry() {
    const VIEWPORT: f32 = 150.0;
    let mut controller = grids_apart("results_group_geometry", true);
    controller.set_images_viewport_height(VIEWPORT);

    // The model rows the window reaches: those meeting the viewport and two
    // more on each side.
    let requests = |heights: &[(f32, bool)], scroll: f32| {
        let mut top = 0.0;
        let tops: Vec<f32> = heights
            .iter()
            .map(|(height, _)| {
                top += height;
                top - height
            })
            .collect();
        let count = heights.len();
        let first = (0..count)
            .find(|&i| tops[i] + heights[i].0 > scroll)
            .unwrap_or(count);
        let end = (0..count)
            .find(|&i| tops[i] >= scroll + VIEWPORT)
            .unwrap_or(count)
            .max(first);
        (first.saturating_sub(2)..(end + 2).min(count))
            .filter(|&i| heights[i].1)
            .count()
    };

    for (presentation, row) in [
        (SourcePresentation::ImageList, IMAGE_LIST_ROW_HEIGHT),
        (SourcePresentation::Large, 200.0),
    ] {
        for collapsed in [false, true] {
            controller.install_appearance(AppearanceSettings {
                presentation,
                ..AppearanceSettings::default()
            });
            let folded = controller
                .images_panel()
                .rows
                .first()
                .is_some_and(|row| row.collapsed);
            if folded != collapsed {
                controller.select_image_row(0);
            }
            let label = format!("{presentation:?}, collapsed {collapsed}");

            // 32 px heading, 44 px hidden line for two reasons, a 2 px gap
            // above the 32 px Frames heading.
            let mut heights = vec![(32.0, false)];
            if collapsed {
                heights.push((34.0, false));
            } else {
                heights.extend([(row, true), (44.0, false), (34.0, false)]);
            }
            heights.extend(vec![(row, true); frame_count(&controller)]);
            let panel = controller.images_panel();
            assert_eq!(panel.rows.len(), heights.len(), "{label}");
            let mut top = 0.0;
            for (model, (height, _)) in panel.rows.iter().zip(&heights) {
                assert_eq!((model.top, model.height), (top, *height), "{label}");
                top += height;
            }
            assert_eq!(panel.content_height(), top, "{label}");

            // The scrollable extent is that content height.
            controller.images_viewport_scrolled(1.0e6);
            assert_eq!(controller.images_scroll_y(), top - VIEWPORT, "{label}");

            // Stepping to the second frame scrolls its row, below the group,
            // into view.
            controller.images_viewport_scrolled(0.0);
            controller.select_frame(0);
            controller.select_adjacent_image_row(1);
            let second = controller.images_panel().rows[panel.row_of_frame(1).unwrap()].clone();
            assert_eq!(
                controller.images_scroll_y(),
                second.top + second.height - VIEWPORT,
                "{label}: keep visible"
            );

            let results_end = if collapsed { 66.0 } else { 32.0 + row + 44.0 };
            for scroll in [40.0, results_end, top - VIEWPORT] {
                controller.images_viewport_scrolled(scroll);
                // The offset stops at the content's end.
                let scroll = controller.images_scroll_y();
                assert!(scroll <= top - VIEWPORT, "{label}: clamped to the end");
                assert_eq!(
                    controller.source_preview_snapshot().scheduled,
                    requests(&heights, scroll),
                    "{label}: requests at {scroll}"
                );
                if !collapsed && scroll == 40.0 {
                    // Still inside the Results group: its checkpoint row is
                    // requested; no frame row is near in Large, the first two
                    // are in Image list.
                    let near = controller.source_preview_snapshot().scheduled;
                    assert_eq!(
                        near,
                        if row == IMAGE_LIST_ROW_HEIGHT { 3 } else { 1 },
                        "{label}"
                    );
                }
                let visible = controller.visible_image_rows(&panel);
                for (index, model) in panel.rows.iter().enumerate() {
                    assert_eq!(
                        visible.contains(&index),
                        model.top < scroll + VIEWPORT && model.top + model.height > scroll,
                        "{label}: row at {} when scrolled to {scroll}",
                        model.top
                    );
                }
            }
        }
    }

    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::List,
        ..AppearanceSettings::default()
    });
    controller.images_viewport_scrolled(0.0);
    assert_eq!(controller.source_preview_snapshot().scheduled, 0, "List");
}

#[test]
fn checkpoint_thumbnail_requests() {
    let (mut controller, _, ids) = reopened_chain("checkpoint_thumbnail_requests");
    retouch(&mut controller, &[20]);
    fuse(&mut controller);
    open_session(&mut controller);
    let rows = results_of(&controller);
    let keys: Vec<_> = rows.iter().map(|row| row.key.clone().unwrap()).collect();
    for expected in &ids {
        assert!(
            keys.contains(expected),
            "saved fused and saved retouch rows"
        );
    }
    assert!(
        keys.iter().any(|key| key == "held:0") && keys.iter().any(|key| key == "held:1"),
        "a held retouch and a held fuse"
    );
    controller.set_images_viewport_height(4000.0);

    let in_view = |controller: &AppController| {
        controller
            .images_panel()
            .rows
            .iter()
            .filter(|row| controller.row_preview_source(row).is_some())
            .count()
    };
    let present = |controller: &mut AppController, presentation| {
        controller.install_appearance(AppearanceSettings {
            presentation,
            ..AppearanceSettings::default()
        });
        controller.refresh_source_previews();
    };
    present(&mut controller, SourcePresentation::List);
    assert_eq!(controller.source_preview_snapshot().scheduled, 0, "List");
    for presentation in [SourcePresentation::ImageList, SourcePresentation::Large] {
        present(&mut controller, presentation);
        for row in results_of(&controller) {
            assert!(
                controller.row_preview_source(&row).is_some(),
                "{presentation:?}: {:?} has a thumbnail source",
                row.key
            );
        }
        assert_eq!(
            controller.source_preview_snapshot().scheduled,
            in_view(&controller),
            "{presentation:?}: one request per visible checkpoint and frame row"
        );
        assert!(controller.source_preview_snapshot().scheduled >= keys.len());
    }

    // Every checkpoint kind renders at the fused image's own size: under the
    // 256 px edge nothing is rescaled, so a non-square crop stays non-square.
    let deadline = Instant::now() + Duration::from_secs(120);
    let held = controller.held_checkpoints();
    let (width, height) = (held[0].width, held[0].height);
    assert_ne!(width, height, "the fixture crop is not square");
    loop {
        controller.poll_source_previews();
        let states: Vec<_> = results_of(&controller)
            .iter()
            .map(|row| {
                let source = controller.row_preview_source(row).unwrap();
                controller.source_preview_state(&source, false)
            })
            .collect();
        assert!(!states.contains(&"unavailable"), "{states:?}");
        if states.iter().all(|state| *state == "ready") {
            break;
        }
        assert!(Instant::now() < deadline, "thumbnails never settled");
        std::thread::sleep(Duration::from_millis(5));
    }
    for row in results_of(&controller) {
        let source = controller.row_preview_source(&row).unwrap();
        let pixels = controller.source_preview(&source).unwrap();
        assert!(pixels.width.max(pixels.height) <= 256, "{:?}", row.key);
        assert_eq!(
            (pixels.width, pixels.height),
            (width, height),
            "{:?}: thumbnail keeps the checkpoint's size and aspect",
            row.key
        );
    }

    // A set cancel flag stops the render before it reads anything.
    let saved = results_of(&controller)
        .into_iter()
        .find(|row| row.key.as_deref() == Some(ids[0].as_str()))
        .unwrap();
    let source = controller.row_preview_source(&saved).unwrap();
    let cancelled = AtomicBool::new(true);
    assert!(matches!(
        source_previews::render_source(&source, job::host_budget(), &cancelled),
        Err(PreviewError::Cancelled)
    ));
}

#[test]
fn stepping_skips_the_hidden_line() {
    let mut controller = grids_apart("stepping_hidden_line", false);
    let panel = controller.images_panel();
    let hidden = panel
        .rows
        .iter()
        .position(|row| row.kind == RowKind::Hidden)
        .expect("the hidden line");
    assert!(
        !controller.images_list_wheel(hidden, 60.0),
        "the list scrolls under the hidden line"
    );
    controller.select_frame(0);
    controller.select_adjacent_image_row(-1);
    assert_eq!(controller.source_checkpoint().as_deref(), Some("held:1"));
    controller.select_adjacent_image_row(1);
    assert_eq!(controller.source_checkpoint(), None);
    assert!(
        controller.images_panel().rows[panel.row_of_frame(0).unwrap()].selected,
        "down from the last checkpoint passes the hidden line and the Frames heading"
    );
}

#[test]
fn stepping_to_a_checkpoint_row_scrolls_it_into_view() {
    const VIEWPORT: f32 = 100.0;
    let mut controller = grids_apart("stepping_scrolls_results", false);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.set_images_viewport_height(VIEWPORT);
    let panel = controller.images_panel();
    let content = panel.content_height();

    controller.images_viewport_scrolled(-50.0);
    assert_eq!(controller.images_scroll_y(), 0.0, "0 is the top");
    controller.images_viewport_scrolled(1.0e6);
    assert_eq!(controller.images_scroll_y(), content - VIEWPORT);

    // Up from the first frame, at the bottom: the checkpoint row's top.
    controller.select_frame(0);
    controller.select_adjacent_image_row(-1);
    let checkpoint = panel
        .rows
        .iter()
        .find(|row| row.kind == RowKind::Checkpoint)
        .unwrap();
    assert_eq!(controller.source_checkpoint().as_deref(), Some("held:1"));
    assert_eq!(controller.images_scroll_y(), checkpoint.top);

    // Down again: the first frame's bottom edge.
    controller.select_adjacent_image_row(1);
    let first = &panel.rows[panel.row_of_frame(0).unwrap()];
    assert_eq!(
        controller.images_scroll_y(),
        first.top + first.height - VIEWPORT
    );
}

#[test]
fn source_preview_arrives_without_a_standing_timer() {
    use slint::{ComponentHandle, Model as _};
    use std::sync::{Arc, Mutex};

    let mut controller = controller_with_timed_frames("preview_wake", 3);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    let events = common::record_events(&mut controller);
    controller.set_images_viewport_height(IMAGE_LIST_ROW_HEIGHT);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !events
        .lock()
        .unwrap()
        .contains(&focusforge_gui::ShellEvent::SourcePreviewsReady)
    {
        assert!(Instant::now() < deadline, "the worker sent no wake");
        std::thread::sleep(Duration::from_millis(5));
    }

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let controller = Arc::new(Mutex::new(controller));
    let installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    assert!(
        !installed.preview_timer.running(),
        "no timer polls previews"
    );
    focusforge_gui::bridge::settle_source_previews(&app, &controller);
    let rows: Vec<_> = app.global::<Shell>().get_images_rows().iter().collect();
    assert!(
        rows.iter().any(|row| row.preview_state == "ready"),
        "the parked preview reached the panel without a tick: {:?}",
        rows.iter()
            .map(|row| row.preview_state.clone())
            .collect::<Vec<_>>()
    );
}

#[test]
fn drag_autoscroll_runs_only_while_captured() {
    use slint::ComponentHandle;
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let loaded = controller_with_list_frames("images_autoscroll_timer", 40);
    let controller = Arc::new(Mutex::new(loaded));
    let installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    let edge = mounted(&app, "FFImagesPanel::list").size().height - 1.0;
    let timer = &installed.preview_timer;
    let scroll = || controller.lock().unwrap().images_scroll_y();
    assert!(!timer.running(), "no drag, no timer");

    app.global::<Shell>()
        .invoke_images_frame_drag_pointer(0, 0, 1.0);
    assert!(!timer.running(), "a press without a move does not capture");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(90));
    assert_eq!(scroll(), 0.0);

    app.global::<Shell>()
        .invoke_images_frame_drag_pointer(0, 2, edge);
    assert!(timer.running(), "the captured drag starts the timer");
    let mut last = scroll();
    for tick in 0..3 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(30));
        let now = scroll();
        assert!(now > last, "tick {tick} scrolls");
        last = now;
    }

    app.global::<Shell>()
        .invoke_images_frame_drag_pointer(0, 1, edge);
    assert!(!timer.running(), "the release stops the timer");
    let released = scroll();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(90));
    assert_eq!(scroll(), released, "no tick after the release");
}

#[test]
fn visible_image_rows_follow_the_clamped_offset_in_both_layouts() {
    let mut controller = controller_with_timed_frames("visible_rows_layouts", 18);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    let end = 1.0e7;
    let check = |controller: &AppController, viewport: f32, label: &str| {
        let panel = controller.images_panel();
        let scroll = controller.images_scroll_y();
        let drawn: Vec<usize> = (0..panel.rows.len())
            .filter(|&i| {
                let row = &panel.rows[i];
                row.top < scroll + viewport && row.top + row.height > scroll
            })
            .collect();
        let range = controller.visible_image_rows(&panel);
        assert_eq!(
            range.clone().collect::<Vec<_>>(),
            drawn,
            "{label}: rows meeting [{scroll}, {})",
            scroll + viewport
        );
        let first = range.start.saturating_sub(2);
        let last = (range.end + 2).min(panel.rows.len());
        let wanted = (first..last)
            .filter(|&i| controller.row_preview_source(&panel.rows[i]).is_some())
            .count();
        assert_eq!(
            controller.source_preview_snapshot().scheduled,
            wanted,
            "{label}: requests are the visible rows plus two on each side"
        );
    };

    for viewport in [300.0, 487.5] {
        controller.set_images_viewport_height(viewport);
        for mode in [ShellMode::Stacking, ShellMode::Editor] {
            controller.set_mode_for_test(mode);
            controller.refresh_source_previews();
            for offset in [0.0, IMAGE_LIST_ROW_HEIGHT + 37.5, end] {
                controller.images_viewport_scrolled(offset);
                let label = format!("{mode:?}, {viewport} px, offset {offset}");
                check(&controller, viewport, &label);
            }
        }

        // The Editor list is longer than Stacking's, so its end leaves an
        // offset past Stacking's clamp.
        controller.set_mode_for_test(ShellMode::Editor);
        controller.images_viewport_scrolled(end);
        controller.set_mode_for_test(ShellMode::Stacking);
        controller.refresh_source_previews();
        check(
            &controller,
            viewport,
            &format!("Editor end then Stacking, {viewport} px"),
        );
    }
}

#[test]
fn a_list_scroll_republishes_the_panel_only_when_the_visible_rows_change() {
    let mut controller = controller_with_timed_frames("scroll_republish", 18);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.set_images_viewport_height(300.0);
    let events = common::record_events(&mut controller);
    let scrolls = || {
        let mut events = events.lock().unwrap();
        let scrolls = events
            .iter()
            .filter(|event| **event == focusforge_gui::ShellEvent::ImagesScrolled)
            .count();
        events.clear();
        scrolls
    };

    assert!(controller.images_viewport_scrolled(20.0));
    assert_eq!(scrolls(), 0, "20 px of the first row changes no drawn row");
    assert!(controller.images_viewport_scrolled(130.0));
    assert_eq!(scrolls(), 1, "the first row leaves, a fourth enters");
    assert!(controller.images_viewport_scrolled(1.0e7));
    assert_eq!(scrolls(), 1, "the list's end brings its last rows in");
    assert!(!controller.images_viewport_scrolled(1.0e7));
    assert_eq!(scrolls(), 0, "no move, no republish");
}

#[test]
fn switching_mode_with_the_list_at_its_end_publishes_every_drawn_card() {
    use slint::{ComponentHandle, Model as _};
    use std::sync::{Arc, Mutex};

    let mut controller = controller_with_timed_frames("mode_switch_end", 18);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let controller = Arc::new(Mutex::new(controller));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());

    let push = || focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
    let flush = || i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    let settle = || {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            focusforge_gui::bridge::settle_source_previews(&app, &controller);
            if controller
                .lock()
                .unwrap()
                .source_preview_snapshot()
                .scheduled
                == 0
            {
                break;
            }
            assert!(Instant::now() < deadline, "the previews did not settle");
            std::thread::sleep(Duration::from_millis(5));
        }
        flush();
    };
    // `ShellEvent::ModeChanged`'s own arm: the controller's refresh, the
    // window's mode and one panel push. The list then measures its height in
    // the new mode, and the push its `ImagesScrolled` makes is repeated here.
    let switch = |mode: ShellMode| {
        {
            let mut controller = controller.lock().unwrap();
            controller.set_mode_for_test(mode);
            controller.refresh_source_previews();
        }
        app.global::<Shell>().set_mode(
            match mode {
                ShellMode::Stacking => "stacking",
                ShellMode::Editor => "editor",
            }
            .into(),
        );
        push();
        common::republish_after_layout(&app, &controller);
        settle();
    };
    // A name drawn inside the list; the stage and the header repeat names too.
    let in_list = |name: &str| {
        let list = mounted(&app, "FFImagesPanel::list");
        let (origin, size) = (list.absolute_position(), list.size());
        i_slint_backend_testing::ElementHandle::find_by_accessible_label(&app, name).any(|el| {
            let (at, extent) = (el.absolute_position(), el.size());
            at.x >= origin.x
                && at.x < origin.x + size.width
                && at.y < origin.y + size.height
                && at.y + extent.height > origin.y
        })
    };
    let check = |label: &str| {
        let panel = controller.lock().unwrap().images_panel();
        let rows: Vec<_> = app.global::<Shell>().get_images_rows().iter().collect();
        let drawn: Vec<(String, String)> = rows
            .iter()
            .map(|row| (&panel.rows[row.index as usize], row))
            .filter(|(model, _)| {
                model.kind == focusforge_gui::images::RowKind::Frame && in_list(&model.name)
            })
            .map(|(model, row)| (model.name.clone(), row.preview_state.to_string()))
            .collect();
        let controller = controller.lock().unwrap();
        let offset = controller.images_scroll_y();
        let drawn_rows: Vec<_> = controller
            .visible_image_rows(&panel)
            .map(|i| panel.rows[i].name.clone())
            .collect();
        assert!(!drawn.is_empty(), "{label}: the list draws frame cards");
        assert!(
            drawn.iter().all(|(_, state)| state == "ready"),
            "{label}: drawn cards and their states {drawn:?}; controller offset {offset}, list \
             offset {}, controller treats {drawn_rows:?} as visible",
            app.global::<Shell>().get_images_list_viewport_y()
        );
        assert_eq!(
            offset,
            -app.global::<Shell>().get_images_list_viewport_y(),
            "{label}: offsets"
        );
    };

    push();
    flush();
    settle();
    check("Stacking at the top");

    app.global::<Shell>().set_images_list_viewport_y(-1.0e7);
    flush();
    push();
    flush();
    settle();
    check("Stacking at the end");

    switch(ShellMode::Editor);
    check("Stacking end then Editor");
    switch(ShellMode::Stacking);
    check("Editor then Stacking");

    switch(ShellMode::Editor);
    app.global::<Shell>().set_images_list_viewport_y(-1.0e7);
    flush();
    push();
    flush();
    settle();
    check("Editor at the end");
    switch(ShellMode::Stacking);
    check("Editor end then Stacking");

    app.global::<Shell>().set_images_list_viewport_y(-157.5);
    flush();
    push();
    flush();
    settle();
    check("Stacking, fractional scroll");
    switch(ShellMode::Editor);
    check("fractional scroll then Editor");
}

// ---------------------------------------------------------------------
// Stacking's Results group and the result it shows in the left pane.
// ---------------------------------------------------------------------

/// The list row showing checkpoint `key`.
fn result_row(controller: &AppController, key: &str) -> usize {
    controller
        .images_panel()
        .rows
        .iter()
        .position(|row| row.key.as_deref() == Some(key))
        .unwrap_or_else(|| panic!("no Results row for {key}"))
}

/// The list row showing frame `frame`.
fn frame_row(controller: &AppController, frame: usize) -> usize {
    controller
        .images_panel()
        .row_of_frame(frame)
        .unwrap_or_else(|| panic!("no row for frame {frame}"))
}

/// The composite the Composite pane loads next, settling background renders
/// until it does.
fn composite_shown(controller: &mut AppController) -> PathBuf {
    let start = Instant::now();
    loop {
        if let focusforge_gui::canvas::CanvasFeed::Load { composite, .. } =
            controller.canvas_feed(None)
        {
            return composite;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the Composite never loaded"
        );
        controller.settle_checkpoint_render();
        controller.settle_edit_session();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The selected rows of the list, by kind.
fn selected_kinds(controller: &AppController) -> Vec<RowKind> {
    controller
        .images_panel()
        .rows
        .iter()
        .filter(|row| row.selected)
        .map(|row| row.kind)
        .collect()
}

/// Three frames fused twice in memory, both results listed, in stacking on
/// the second.
fn stacking_on_two_results(name: &str) -> AppController {
    let mut controller = controller_with_frames(name, 3);
    fuse(&mut controller);
    stop_editing(&mut controller);
    fuse(&mut controller);
    stop_editing(&mut controller);
    assert_eq!(results_of(&controller).len(), 2);
    assert_eq!(panel_selected(&controller).as_deref(), Some("held:1"));
    controller
}

// tier: mantis-64; layer: GUI controller
#[test]
fn images_panel_stacking_lists_results() {
    let mut controller = grids_apart("stacking_lists_results", true);
    let editor = controller.images_panel();
    stop_editing(&mut controller);
    let stacking = controller.images_panel();

    let heading = |panel: &ImagesModel| {
        panel
            .rows
            .iter()
            .position(|row| row.kind == RowKind::FramesHeading)
            .expect("a Frames heading")
    };
    let (split, editor_split) = (heading(&stacking), heading(&editor));
    assert_eq!(
        stacking.rows[..split],
        editor.rows[..editor_split],
        "Results heading, rows and hidden line as the editor lists them"
    );
    assert_eq!(stacking.rows[0].kind, RowKind::ResultsHeading);
    assert!(
        stacking.rows[..split]
            .iter()
            .any(|row| row.kind == RowKind::Hidden),
        "the hidden line is shown"
    );
    assert_eq!(
        stacking.rows[split].trailing_text,
        stacking.header_count.to_string()
    );
    assert_eq!(stacking.header_excluded, Some(0));
    let frames: Vec<_> = stacking.rows[split + 1..]
        .iter()
        .map(|row| (row.kind, row.frame))
        .collect();
    assert_eq!(
        frames,
        (0..2)
            .map(|i| (RowKind::Frame, Some(i)))
            .collect::<Vec<_>>()
    );

    // Folding in stacking folds in the editor, and back.
    controller.select_image_row(0);
    assert!(controller.images_panel().rows[0].collapsed);
    assert!(controller.set_mode(ShellMode::Editor));
    let panel = controller.images_panel();
    assert!(panel.rows[0].collapsed, "the editor shares the fold");
    assert!(results_of(&controller).is_empty());
    let frames_heading = heading(&panel);
    controller.select_image_row(frames_heading);
    stop_editing(&mut controller);
    let panel = controller.images_panel();
    assert!(panel.rows[heading(&panel)].collapsed);
    assert_eq!(frame_count(&controller), 0, "stacking shares the fold");
}

// tier: mantis-64; layer: GUI controller
#[test]
fn images_panel_stacking_without_checkpoint_has_no_groups() {
    let frames_alone = |controller: &AppController, what: &str| {
        let panel = controller.images_panel();
        assert_eq!(panel.rows.len(), 3, "{what}");
        for (i, row) in panel.rows.iter().enumerate() {
            assert_eq!(
                (row.kind, row.frame, row.key.as_ref()),
                (RowKind::Frame, Some(i), None),
                "{what}"
            );
            assert_eq!(row.top, i as f32 * row.height, "{what}");
        }
        assert_eq!(
            (panel.header_count, panel.header_excluded),
            (3, Some(0)),
            "{what}"
        );
    };
    let mut controller = controller_with_frames_from("mantis-64", "stacking_no_checkpoint", 3);
    frames_alone(&controller, "a fresh open");

    assert!(controller.start_fuse());
    common::settle_all(&mut controller);
    assert!(
        controller.pending_divergence().is_some(),
        "a first fuse asks whether to keep it"
    );
    controller.discard_fused();
    stop_editing(&mut controller);
    frames_alone(&controller, "after Discard on the first fuse");
}

/// The left pane once its render has left `Rendering`, settling background
/// renders until it does.
fn pane_settled(controller: &mut AppController) -> FramePane {
    let start = Instant::now();
    loop {
        match controller.frame_pane().expect("a left pane") {
            FramePane::Rendering | FramePane::Preview { .. } => {}
            pane => return pane,
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the left pane never left Rendering"
        );
        let _ = controller.canvas_feed(None);
        controller.settle_checkpoint_render();
        controller.settle_edit_session();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The scratch render the left pane shows for the chosen result.
fn shown_render(controller: &mut AppController) -> PathBuf {
    match pane_settled(controller) {
        FramePane::Checkpoint(path) => {
            assert!(path.is_file(), "the scratch render exists");
            path
        }
        other => panic!("the left pane shows a result render, got {other:?}"),
    }
}

/// The export dialog's context line, closed again.
fn export_copy_of(controller: &mut AppController) -> String {
    controller.checkpoint_export_requested();
    let copy = controller
        .export_copy()
        .map(english)
        .expect("the export dialog is open");
    controller.cancel_export();
    copy
}

/// The generation of the edit tiles offered to the renderer, if any.
fn edit_generation(controller: &AppController) -> Option<u64> {
    controller.edited_view().map(|view| view.tiles.generation())
}

/// Clicks Results row `key` in stacking and checks the click's whole effect
/// on a tab whose current row stays as it was: the left pane waits, then
/// shows the result's render under its label, the list marks that row alone
/// and nothing is restored or opened for editing. Returns the render.
fn click_result_and_check(
    controller: &mut AppController,
    key: &str,
    current: &Path,
    current_row: &str,
    fused: bool,
) -> PathBuf {
    let before = export_copy_of(controller);
    controller.take_session_started();
    controller.take_origin_started();
    let session = controller.edit_session().is_some();

    controller.select_image_row(result_row(controller, key));
    if fused {
        assert!(
            matches!(controller.frame_pane(), Some(FramePane::Checkpoint(_))),
            "{key}: a fused result shows at the click"
        );
    } else {
        assert_eq!(
            controller.frame_pane(),
            Some(FramePane::Rendering),
            "{key}: the pane waits for the render"
        );
    }
    let render = shown_render(controller);

    let row = results_of(controller)
        .into_iter()
        .find(|row| row.key.as_deref() == Some(key))
        .expect("the row is listed");
    let label = controller.frame_pane_label();
    assert!(label.starts_with("Checkpoint \u{b7} "), "{key}: {label}");
    assert!(label.contains(&method_label(&row.method)), "{key}: {label}");
    assert!(matches!(
        controller.frame_pane_label_mark(),
        Some(LabelMark::Icon(_))
    ));
    assert_eq!(selected_kinds(controller), vec![RowKind::Checkpoint]);
    assert!(controller.images_panel().rows[result_row(controller, key)].selected);

    assert_eq!(composite_shown(controller), current, "{key}: the Composite");
    assert_eq!(panel_selected(controller).as_deref(), Some(current_row));
    assert_eq!(export_copy_of(controller), before, "{key}: export target");
    assert!(controller.pending_restore_copy().is_none());
    assert_eq!(controller.mode(), ShellMode::Stacking);
    assert_eq!(controller.source_checkpoint(), None);
    assert!(controller.brush_cursor_view().is_none());
    if !session {
        assert!(!controller.take_session_started(), "{key}: no session");
        assert!(
            !controller.take_origin_started(),
            "{key}: no origin readers"
        );
        assert!(controller.edit_session().is_none(), "{key}: no session");
    }
    render
}

// tier: mantis-64; layer: GUI controller
#[test]
fn stacking_result_click_shows_left_pane() {
    // Fused in-memory rows, no session on the current row.
    let mut controller = stacking_on_two_results("stacking_result_click");
    select_panel_row(&mut controller, "held:0");
    assert!(
        controller.edit_session().is_none(),
        "a fused row, no session"
    );
    let current = composite_shown(&mut controller);
    for key in ["held:0", "held:1"] {
        click_result_and_check(&mut controller, key, &current, "held:0", true);
    }

    // The label is the editor's for the same row.
    let label = controller.frame_pane_label();
    assert!(controller.set_mode(ShellMode::Editor));
    assert_eq!(controller.frame_pane_label(), label);
    stop_editing(&mut controller);

    // A restore of another row keeps the result on the left.
    controller.select_image_row(result_row(&controller, "held:0"));
    let label = controller.frame_pane_label();
    shown_render(&mut controller);
    select_panel_row(&mut controller, "held:1");
    assert_eq!(controller.frame_pane_label(), label);
    shown_render(&mut controller);

    // An in-memory result with strokes.
    let mut controller = controller_with_frames("stacking_result_click_held_ops", 3);
    fuse(&mut controller);
    open_session(&mut controller);
    retouch(&mut controller, &[20]);
    fuse(&mut controller);
    stop_editing(&mut controller);
    let current = composite_shown(&mut controller);
    let current_row = panel_selected(&controller).expect("a current row");
    click_result_and_check(&mut controller, "held:1", &current, &current_row, false);

    // Saved fused and saved retouched rows, the current row retouched with
    // its session open.
    let (mut controller, _, ids) = reopened_chain("stacking_result_click_saved");
    stop_editing(&mut controller);
    let current = composite_shown(&mut controller);
    let strokes = edit_generation(&controller);
    assert!(strokes.is_some(), "the retouched row has its session open");
    for id in &ids {
        click_result_and_check(&mut controller, id, &current, &ids[3], false);
        assert_eq!(edit_generation(&controller), strokes, "{id}: its strokes");
    }
    controller.select_image_row(result_row(&controller, &ids[2]));
    let label = controller.frame_pane_label();
    shown_render(&mut controller);
    select_panel_row(&mut controller, &ids[0]);
    assert_eq!(controller.frame_pane_label(), label);
    shown_render(&mut controller);
}

// tier: mantis-64; layer: GUI controller
#[test]
fn stacking_result_step_shows_left_pane() {
    let mut controller = stacking_on_two_results("stacking_result_step");
    let current = composite_shown(&mut controller);
    controller.select_image_row(frame_row(&controller, 0));
    let frame_label = controller.frame_pane_label();
    controller.select_image_row(frame_row(&controller, 1));

    controller.select_adjacent_image_row(-1);
    assert!(matches!(
        controller.frame_pane(),
        Some(FramePane::Frame(..))
    ));
    controller.select_adjacent_image_row(-1);
    assert_eq!(selected_kinds(&controller), vec![RowKind::Checkpoint]);
    assert_eq!(
        results_of(&controller)
            .last()
            .and_then(|row| row.key.clone()),
        Some("held:0".to_string())
    );
    assert!(
        matches!(controller.frame_pane(), Some(FramePane::Checkpoint(_))),
        "a fused result shows at the step"
    );
    let last = shown_render(&mut controller);
    let last_label = controller.frame_pane_label();
    assert!(last_label.starts_with("Checkpoint \u{b7} "), "{last_label}");

    controller.select_adjacent_image_row(-1);
    let previous = shown_render(&mut controller);
    assert_ne!(previous, last, "the result above is another render");
    assert_eq!(composite_shown(&mut controller), current);
    assert_eq!(panel_selected(&controller).as_deref(), Some("held:1"));
    assert_eq!(controller.source_checkpoint(), None);

    controller.select_adjacent_image_row(1);
    shown_render(&mut controller);
    assert!(controller.images_panel().rows[result_row(&controller, "held:0")].selected);
    controller.select_adjacent_image_row(1);
    let FramePane::Frame(path, _) = pane_settled(&mut controller) else {
        panic!("Down onto a frame shows the frame");
    };
    assert_eq!(controller.frame_pane_label(), frame_label);
    assert_eq!(
        Some(path),
        controller
            .frame_paths()
            .map(|mut paths| paths.swap_remove(0))
    );
    assert_eq!(composite_shown(&mut controller), current);
}

// tier: mantis-64; layer: GUI controller
#[test]
fn stacking_frame_click_after_result() {
    let mut controller = stacking_on_two_results("stacking_frame_click_after_result");
    let current = composite_shown(&mut controller);
    controller.select_image_row(frame_row(&controller, 1));
    let frame_label = controller.frame_pane_label();
    let frame_path = controller.frame_paths().expect("the tab's frames")[1].clone();
    assert_eq!(
        frame_label,
        frame_path.file_name().unwrap().to_string_lossy()
    );

    controller.select_image_row(frame_row(&controller, 0));
    controller.select_image_row(result_row(&controller, "held:0"));
    shown_render(&mut controller);
    controller.select_image_row(frame_row(&controller, 1));
    let Some(FramePane::Frame(path, _)) = controller.frame_pane() else {
        panic!("a frame click shows the frame");
    };
    assert_eq!(path, frame_path, "the clicked frame, not the earlier one");
    assert_eq!(controller.frame_pane_label(), frame_label);
    assert_eq!(selected_kinds(&controller), vec![RowKind::Frame]);
    assert!(controller.images_panel().rows[frame_row(&controller, 1)].selected);
    assert_eq!(composite_shown(&mut controller), current);
    assert_eq!(panel_selected(&controller).as_deref(), Some("held:1"));

    // Deleting the shown result gives the left pane back to the frame.
    controller.select_image_row(result_row(&controller, "held:0"));
    shown_render(&mut controller);
    let index = controller
        .checkpoints_panel()
        .entries
        .iter()
        .position(|entry| entry.id.as_deref() == Some("held:0"))
        .unwrap();
    controller.request_checkpoint_delete(index);
    controller.confirm_checkpoint_delete();
    assert!(!panel_ids(&controller).iter().any(|id| id == "held:0"));
    let Some(FramePane::Frame(path, _)) = controller.frame_pane() else {
        panic!("the deleted result's pane shows the frame");
    };
    assert_eq!(path, frame_path);
    assert_eq!(controller.frame_pane_label(), frame_label);
    assert_eq!(composite_shown(&mut controller), current);
    assert_eq!(selected_kinds(&controller), vec![RowKind::Frame]);
}

/// Clicks result `key` and checks the pane refuses it, naming the result.
fn assert_result_refused(controller: &mut AppController, key: &str) {
    controller.select_image_row(result_row(controller, key));
    assert_eq!(
        pane_settled(controller),
        FramePane::Refused,
        "{key}: the left pane refuses the result"
    );
    assert!(controller.composite_message_lines().is_empty());
}

// tier: mantis-64; layer: GUI controller
#[test]
fn stacking_result_left_pane_refused() {
    // The render fails: the frames are gone.
    let (mut controller, _, ids) = reopened_chain("stacking_left_pane_refused");
    stop_editing(&mut controller);
    let current = composite_shown(&mut controller);
    let frames = controller.frame_paths().expect("the tab's frames");
    let bytes: Vec<Vec<u8>> = frames.iter().map(|f| std::fs::read(f).unwrap()).collect();
    for frame in &frames {
        std::fs::remove_file(frame).unwrap();
    }
    assert_result_refused(&mut controller, &ids[2]);
    assert_eq!(composite_shown(&mut controller), current);
    assert_eq!(
        panel_selected(&controller).as_deref(),
        Some(ids[3].as_str())
    );

    controller.select_image_row(result_row(&controller, &ids[0]));
    shown_render(&mut controller);
    for (frame, bytes) in frames.iter().zip(&bytes) {
        std::fs::write(frame, bytes).unwrap();
    }
    controller.select_image_row(result_row(&controller, &ids[2]));
    shown_render(&mut controller);

    // The scratch write fails: a file stands where the renders go.
    let (mut controller, _, ids) = reopened_chain("stacking_left_pane_scratch");
    stop_editing(&mut controller);
    let current = composite_shown(&mut controller);
    let root = common::tree("stacking_left_pane_scratch_root");
    controller.set_scratch_root_for_test(root.clone());
    std::fs::write(root.join("sources"), b"a file, not a directory").unwrap();
    assert_result_refused(&mut controller, &ids[0]);
    assert_eq!(composite_shown(&mut controller), current);

    std::fs::remove_file(root.join("sources")).unwrap();
    controller.select_image_row(result_row(&controller, &ids[1]));
    shown_render(&mut controller);
    controller.select_image_row(result_row(&controller, &ids[0]));
    shown_render(&mut controller);
}

// tier: mantis-64; layer: GUI controller
#[test]
fn stacking_result_choice_carries_into_editor() {
    // A fused result.
    let mut controller = stacking_on_two_results("stacking_choice_carries");
    controller.select_image_row(result_row(&controller, "held:0"));
    let label = controller.frame_pane_label();
    shown_render(&mut controller);
    assert_eq!(
        controller.source_checkpoint(),
        None,
        "stacking has no brush"
    );

    assert!(controller.set_mode(ShellMode::Editor));
    assert_eq!(controller.source_checkpoint().as_deref(), Some("held:0"));
    shown_render(&mut controller);
    assert_eq!(controller.frame_pane_label(), label);

    // The editor's choice shows on the left after the switch back.
    controller.select_image_row(result_row(&controller, "held:1"));
    let editor_label = controller.frame_pane_label();
    let editor_render = shown_render(&mut controller);
    stop_editing(&mut controller);
    assert_eq!(controller.frame_pane_label(), editor_label);
    assert_eq!(shown_render(&mut controller), editor_render);
    assert!(controller.images_panel().rows[result_row(&controller, "held:1")].selected);

    // A frame shown in stacking leaves the frame as the source.
    controller.select_image_row(result_row(&controller, "held:0"));
    controller.select_image_row(frame_row(&controller, 1));
    assert!(controller.set_mode(ShellMode::Editor));
    assert_eq!(controller.source_checkpoint(), None);
    assert!(matches!(
        controller.frame_pane(),
        Some(FramePane::Frame(..))
    ));
    assert!(controller.images_panel().rows[frame_row(&controller, 1)].selected);
    stop_editing(&mut controller);

    // Each tab keeps its own choice.
    controller.select_image_row(result_row(&controller, "held:0"));
    shown_render(&mut controller);
    let label = controller.frame_pane_label();
    common::open_mantis64_tab(&mut controller, "stacking_choice_carries_other", 2);
    assert!(matches!(
        controller.frame_pane(),
        Some(FramePane::Frame(..))
    ));
    controller.select_project(0);
    assert_eq!(controller.frame_pane_label(), label);
    shown_render(&mut controller);

    // A retouched result.
    let (mut controller, _, ids) = reopened_chain("stacking_choice_carries_saved");
    stop_editing(&mut controller);
    controller.select_image_row(result_row(&controller, &ids[2]));
    let label = controller.frame_pane_label();
    shown_render(&mut controller);
    common::enter_editor(&mut controller);
    assert_eq!(
        controller.source_checkpoint().as_deref(),
        Some(ids[2].as_str())
    );
    shown_render(&mut controller);
    assert_eq!(controller.frame_pane_label(), label);
}

// tier: mantis-64; layer: GUI controller
#[test]
fn stacking_frame_actions_map_rows_under_results() {
    let mut controller = grids_apart("stacking_frame_actions", false);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    stop_editing(&mut controller);
    let panel = controller.images_panel();
    assert!(panel.rows.iter().any(|row| row.kind == RowKind::Hidden));
    for (i, row) in panel.rows.iter().enumerate() {
        let expected = row.frame.filter(|_| row.kind == RowKind::Frame);
        assert_eq!(controller.image_row_frame(i), expected, "row {i}");
    }
    assert_eq!(controller.image_row_frame(panel.rows.len()), None);
    let excluded = |controller: &AppController| -> Vec<bool> {
        common::frame_rows(controller)
            .iter()
            .map(|row| row.excluded)
            .collect()
    };
    assert_eq!(excluded(&controller), vec![false, false]);

    let frame = controller.image_row_frame(frame_row(&controller, 1));
    assert_eq!(frame, Some(1));
    controller.toggle_frame_excluded(1);
    assert_eq!(excluded(&controller), vec![false, true]);
    controller.toggle_frame_excluded(1);

    let frame = controller.image_row_frame(frame_row(&controller, 0));
    assert_eq!(frame, Some(0));
    controller.remove_frame(0);
    assert!(controller.pending_frame_change().is_some());
    assert!(controller.exclude_instead());
    assert_eq!(excluded(&controller), vec![true, false]);

    let row = frame_row(&controller, 1);
    let height = controller.images_panel().rows[row].height;
    assert_eq!(controller.image_row_frame(row), Some(1));
    controller.frame_drag_pointer(1, PointerKind::Down, 10.0);
    controller.frame_drag_pointer(1, PointerKind::Move, 10.0 - height);
    assert_eq!(controller.dragging_row(), Some(row), "a list row");
    assert_eq!(
        controller.drag_target_row(),
        Some(frame_row(&controller, 0)),
        "a list row"
    );
    controller.frame_drag_pointer(1, PointerKind::Up, 10.0 - height);
    assert!(
        controller.pending_frame_change().is_some(),
        "the move asks before fusing again"
    );
}

/// Polls until no visible row's thumbnail is still loading.
fn settle_visible_thumbnails(controller: &mut AppController, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        controller.poll_source_previews();
        let panel = controller.images_panel();
        let settled = panel.rows[controller.visible_image_rows(&panel)]
            .iter()
            .all(|row| {
                controller.row_preview_source(row).is_none_or(|source| {
                    controller.source_preview_state(&source, false) != "loading"
                })
            });
        if settled {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "visible thumbnails never settled"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
#[ignore = "measurement: prints thumbnail renders and wall times while scrolling the reference stack"]
fn thumbnail_scroll_round_trip_render_count() {
    const SETTLE: Duration = Duration::from_secs(900);
    const ROW: f32 = IMAGE_LIST_ROW_HEIGHT;
    const STEP_PAUSE: Duration = Duration::from_millis(100);
    let Some(stack) = std::env::var_os("FOCUSFORGE_REFERENCE_STACK").map(PathBuf::from) else {
        println!("SKIP: FOCUSFORGE_REFERENCE_STACK is not set");
        return;
    };
    let mut frames: Vec<PathBuf> = std::fs::read_dir(&stack)
        .expect("the stack folder lists")
        .map(|entry| entry.expect("a folder entry").path())
        .filter(|path| path.is_file())
        .collect();
    frames.sort();
    let added = frames.pop().expect("the stack holds frames");
    let mut controller = common::scratch_controller("thumbnail_round_trip");
    assert!(matches!(
        common::open_and_settle(&mut controller, &frames),
        OpenOutcome::Opened(_)
    ));
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.set_images_viewport_height(3.0 * ROW);

    // Cancel to idle: the render in flight is dropped with nothing queued.
    let deadline = Instant::now() + SETTLE;
    while controller.source_preview_snapshot().renders_started == 0 {
        assert!(Instant::now() < deadline, "no render started");
        std::thread::sleep(Duration::from_millis(1));
    }
    controller.set_source_presentation(SourcePresentation::List);
    let cancelled = Instant::now();
    while controller.source_preview_snapshot().active_workers != 0 {
        assert!(Instant::now() < deadline, "the worker never went idle");
        std::thread::sleep(Duration::from_millis(1));
    }
    println!("cancel to idle: {:.3} s", cancelled.elapsed().as_secs_f64());

    let mut last = controller.source_preview_snapshot();
    let mut report = |controller: &mut AppController, label: &str, began: Instant| {
        settle_visible_thumbnails(controller, SETTLE);
        let now = controller.source_preview_snapshot();
        println!(
            "{label}: renders started {} finished {} outcomes dropped {}; visible ready after {:.3} s",
            now.renders_started - last.renders_started,
            now.renders_finished - last.renders_finished,
            now.outcomes_dropped - last.outcomes_dropped,
            began.elapsed().as_secs_f64()
        );
        last = now;
    };
    let began = Instant::now();
    controller.set_source_presentation(SourcePresentation::ImageList);
    report(&mut controller, "first window", began);

    let began = Instant::now();
    for step in 1..=20 {
        controller.images_viewport_scrolled(step as f32 * ROW);
        controller.poll_source_previews();
        std::thread::sleep(STEP_PAUSE);
    }
    report(&mut controller, "20 rows down", began);
    let began = Instant::now();
    for step in (0..20).rev() {
        controller.images_viewport_scrolled(step as f32 * ROW);
        controller.poll_source_previews();
        std::thread::sleep(STEP_PAUSE);
    }
    report(&mut controller, "20 rows back", began);

    let other = tree("thumbnail_round_trip_second_tab");
    write_timed(&other, "other.tif", Some("2026:08:29 10:00:00"));
    let began = Instant::now();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[other]),
        OpenOutcome::Opened(_)
    ));
    controller.select_project(0);
    report(&mut controller, "tab round trip", began);

    let began = Instant::now();
    common::add_and_settle(&mut controller, &[added]).expect("the add is accepted");
    report(&mut controller, "one frame added", began);
}

/// Polls until every requested thumbnail is cached or refused.
fn settle_thumbnails(controller: &mut AppController) {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        controller.poll_source_previews();
        if controller.source_preview_snapshot().scheduled == 0 {
            return;
        }
        assert!(Instant::now() < deadline, "thumbnails never settled");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Scrolls row by row to the end of the list and back, settling at every
/// step; returns the renders started at the end and after the return.
fn scroll_to_end_and_back(controller: &mut AppController) -> (u64, u64) {
    let tops: Vec<f32> = controller
        .images_panel()
        .rows
        .iter()
        .map(|row| row.top)
        .collect();
    for &top in &tops {
        controller.images_viewport_scrolled(top);
        settle_thumbnails(controller);
    }
    let there = controller.source_preview_snapshot().renders_started;
    for &top in tops.iter().rev() {
        controller.images_viewport_scrolled(top);
        settle_thumbnails(controller);
    }
    (there, controller.source_preview_snapshot().renders_started)
}

fn image_list(controller: &mut AppController) {
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.set_images_viewport_height(IMAGE_LIST_ROW_HEIGHT);
}

#[test]
fn thumbnails_survive_scrolling_away_and_back() {
    let mut frames = controller_with_timed_frames("thumbnails_scroll_back", 40);
    image_list(&mut frames);
    let (there, back) = scroll_to_end_and_back(&mut frames);
    assert!(
        there >= 40,
        "every frame row rendered on the way down: {there}"
    );
    assert_eq!(back, there, "no frame row renders a second time");

    let (mut chain, _, ids) = reopened_chain("thumbnails_scroll_back_chain");
    image_list(&mut chain);
    let (there, back) = scroll_to_end_and_back(&mut chain);
    assert!(
        there as usize >= ids.len(),
        "every checkpoint row rendered: {there}"
    );
    assert_eq!(back, there, "no checkpoint row renders a second time");
}

#[test]
fn thumbnail_eviction_spares_visible_rows() {
    // A square thumbnail's cache cost; the odd frames cost half of it.
    const ENTRY: u64 = 256 * 256 * 4 * 2;
    let root = tree("thumbnail_eviction_frames");
    for i in 0..12u32 {
        let height = if i % 2 == 0 { 256 } else { 128 };
        write_frame_with_capture_time(
            &root.join(format!("{i:02}.tif")),
            256,
            height,
            Some("2026:08:29 10:00:00"),
        )
        .expect("a synthetic frame must write");
    }
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root]),
        OpenOutcome::Opened(_)
    ));
    controller
        .set_published_preview_bytes(source_previews::MAX_CACHE_BYTES - 6 * ENTRY - 100 * 1024);
    image_list(&mut controller);
    let rows = controller.images_panel().rows;
    for row in &rows {
        controller.images_viewport_scrolled(row.top);
        settle_thumbnails(&mut controller);
        let panel = controller.images_panel();
        for visible in &panel.rows[controller.visible_image_rows(&panel)] {
            if let Some(source) = controller.row_preview_source(visible) {
                assert_eq!(
                    controller.source_preview_state(&source, false),
                    "ready",
                    "{source} is visible and stays ready"
                );
            }
        }
    }
    let kept: Vec<bool> = rows
        .iter()
        .filter_map(|row| controller.row_preview_source(row))
        .map(|source| controller.source_preview(&source).is_some())
        .collect();
    let first = kept
        .iter()
        .position(|kept| *kept)
        .expect("thumbnails are kept");
    assert!(first > 0, "the bound was crossed: {kept:?}");
    assert!(
        kept[first..].iter().all(|kept| *kept),
        "only the least recently shown were evicted: {kept:?}"
    );
    assert!(
        kept.len() - first >= 6,
        "the bound, not the five-row window, decides what stays: {kept:?}"
    );

    // With no room beside the published bytes, a new outcome is refused.
    controller.set_published_preview_bytes(source_previews::MAX_CACHE_BYTES);
    controller.images_viewport_scrolled(0.0);
    settle_thumbnails(&mut controller);
    let first_row = controller
        .row_preview_source(&rows[0])
        .expect("a frame row has a thumbnail");
    assert_eq!(
        controller.source_preview_state(&first_row, false),
        "unavailable"
    );
}

#[test]
fn scroll_step_keeps_the_running_thumbnail_batch() {
    let mut controller = controller_with_timed_frames("thumbnail_scroll_step", 8);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.set_images_viewport_height(IMAGE_LIST_ROW_HEIGHT + 0.5);
    assert_eq!(controller.source_preview_snapshot().scheduled, 4);
    // Nothing is drained, so all four outcomes stay parked in the worker.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let snapshot = controller.source_preview_snapshot();
        if snapshot.renders_finished == 4 && snapshot.active_workers == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "the first window never rendered");
        std::thread::yield_now();
    }

    controller.images_viewport_scrolled(IMAGE_LIST_ROW_HEIGHT + 0.25);
    assert_eq!(
        controller.source_preview_snapshot().scheduled,
        5,
        "rows 0 to 4: one row entered the window"
    );
    settle_thumbnails(&mut controller);
    let snapshot = controller.source_preview_snapshot();
    assert_eq!(
        snapshot.renders_started, 5,
        "the step renders only the row never requested before"
    );
    assert_eq!(snapshot.outcomes_dropped, 0);
}

/// Settles the thumbnails after `edit` and returns how many renders it
/// started.
fn renders_after(controller: &mut AppController, edit: impl FnOnce(&mut AppController)) -> u64 {
    let before = controller.source_preview_snapshot().renders_started;
    edit(controller);
    settle_thumbnails(controller);
    controller.source_preview_snapshot().renders_started - before
}

#[test]
fn frame_list_edits_keep_unchanged_thumbnails() {
    let mut controller = controller_with_timed_frames("thumbnail_frame_edits", 4);
    image_list(&mut controller);
    controller.set_images_viewport_height(2000.0);
    settle_thumbnails(&mut controller);
    let other = tree("thumbnail_frame_edits_second_tab");
    write_timed(&other, "other.tif", Some("2026:08:29 10:00:00"));
    assert_eq!(
        renders_after(&mut controller, |controller| {
            assert!(matches!(
                common::open_and_settle(controller, &[other]),
                OpenOutcome::Opened(_)
            ));
            settle_thumbnails(controller);
            controller.select_project(0);
        }),
        1,
        "a tab round trip renders only the other tab's frame"
    );
    let extra = tree("thumbnail_frame_edits_extra");
    // A later capture time, so the file is not a copy of a listed one.
    let added = write_timed(&extra, "new.tif", Some("2026:08:29 10:00:05"));
    assert_eq!(
        renders_after(&mut controller, |controller| {
            common::add_and_settle(controller, &[added]).expect("the add is accepted");
        }),
        1,
        "an add renders only the new frame"
    );
    assert_eq!(
        renders_after(&mut controller, |controller| controller.remove_frame(0)),
        0,
        "remove"
    );
    assert_eq!(
        renders_after(&mut controller, |controller| controller.move_frame(0, 2)),
        0,
        "move"
    );
    assert_eq!(
        renders_after(&mut controller, |controller| {
            controller.set_frame_sort(FrameSort::Name);
        }),
        0,
        "sort"
    );

    let dir = tree("thumbnail_relocate_project");
    let old_dir = tree("thumbnail_relocate_old");
    let sources: Vec<PathBuf> = (0..2)
        .map(|i| {
            write_timed(
                &old_dir,
                &format!("{i:02}.tif"),
                Some(&format!("2026:08:29 10:00:0{i}")),
            )
        })
        .collect();
    let project_path = seal_project_with_sources(&dir, &sources);
    let new_dir = tree("thumbnail_relocate_new");
    for source in &sources {
        std::fs::copy(source, new_dir.join(source.file_name().unwrap())).unwrap();
    }
    let mut relocated = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut relocated, &[project_path]),
        OpenOutcome::Opened(_)
    ));
    image_list(&mut relocated);
    relocated.set_images_viewport_height(2000.0);
    settle_thumbnails(&mut relocated);
    let shown = relocated.source_preview_snapshot().cache_entries;
    let tab_id = relocated.tab_id_at(0).expect("the opened tab");
    assert_eq!(
        renders_after(&mut relocated, |controller| {
            common::locate_and_settle(
                controller,
                focusforge_gui::entry::LocateTarget::Tab(tab_id),
                new_dir,
            );
        }),
        2,
        "a relocate renders the frames at their new paths"
    );
    assert_eq!(
        relocated.source_preview_snapshot().cache_entries,
        shown,
        "the thumbnails of the old paths are dropped"
    );
}

#[test]
fn late_thumbnail_for_a_removed_frame_is_dropped() {
    let mut controller = controller_with_timed_frames("thumbnail_late_removed", 3);
    image_list(&mut controller);
    controller.set_images_viewport_height(2000.0);
    let removed = controller
        .row_preview_source(&controller.images_panel().rows[0])
        .expect("the first row is a frame");
    // Nothing is drained, so the outcomes are still parked when the frame goes.
    let deadline = Instant::now() + Duration::from_secs(30);
    while controller.source_preview_snapshot().renders_finished < 3 {
        assert!(Instant::now() < deadline, "the frames never rendered");
        std::thread::yield_now();
    }
    controller.remove_frame(0);
    settle_thumbnails(&mut controller);
    assert!(controller.source_preview(&removed).is_none());
    assert_eq!(controller.source_preview_snapshot().cache_entries, 2);

    let other = tree("thumbnail_late_closed_tab");
    write_timed(&other, "other.tif", Some("2026:08:29 10:00:00"));
    assert!(matches!(
        common::open_and_settle(&mut controller, &[other]),
        OpenOutcome::Opened(_)
    ));
    while controller.source_preview_snapshot().renders_finished < 4 {
        assert!(Instant::now() < deadline, "the second tab never rendered");
        std::thread::yield_now();
    }
    controller.close_project(1);
    settle_thumbnails(&mut controller);
    assert_eq!(
        controller.source_preview_snapshot().cache_entries,
        2,
        "the closed tab's late thumbnail is never cached"
    );
}

/// The cache cost of a 256 × 256 frame's thumbnail.
const SQUARE_ENTRY: u64 = 256 * 256 * 4 * 2;

/// An image list of `count` 256 × 256 frames in a one-row viewport.
fn square_frames(name: &str, count: u32) -> AppController {
    let root = tree(name);
    for i in 0..count {
        write_frame_with_capture_time(
            &root.join(format!("{i:02}.tif")),
            256,
            256,
            Some("2026:08:29 10:00:00"),
        )
        .expect("a synthetic frame must write");
    }
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root]),
        OpenOutcome::Opened(_)
    ));
    image_list(&mut controller);
    controller
}

#[test]
fn retained_thumbnails_yield_to_a_job_budget() {
    let mut controller = square_frames("thumbnail_job_budget", 12);
    scroll_to_end_and_back(&mut controller);
    assert_eq!(controller.source_preview_snapshot().cache_entries, 12);
    // The whole retention fills this cap; the window at the top (row 0 and
    // the two prefetched below it) leaves nine entries free.
    let cap = 12 * SQUARE_ENTRY;
    controller.set_host_memory_cap(&cap.to_string());

    assert!(
        controller.start_fuse(),
        "refused: {:?}",
        controller.last_refusal()
    );
    let snapshot = controller.source_preview_snapshot();
    assert_eq!(
        snapshot.cache_bytes,
        3 * SQUARE_ENTRY,
        "only the window's thumbnails are retained beside the run"
    );
    assert_eq!(
        snapshot.host_remaining,
        cap - 3 * SQUARE_ENTRY,
        "the run gets the budget a window-only cache leaves"
    );
}

#[test]
fn retained_thumbnails_yield_to_a_visible_request() {
    for (label, room) in [("no room left", 0), ("too little room", 1)] {
        let mut controller = square_frames(&format!("thumbnail_admission_{room}"), 20);
        let rows = controller.images_panel().rows;
        for row in &rows[..=16] {
            controller.images_viewport_scrolled(row.top);
            settle_thumbnails(&mut controller);
        }
        assert_eq!(
            controller.source_preview_snapshot().cache_entries,
            19,
            "{label}: rows 0 to 18 are retained"
        );
        controller.set_host_memory_cap(&(19 * SQUARE_ENTRY + room).to_string());

        controller.images_viewport_scrolled(rows[17].top);
        settle_thumbnails(&mut controller);
        for row in &rows[15..] {
            let source = controller
                .row_preview_source(row)
                .expect("a frame row has a thumbnail");
            assert_eq!(
                controller.source_preview_state(&source, false),
                "ready",
                "{label}: {source} is in the window"
            );
        }
        let snapshot = controller.source_preview_snapshot();
        assert_eq!(
            snapshot.cache_entries, 5,
            "{label}: the off-screen thumbnails made room"
        );
    }
}

#[test]
fn unreadable_frame_marks_only_its_thumbnail_unavailable() {
    let mut controller = controller_with_timed_frames("thumbnail_unreadable_frame", 12);
    image_list(&mut controller);
    settle_thumbnails(&mut controller);
    let rows = controller.images_panel().rows;
    let sources: Vec<_> = rows
        .iter()
        .map(|row| {
            controller
                .row_preview_source(row)
                .expect("a frame row has a thumbnail")
        })
        .collect();
    // Row 0 and the two prefetched below it.
    let shown = 3;
    for source in &sources[..shown] {
        assert_eq!(controller.source_preview_state(source, false), "ready");
    }
    let source_previews::PreviewSource::Frame(path) = &sources[10] else {
        panic!("a frame row's thumbnail reads its frame");
    };
    std::fs::remove_file(path).expect("the frame is deleted");
    let before = controller.source_preview_snapshot().renders_started;

    controller.images_viewport_scrolled(rows[10].top);
    settle_thumbnails(&mut controller);
    assert_eq!(
        controller.source_preview_state(&sources[10], false),
        "unavailable"
    );
    for source in &sources[..shown] {
        assert_eq!(
            controller.source_preview_state(source, false),
            "ready",
            "{source} stays retained"
        );
    }
    controller.images_viewport_scrolled(0.0);
    settle_thumbnails(&mut controller);
    assert_eq!(
        controller.source_preview_snapshot().renders_started - before,
        4,
        "rows 8 to 11 rendered once; the retained rows did not render again"
    );
}

#[test]
fn checkpoint_thumbnail_reads_cached_planes() {
    let name = "thumbnail_cached_planes";
    let (controller, path, ids) = reopened_chain(name);
    let scratch =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}_reopened_scratch"));
    let snapshot = focusforge_core::project::Project::open(&path)
        .expect("the saved chain opens")
        .snapshot();
    let thumbnail = |id: &str| {
        let row = results_of(&controller)
            .into_iter()
            .find(|row| row.key.as_deref() == Some(id))
            .expect("the saved checkpoint has a row");
        let source = controller
            .row_preview_source(&row)
            .expect("a checkpoint row has a thumbnail");
        let (pixels, _) =
            source_previews::render_source(&source, job::host_budget(), &AtomicBool::new(false))
                .unwrap_or_else(|error| panic!("{source} renders: {error}"));
        thumbnail_digest(&pixels)
    };
    for (label, id, pin) in [
        ("fused", &ids[0], 13_753_385_742_467_065_710),
        ("op", &ids[3], 16_019_436_606_248_119_836),
    ] {
        let (composite, _) = job::render_checkpoint_planes(&snapshot, &scratch, id, None)
            .expect("the checkpoint's planes are cached");
        assert_eq!(
            thumbnail(id),
            pin,
            "{label}: the cached planes give the pinned pixels"
        );

        // The strips end the file: flip the high byte of the last sample in
        // place, so the cache's marker still matches.
        let mut bytes = std::fs::read(&composite).expect("the cached composite reads");
        let last = bytes.len() - 1;
        bytes[last] ^= 0x80;
        std::fs::write(&composite, &bytes).expect("the cached composite writes");
        assert_ne!(thumbnail(id), pin, "{label}: the thumbnail reads the cache");

        // A composite of another length does not match the marker.
        bytes.push(0);
        std::fs::write(&composite, &bytes).expect("the cached composite writes");
        assert_eq!(
            thumbnail(id),
            pin,
            "{label}: without a usable cache it renders"
        );
    }
}

/// FNV-1a over a thumbnail's size and RGBA bytes.
fn thumbnail_digest(pixels: &source_previews::PreviewPixels) -> u64 {
    pixels
        .width
        .to_le_bytes()
        .into_iter()
        .chain(pixels.height.to_le_bytes())
        .chain(pixels.rgba.iter().copied())
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// The `Images` list's scrollbar grabs the thumb without jumping, centres it
/// on a bare-track press, drags by content over viewport, clamps at both ends
/// and re-clamps on a resize that fits the content.
#[test]
fn images_list_scrollbar_press_jump_drag_and_clamp() {
    let mut controller = controller_with_list_frames("images_scrollbar_pane", 40);
    controller.set_images_viewport_height(200.0);
    let content = controller.images_panel().content_height();
    common::assert_scrollbar_pane(
        &mut controller,
        &common::ScrollbarPane {
            press: AppController::images_scrollbar_pointer,
            drag: AppController::images_scrollbar_dragged,
            offset: AppController::images_scroll_y,
            resize: AppController::set_images_viewport_height,
            content,
            viewport: 200.0,
        },
        "Images list",
    );
}

#[test]
fn thumbnail_pixels_match_the_pin() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let jpeg = tree("thumbnail_pin_jpeg").join("gradient.jpg");
    let (width, height) = (64u16, 48u16);
    let data: Vec<u8> = (0..usize::from(width) * usize::from(height) * 3)
        .map(|i| {
            let pixel = (i / 3) as u32;
            let (x, y) = (pixel % u32::from(width), pixel / u32::from(width));
            ((x * 3 + y * 5 + (i % 3) as u32 * 40) % 251) as u8
        })
        .collect();
    let mut bytes = Vec::new();
    jpeg_encoder::Encoder::new(&mut bytes, 90)
        .encode(&data, width, height, jpeg_encoder::ColorType::Rgb)
        .expect("the gradient encodes");
    std::fs::write(&jpeg, bytes).expect("the JPEG writes");

    let render = |source: &source_previews::PreviewSource| {
        let (pixels, _) =
            source_previews::render_source(source, job::host_budget(), &AtomicBool::new(false))
                .unwrap_or_else(|error| panic!("{source} renders: {error}"));
        thumbnail_digest(&pixels)
    };
    let mut digests = Vec::new();
    for (label, path) in [
        ("tiff", fixtures.join("mantis-64/frames/00.tif")),
        (
            "deflate tiff",
            fixtures.join("mantis-64-deflate-p2-tile-mm/frames/00.tif"),
        ),
        ("jpeg", jpeg),
        ("raw", fixtures.join("panasonic-lx7-rw2/frame.rw2")),
    ] {
        digests.push((label, render(&source_previews::PreviewSource::Frame(path))));
    }
    let (controller, _, ids) = reopened_chain("thumbnail_pin_checkpoints");
    for (label, id) in [("fused checkpoint", &ids[0]), ("op checkpoint", &ids[3])] {
        let row = results_of(&controller)
            .into_iter()
            .find(|row| row.key.as_deref() == Some(id.as_str()))
            .expect("the saved checkpoint has a row");
        let source = controller
            .row_preview_source(&row)
            .expect("a checkpoint row has a thumbnail");
        digests.push((label, render(&source)));
    }
    assert_eq!(
        digests,
        [
            ("tiff", 15_231_459_413_078_010_267),
            ("deflate tiff", 15_231_459_413_078_010_267),
            ("jpeg", 6_365_216_148_615_300_306),
            ("raw", 6_216_680_640_223_013_766),
            ("fused checkpoint", 13_753_385_742_467_065_710),
            ("op checkpoint", 16_019_436_606_248_119_836),
        ]
    );
}

/// A 1440 x 900 window over `controller`, the Images tab showing its list.
fn images_window(
    controller: AppController,
) -> (
    focusforge_gui::AppWindow,
    std::sync::Arc<std::sync::Mutex<AppController>>,
    focusforge_gui::bridge::Installed,
) {
    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let controller = std::sync::Arc::new(std::sync::Mutex::new(controller));
    let installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("images".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    (app, controller, installed)
}

/// An image-list frame row is a 55 px band on a 57 px pitch with the
/// thumbnail at (8, 6) 64 x 43, the colour bar at x 82 22 x 6, the name at
/// x 114 over "Frame N" and no capture stamp; a press on the thumbnail or the
/// name starts a drag in stacking, a press on the colour bar does not.
// tier: synthetic; layer: GUI view
#[test]
fn image_list_row_follows_the_frame_row_layout() {
    use i_slint_backend_testing::ElementQuery;
    use slint::platform::{PointerEventButton, WindowEvent};
    let g = common::geometry_px;
    let mut controller = controller_with_timed_frames("image_list_row_layout", 4);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    let tops: Vec<f32> = controller
        .images_panel()
        .rows
        .iter()
        .map(|row| row.top)
        .collect();
    assert_eq!(
        tops,
        [0.0, 57.0, 114.0, 171.0],
        "row tops on the 57 px pitch"
    );
    let (app, controller, _installed) = images_window(controller);

    let rects = |id: &str| -> Vec<(f32, f32, f32, f32)> {
        ElementQuery::from_root(&app)
            .match_id(id)
            .find_all()
            .iter()
            .map(|e| {
                let (p, s) = (e.absolute_position(), e.size());
                (p.x, p.y, s.width, s.height)
            })
            .collect()
    };
    for legend in [false, true] {
        let mode = if legend { "editor" } else { "stacking" };
        app.global::<Shell>().set_mode(mode.into());
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
        let bands = rects("FFImageRow::area");
        let thumbs = rects("FFImageRow::image-list-details");
        let bars = rects("FFImageRow::color-bar");
        let names = rects("FFImageRow::image-list-name-slot");
        assert!(bands.len() >= 3, "{mode}: rows are drawn");
        for i in [0usize, 2] {
            let (bx, by, bw, bh) = bands[i];
            let case = format!("{mode}, row {}", i + 1);
            assert_eq!(
                (bw, bh),
                (
                    g("image-row-band-width"),
                    g("image-list-row-height") - g("row-gap")
                ),
                "{case}: band"
            );
            let (tx, ty, tw, th) = thumbs[i];
            assert_eq!(
                (tx - bx, ty - by, tw, th),
                (
                    8.0,
                    6.0,
                    g("image-list-preview-width"),
                    g("image-list-preview-height")
                ),
                "{case}: thumbnail"
            );
            let (cx, _, cw, ch) = bars[i];
            assert_eq!(
                (cx - bx, cw, ch),
                (
                    82.0,
                    g("image-list-color-width"),
                    g("image-list-color-height")
                ),
                "{case}: colour bar"
            );
            assert_eq!(names[i].0 - bx, 114.0, "{case}: name column");
            assert_eq!(
                labelled(&app, &format!("Frame {}", i + 1)),
                1,
                "{case}: Frame N line"
            );
        }
        assert_eq!(
            bands[2].1 - bands[0].1,
            2.0 * g("image-list-row-height"),
            "{mode}: pitch"
        );
        assert_eq!(
            labelled(&app, "2026:08:29 10:00:00"),
            0,
            "{mode}: no capture stamp"
        );
    }

    app.global::<Shell>().set_mode("stacking".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    let band = rects("FFImageRow::area")[0];
    let dispatch = |event: WindowEvent| {
        app.window().dispatch_event(event);
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    };
    let press_at = |x: f32, y: f32| -> bool {
        let position = slint::LogicalPosition::new(x, y);
        dispatch(WindowEvent::PointerMoved { position });
        dispatch(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        let dragging = controller.lock().unwrap().dragging_row().is_some();
        dispatch(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
        dragging
    };
    let thumb = rects("FFImageRow::image-list-details")[0];
    let name = rects("FFImageRow::image-list-name-slot")[0];
    let bar = rects("FFImageRow::color-bar")[0];
    assert!(
        press_at(thumb.0 + thumb.2 / 2.0, thumb.1 + thumb.3 / 2.0),
        "thumbnail drags"
    );
    assert!(
        press_at(name.0 + name.2 / 2.0, name.1 + name.3 / 2.0),
        "name drags"
    );
    assert!(
        !press_at(bar.0 + bar.2 / 2.0, bar.1 + bar.3 / 2.0),
        "the colour bar does not drag; band at {band:?}"
    );
}

/// Draws the Results rows of `controller` in the With thumbnails
/// presentation at `size` and checks each against its `ImageRow`: a row
/// holding strokes has one text reading exactly its stroke count, inside its
/// band and as wide as in a 1440 x 900 window, next to its time; a row without
/// strokes has none. A row with pills has them on its name line, right of its
/// name; two pills of an unnamed row may move under the time. Returns the keys of the rows whose hover tooltip repeats the whole
/// line, which it does only for an elided name.
fn assert_stroke_text_per_result_row(
    controller: AppController,
    case: &str,
    size: (u32, u32),
) -> Vec<String> {
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
    let rows = results_of(&controller);
    let (app, _controller, _installed) = images_window(controller);
    app.global::<Shell>().set_mode("editor".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);

    let draw = || {
        let list = ElementQuery::from_root(&app)
            .match_id("FFImagesPanel::list")
            .find_first()
            .expect("the list is drawn");
        let mut bands: Vec<ElementHandle> = list
            .query_descendants()
            .match_id("FFImageRow::area")
            .find_all();
        bands.sort_by(|a, b| a.absolute_position().y.total_cmp(&b.absolute_position().y));
        let texts = list
            .query_descendants()
            .match_accessible_role(AccessibleRole::Text)
            .find_all();
        let badges = list
            .query_descendants()
            .match_type_name("FFBadge")
            .find_all();
        (bands, texts, badges)
    };
    let label = |t: &ElementHandle| {
        t.accessible_label()
            .map(|l| l.to_string())
            .unwrap_or_default()
    };
    let (wide_bands, wide_texts, _) = draw();
    let preferred: Vec<f32> = wide_bands
        .iter()
        .map(|band| {
            let (by, bh) = (band.absolute_position().y, band.size().height);
            wide_texts
                .iter()
                .filter(|t| {
                    let mid = t.absolute_position().y + t.size().height / 2.0;
                    mid >= by && mid < by + bh && label(t).starts_with('\u{b7}')
                })
                .map(|t| t.size().width)
                .fold(0.0, f32::max)
        })
        .collect();
    app.window()
        .set_size(slint::PhysicalSize::new(size.0, size.1));
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);

    let (bands, texts, badges) = draw();
    assert!(
        bands.len() >= rows.len(),
        "{case}: every result row is drawn"
    );

    let mut stroked = 0;
    let mut elided = Vec::new();
    for (index, (band, row)) in bands.iter().zip(&rows).enumerate() {
        let (bx, by) = (band.absolute_position().x, band.absolute_position().y);
        let (bw, bh) = (band.size().width, band.size().height);
        let within = |y: f32, h: f32| y + h / 2.0 >= by && y + h / 2.0 < by + bh;
        let in_row: Vec<_> = texts
            .iter()
            .filter(|t| within(t.absolute_position().y, t.size().height))
            .collect();
        let case = format!("{case}, row {:?}", row.key);
        assert!(
            in_row.iter().any(|t| label(t) == row.trailing_text),
            "{case}: the time {:?} stays shown",
            row.trailing_text
        );
        let method = method_label(&row.method);
        let first_line = if row.name.is_empty() {
            &method
        } else {
            &row.name
        };
        let name = in_row
            .iter()
            .find(|t| label(t) == *first_line)
            .unwrap_or_else(|| panic!("{case}: the name line {first_line:?} is drawn"));
        let (name_pos, name_size) = (name.absolute_position(), name.size());
        app.window()
            .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                position: common::element_center(name),
            });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));
        let tooltip = ElementQuery::from_root(&app)
            .match_predicate(|e| e.type_name().as_deref() == Some("FFTooltip"))
            .find_first();
        if tooltip.is_some_and(|tooltip| {
            tooltip
                .query_descendants()
                .match_accessible_role(AccessibleRole::Text)
                .find_all()
                .iter()
                .any(|text| label(text).contains(&row.trailing_text))
        }) {
            elided.extend(row.key.clone());
        }
        let pills: Vec<_> = badges
            .iter()
            .filter(|b| within(b.absolute_position().y, b.size().height))
            .collect();
        assert_eq!(pills.len(), row.badges.len(), "{case}: its pills");
        for pill in &pills {
            let (p, s) = (pill.absolute_position(), pill.size());
            let centre = p.y + s.height / 2.0;
            let below =
                row.name.is_empty() && pills.len() > 1 && centre > name_pos.y + name_size.height;
            if below {
                assert!(
                    p.y + s.height <= by + bh,
                    "{case}: a pill stays in the band"
                );
            } else {
                assert!(
                    centre >= name_pos.y && centre <= name_pos.y + name_size.height,
                    "{case}: a pill sits on the name line"
                );
                assert!(
                    name_pos.x + name_size.width <= p.x,
                    "{case}: the name ends left of the pills"
                );
            }
            assert!(
                p.x + s.width <= bx + bw,
                "{case}: the pills end in the band"
            );
        }
        let strokes: Vec<_> = in_row
            .iter()
            .filter(|t| label(t).starts_with('\u{b7}'))
            .collect();
        if row.strokes == 0 {
            assert!(strokes.is_empty(), "{case}: no stroke text");
            continue;
        }
        stroked += 1;
        assert_eq!(strokes.len(), 1, "{case}: one stroke text");
        let count = english(&Text::new(TextKey::ImagesStrokes).count(row.strokes));
        assert_eq!(
            label(strokes[0]),
            format!("\u{b7} {count}"),
            "{case}: its stroke count"
        );
        let (p, s) = (strokes[0].absolute_position(), strokes[0].size());
        assert!(
            p.y >= by && p.y + s.height <= by + bh,
            "{case}: inside the band"
        );
        assert!(p.x + s.width <= bx + bw, "{case}: inside the band's width");
        assert!(
            s.width >= preferred[index],
            "{case}: the stroke text keeps its width ({} of {})",
            s.width,
            preferred[index]
        );
    }
    assert!(stroked > 0, "{case}: a stroked row was checked");
    elided
}

/// A With thumbnails result row whose result holds strokes draws its stroke
/// count as its own text after the time, in a saved chain (one stroke, three
/// strokes, a named result, fusions without strokes) and on a row that also
/// carries the Base and Unsaved pills.
// tier: synthetic; layer: GUI view
#[test]
fn image_list_result_row_shows_its_stroke_count() {
    let image_list = AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    };
    let (mut chain, _, _) = reopened_chain("image_list_stroke_count");
    retouch(&mut chain, &[20]);
    chain.install_appearance(image_list);
    assert_eq!(
        results_of(&chain)
            .iter()
            .map(|row| row.strokes)
            .collect::<Vec<_>>(),
        [1, 3, 1, 0, 0],
        "the chain's stroke counts"
    );
    assert_stroke_text_per_result_row(chain, "chain", (1440, 900));

    let mut narrow = controller_in_editor_mode("image_list_stroke_count_narrow");
    open_session(&mut narrow);
    retouch(&mut narrow, &[1]);
    narrow.install_appearance(image_list);
    let both = [TextKey::BadgeBase, TextKey::BadgeUnsaved];
    let both_pills = results_of(&narrow)
        .iter()
        .any(|row| row.strokes > 0 && row.badges == both);
    assert!(both_pills, "a stroked row carries Base and Unsaved");
    assert_stroke_text_per_result_row(narrow, "narrow", (1440, 900));
}

/// At the default 1200 x 760 window a With thumbnails result row carrying the
/// Base and Unsaved pills keeps its whole stroke count and puts the pills on
/// its name line; a name wider than the space left of the pills elides before
/// them and the time and stroke count stay whole.
// tier: synthetic; layer: GUI view
#[test]
fn image_list_result_row_with_two_pills_shows_its_whole_stroke_count() {
    let image_list = AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    };
    let window = (1200, 760);

    let mut two_pills = controller_in_editor_mode("image_list_two_pills");
    open_session(&mut two_pills);
    retouch(&mut two_pills, &[1]);
    two_pills.install_appearance(image_list);
    let both = [TextKey::BadgeBase, TextKey::BadgeUnsaved];
    assert!(
        results_of(&two_pills)
            .iter()
            .any(|row| row.strokes > 0 && row.badges == both),
        "a stroked row carries Base and Unsaved"
    );
    assert_stroke_text_per_result_row(two_pills, "two pills", window);

    let long = "A result named well past the width the details column leaves beside its pills";
    let (mut chain, _, _) = reopened_chain_headed("image_list_two_pills_long_name", Some(long));
    chain.install_appearance(image_list);
    assert!(
        results_of(&chain)
            .iter()
            .any(|row| row.name == long && row.strokes > 0 && !row.badges.is_empty()),
        "the long-named result holds strokes and carries pills: {:?}",
        results_of(&chain)
            .iter()
            .map(|row| (&row.name, &row.strokes, &row.badges))
            .collect::<Vec<_>>()
    );
    let long_key = results_of(&chain)
        .into_iter()
        .find(|row| row.name == long)
        .and_then(|row| row.key)
        .expect("the long-named result has a key");
    let elided = assert_stroke_text_per_result_row(chain, "long name", window);
    assert_eq!(
        elided,
        [long_key],
        "only the long name is cut: its tooltip repeats the whole line"
    );
}

/// In editor mode the Results and Frames headings are 32 high with their
/// label and count, the first result band sits at y 155 and the Frames
/// heading at y 213 with one result row (270 with two), and the role pills
/// read "Base" and "Unsaved".
// tier: mantis-64; layer: GUI view
#[test]
fn editor_groups_read_label_and_count() {
    use i_slint_backend_testing::ElementQuery;
    let mut controller = controller_in_editor_mode("editor_groups_label_count");
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    let (app, controller, _installed) = images_window(controller);
    app.global::<Shell>().set_mode("editor".into());

    let headings = |app: &focusforge_gui::AppWindow| -> Vec<(String, String, f32, f32)> {
        let mut found: Vec<_> = ElementQuery::from_root(app)
            .match_id("FFImagesPanel::list")
            .find_first()
            .expect("the list is drawn")
            .query_descendants()
            .match_type_name("FFSectionHeading")
            .find_all()
            .iter()
            .map(|heading| {
                let texts: Vec<String> = heading
                    .query_descendants()
                    .match_accessible_role(i_slint_backend_testing::AccessibleRole::Text)
                    .find_all()
                    .iter()
                    .filter_map(|t| t.accessible_label().map(|l| l.to_string()))
                    .collect();
                (
                    texts.first().cloned().unwrap_or_default(),
                    texts.get(1).cloned().unwrap_or_default(),
                    heading.absolute_position().y,
                    heading.size().height,
                )
            })
            .collect();
        found.sort_by(|a, b| a.2.total_cmp(&b.2));
        found
    };
    let first_band_y = |app: &focusforge_gui::AppWindow| {
        ElementQuery::from_root(app)
            .match_id("FFImageRow::area")
            .find_first()
            .expect("a result row is drawn")
            .absolute_position()
            .y
    };

    let one = headings(&app);
    assert_eq!(
        one,
        [
            ("Results".to_string(), "1".to_string(), 122.0, 32.0),
            ("Frames".to_string(), "3".to_string(), 213.0, 32.0),
        ],
        "one result row"
    );
    assert_eq!(first_band_y(&app), 155.0, "first result band");
    assert_eq!(labelled(&app, "Base"), 1);

    common::open_session(&mut controller.lock().unwrap());
    common::retouch(&mut controller.lock().unwrap(), &[1]);
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    focusforge_gui::bridge::push_images_panel(&app, &controller.lock().unwrap());
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    let two = headings(&app);
    assert_eq!(
        two,
        [
            ("Results".to_string(), "2".to_string(), 122.0, 32.0),
            ("Frames".to_string(), "3".to_string(), 270.0, 32.0),
        ],
        "two result rows"
    );
    assert!(labelled(&app, "Base") >= 1);
    assert!(labelled(&app, "Unsaved") >= 1);
    assert_eq!(labelled(&app, "BASE") + labelled(&app, "UNSAVED"), 0);
}

/// The Live frame row's slot in code and in the layout are one number: the
/// rows the bridge places and the rows the list draws cannot drift apart.
#[test]
fn live_row_height_matches_the_geometry_slot() {
    assert_eq!(
        focusforge_gui::images::LIVE_ROW_HEIGHT,
        common::geometry_px("live-row-height")
    );
}

/// A checkpoint row of the large or list presentation, as the bridge hands it
/// to the window.
fn checkpoint_row(
    method: &str,
    name: &str,
    time: &str,
    badges: &[&str],
) -> focusforge_gui::ImageRowView {
    focusforge_gui::ImageRowView {
        kind: "checkpoint".into(),
        method: method.into(),
        strokes: "".into(),
        badges: std::rc::Rc::new(slint::VecModel::from(
            badges
                .iter()
                .map(|badge| (*badge).into())
                .collect::<Vec<slint::SharedString>>(),
        ))
        .into(),
        collapsed: false,
        warning: "".into(),
        top: 0.0,
        height: 200.0,
        index: 0,
        chip: slint::Color::from_rgb_u8(220, 201, 55),
        name: name.into(),
        time_text: time.into(),
        position_text: "".into(),
        full_name: "".into(),
        excluded: false,
        unresolved: false,
        selected: false,
        hovered: false,
        focused: false,
        job_disabled: false,
        preview: slint::Image::default(),
        preview_state: "ready".into(),
    }
}

/// The result line's text element and how far its text overflows.
fn result_line(app: &focusforge_gui::AppWindow) -> (i_slint_backend_testing::ElementHandle, f32) {
    let line = i_slint_backend_testing::ElementQuery::from_root(app)
        .match_id("CheckpointLine::line-text")
        .find_first()
        .expect("the result line is drawn");
    let overflow = line
        .testable_property_value("text-overflow")
        .expect("the line measures itself")
        .parse()
        .unwrap();
    (line, overflow)
}

/// The words of the tooltip that opens when the pointer rests on `target`.
fn tooltip_words(
    app: &focusforge_gui::AppWindow,
    target: &i_slint_backend_testing::ElementHandle,
) -> String {
    use i_slint_backend_testing::{AccessibleRole, ElementQuery};
    use slint::platform::WindowEvent;

    app.window().dispatch_event(WindowEvent::PointerMoved {
        position: common::element_center(target),
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));
    let tooltip = ElementQuery::from_root(app)
        .match_predicate(|e| e.type_name().as_deref() == Some("FFTooltip"))
        .find_first()
        .expect("the tooltip opens");
    tooltip
        .query_descendants()
        .match_accessible_role(AccessibleRole::Text)
        .find_all()
        .iter()
        .filter_map(|text| text.accessible_label())
        .map(|label| label.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A result line without a typed name keeps its method and time whole
/// whatever the clock time's width: the pills that do not fit are left out,
/// the first one first, and the tooltip names them.
// tier: synthetic; layer: GUI view
#[test]
fn a_result_line_without_room_names_its_badge_in_the_tooltip() {
    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_images_header_count("1".into());
    app.global::<Shell>()
        .set_images_presentation("large".into());

    let pills = [
        "\u{181}\u{e1}\u{15b}\u{e9}",
        "\u{da}\u{f1}\u{15b}\u{e1}\u{1b6}\u{e9}\u{111}",
    ];
    let method = "F\u{f3}\u{e7}\u{fa}\u{161} m\u{e1}p ~~~";
    for time in ["11:11:11", "20:00:00"] {
        let row = checkpoint_row(method, "", time, &pills);
        app.global::<Shell>()
            .set_images_rows(std::rc::Rc::new(slint::VecModel::from(vec![row])).into());
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);

        let (line, overflow) = result_line(&app);
        assert_eq!(overflow, 0.0, "{time}: the method and the time are whole");
        let drawn = drawn_pills(&app).len();
        assert!(drawn < pills.len(), "{time}: a pill is left out");
        assert_eq!(
            drawn_pills(&app)
                .iter()
                .map(|pill| pill.0.as_str())
                .collect::<Vec<_>>(),
            pills[pills.len() - drawn..],
            "{time}: the last pill is the one that stays"
        );

        let words = tooltip_words(&app, &line);
        for pill in &pills[..pills.len() - drawn] {
            assert!(
                words.contains(pill),
                "{time}: {pill:?} is named in {words:?}"
            );
        }
    }
}

/// A result line with no pill names none in its tooltip: wider than its room,
/// the detail is the line's plain text, in the list, in the large row and
/// with a typed name.
// tier: synthetic; layer: GUI view
#[test]
fn a_result_line_without_a_badge_has_its_plain_text_as_tooltip_detail() {
    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_images_header_count("1".into());

    for (presentation, name) in [("large", ""), ("list", ""), ("list", "A typed result name")] {
        app.global::<Shell>()
            .set_images_presentation(presentation.into());
        let mut row = checkpoint_row(
            "Focus map with a method name no line of this window can hold whole",
            name,
            "20:00:00",
            &[],
        );
        if !name.is_empty() {
            row.strokes = "\u{b7} 1 stroke".into();
        }
        app.global::<Shell>()
            .set_images_rows(std::rc::Rc::new(slint::VecModel::from(vec![row])).into());
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);

        let (line, overflow) = result_line(&app);
        assert!(overflow > 0.0, "{presentation} {name:?}: the line is cut");

        let words = tooltip_words(&app, &line);
        assert!(
            !words.contains('\u{b7}') || !name.is_empty(),
            "{presentation} {name:?}: no separator without a pill in {words:?}"
        );
        assert!(
            !words.trim_end().ends_with('\u{b7}'),
            "{presentation} {name:?}: no dangling separator in {words:?}"
        );
        assert!(
            words.contains("20:00:00"),
            "{presentation} {name:?}: the whole line is named in {words:?}"
        );
        assert!(
            words.contains("1 stroke") != name.is_empty(),
            "{presentation} {name:?}: the stroke count is named in {words:?}"
        );
    }
}

/// The role pills drawn in `app`, left to right: label and right edge.
fn drawn_pills(app: &focusforge_gui::AppWindow) -> Vec<(String, f32)> {
    use i_slint_backend_testing::{AccessibleRole, ElementQuery};

    let mut pills: Vec<(f32, String, f32)> = ElementQuery::from_root(app)
        .match_type_name("FFBadge")
        .find_all()
        .iter()
        .map(|pill| {
            let label = pill
                .query_descendants()
                .match_accessible_role(AccessibleRole::Text)
                .find_first()
                .and_then(|text| text.accessible_label())
                .map(|label| label.to_string())
                .unwrap_or_default();
            let (x, width) = (pill.absolute_position().x, pill.size().width);
            (x, label, x + width)
        })
        .collect();
    pills.sort_by(|a, b| a.0.total_cmp(&b.0));
    pills
        .into_iter()
        .map(|(_, label, right)| (label, right))
        .collect()
}

/// What a result line draws once `row` is shown in `presentation`: its text,
/// how far that text overflows, and the pills.
struct DrawnLine {
    text: String,
    overflow: f32,
    pills: Vec<(String, f32)>,
}

fn draw_result_line(
    app: &focusforge_gui::AppWindow,
    presentation: &str,
    row: focusforge_gui::ImageRowView,
) -> DrawnLine {
    app.global::<Shell>()
        .set_images_presentation(presentation.into());
    app.global::<Shell>()
        .set_images_rows(std::rc::Rc::new(slint::VecModel::from(vec![row])).into());
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    let (line, overflow) = result_line(app);
    DrawnLine {
        text: line
            .accessible_label()
            .map(|label| label.to_string())
            .unwrap_or_default(),
        overflow,
        pills: drawn_pills(app),
    }
}

fn result_line_window() -> focusforge_gui::AppWindow {
    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1200, 760));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_images_header_count("1".into());
    app
}

/// A result line without a typed name gives way in four stages as its text
/// grows: first the stroke count as a whole, then the first pill, then the
/// last pill; the method and the time stay whole until the last stage, and the
/// pills that stay end where a line without strokes ends its pills. The
/// tooltip names what is missing at each stage.
// tier: synthetic; layer: GUI view
#[test]
fn a_result_line_gives_way_stroke_count_first_then_first_pill_then_last_pill() {
    let app = result_line_window();
    let pills = ["Base", "Unsaved"];
    let row = |time: &str, method: &str, strokes: &str| {
        let mut row = checkpoint_row(method, "", time, &pills);
        row.strokes = strokes.into();
        row
    };
    // The large view's line is narrower than the list's; a short clock lets
    // the first stage show there.
    for (presentation, time) in [("list", "17:06:40"), ("large", "1")] {
        let row = |method: &str, strokes: &str| row(time, method, strokes);
        let reference = draw_result_line(&app, presentation, row("m", ""));
        let edge = reference.pills.last().expect("the pills are drawn").1;

        let mut stages: Vec<(bool, Vec<String>)> = Vec::new();
        let mut firsts: Vec<String> = Vec::new();
        for length in 0..=160 {
            let method = "m".repeat(length);
            let drawn = draw_result_line(&app, presentation, row(&method, "\u{b7} 1 stroke"));
            let stage = (
                drawn.text.contains("stroke"),
                drawn.pills.iter().map(|pill| pill.0.clone()).collect(),
            );
            if stages.last() != Some(&stage) {
                if !stage.1.is_empty() {
                    assert_eq!(
                        drawn.overflow, 0.0,
                        "{presentation}: method and time whole with pills at {length}"
                    );
                    assert_eq!(
                        drawn.pills.last().map(|pill| pill.1),
                        Some(edge),
                        "{presentation}: the pills end at the right edge"
                    );
                }
                stages.push(stage);
                firsts.push(method);
            }
        }
        let wanted = |stroked: bool, names: &[&str]| {
            (stroked, names.iter().map(|name| name.to_string()).collect())
        };
        assert_eq!(
            stages,
            [
                wanted(true, &pills),
                wanted(false, &pills),
                wanted(false, &pills[1..]),
                wanted(false, &[]),
            ],
            "{presentation}: the stages in order"
        );

        let words: Vec<String> = firsts
            .iter()
            .map(|method| {
                draw_result_line(&app, presentation, row(method, "\u{b7} 1 stroke"));
                let (line, _) = result_line(&app);
                app.window()
                    .dispatch_event(slint::platform::WindowEvent::PointerExited);
                i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));
                tooltip_words(&app, &line)
            })
            .collect();
        assert!(
            !words[0].contains("stroke") && !words[0].contains("Base"),
            "{presentation}: nothing is missing: {:?}",
            words[0]
        );
        assert!(
            words[1].contains("1 stroke") && !words[1].contains("Base"),
            "{presentation}: the stroke count is named alone: {:?}",
            words[1]
        );
        assert!(
            words[2].contains("1 stroke") && words[2].contains("Base"),
            "{presentation}: the stroke count and the first pill are named: {:?}",
            words[2]
        );
        assert!(
            words[3].contains("1 stroke")
                && words[3].contains("Base")
                && words[3].contains("Unsaved"),
            "{presentation}: the stroke count and both pills are named: {:?}",
            words[3]
        );
        for (stage, text) in words.iter().enumerate() {
            assert!(
                !text.trim_end().ends_with('\u{b7}'),
                "{presentation}: no dangling separator at stage {stage}: {text:?}"
            );
        }
    }
}

/// In English a result line with the method "Details", one stroke and the
/// pills Base and Unsaved keeps both pills and leaves out the stroke count,
/// whole in the tooltip, in the list and in the large view.
// tier: synthetic; layer: GUI view
#[test]
fn an_english_details_result_line_with_two_pills_leaves_out_its_stroke_count() {
    let app = result_line_window();
    for presentation in ["list", "large"] {
        let mut row = checkpoint_row("Details", "", "17:06:40", &["Base", "Unsaved"]);
        row.strokes = "\u{b7} 1 stroke".into();
        let drawn = draw_result_line(&app, presentation, row);
        assert_eq!(
            drawn.pills.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(),
            ["Base", "Unsaved"],
            "{presentation}: both pills"
        );
        assert_eq!(
            drawn.text, "Details 17:06:40",
            "{presentation}: no stroke count"
        );
        assert_eq!(drawn.overflow, 0.0, "{presentation}: nothing cut");
    }
}
