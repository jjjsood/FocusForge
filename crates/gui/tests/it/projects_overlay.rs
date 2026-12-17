// SPDX-License-Identifier: GPL-3.0-only

//! A stack that did not open is a visible failure: the overlay's card model
//! driven through `AppController`, with no window, over copies of
//! `fixtures/mantis-64` (and `mantis-512` where a test reads real-size
//! content) under `CARGO_TARGET_TMPDIR`.

use crate::common;
use focusforge_gui::Shell;
use slint::ComponentHandle as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use focusforge_core::io::Rect;
use focusforge_core::params::{ParamValue, ParamValues};
use focusforge_core::project;
use focusforge_core::zmap::{ZMapInfo, ZMapWriter};
use focusforge_gui::input_map::{Action, Binding, InputTable, Modifiers, PointerKind, Trigger};
use focusforge_gui::notifications::Kind;
use focusforge_gui::overlay::CardView;
use focusforge_gui::recent::RecentEntry;
use focusforge_gui::texts::{Text, TextKey, english};
use focusforge_gui::{
    AppController, ChromeKey, MergeCopy, OpenAs, OpenOutcome, RefusalAction, ShellMode,
};

use common::{
    controller_with_frames, copy_frame_from, element_center, open_frames_from, open_mantis64_tab,
    open_unreadable_frames, tree,
};

// ---------------------------------------------------------------------
// Fixture helpers -- copies only, mirroring `tests/job.rs` and
// `tests/entry.rs`.
// ---------------------------------------------------------------------

/// [`controller_with_frames`] over fixture set `set`, plus the frames directory itself -- for a
/// test that needs to reach back into the project a fuse seals there.
fn controller_with_frames_and_dir(set: &str, name: &str, count: usize) -> (AppController, PathBuf) {
    let mut controller = AppController::new();
    let dir = open_frames_from(&mut controller, set, name, count);
    controller.set_align_algorithm("dummy-align");
    controller.set_scratch_root_for_test(tree(&format!("{name}_scratch")));
    (controller, dir)
}

/// A sealed project whose sources live outside its own directory
/// (`AsGiven`) and are then deleted from that location, so
/// `missing_sources` reports them missing.
fn seal_as_given_project(name: &str) -> PathBuf {
    let project_dir = tree(&format!("{name}_project"));
    let frames_dir = tree(&format!("{name}_source_frames"));
    for i in 0..2 {
        copy_frame_from("mantis-64", &frames_dir, &format!("{i:02}.tif"), i);
    }
    let sources: Vec<PathBuf> = (0..2)
        .map(|i| frames_dir.join(format!("{i:02}.tif")))
        .collect();

    let staging = tree(&format!("{name}_staging"));
    let composite = staging.join("composite.tif");
    std::fs::copy(common::fixture_frame("mantis-64", 0), &composite).unwrap();
    let zmap = staging.join("zmap.tif");
    let mut writer = ZMapWriter::create(&zmap, ZMapInfo::new(4, 4, 2).unwrap()).unwrap();
    writer
        .write_tile(Rect::new(0, 0, 4, 4), &[0u16; 16])
        .unwrap();
    writer.finish().unwrap();

    let project_path = project_dir.join("demo.ffp");
    project::seal(project::SealRequest {
        project_path: &project_path,
        staged_composite: &composite,
        staged_zmap: &zmap,
        sources: &sources,
        algorithm: "laplacian",
        params: &ParamValues::new(),
        align: None,
        registration: focusforge_core::align::Registration::default(),
        composite_description: "staged composite".to_string(),
        label: None,
        metrics: project::Metrics::default(),
    })
    .expect("seal must succeed");
    for source in &sources {
        std::fs::remove_file(source).unwrap();
    }
    project_path
}

/// A folder holding one subfolder of real frames and one subfolder with no
/// TIFF at all -- `propose`'s own skip, opened in a single call.
fn open_folder_with_a_skipped_subfolder(controller: &mut AppController, name: &str) -> PathBuf {
    let root = tree(name);
    copy_frame_from("mantis-64", &root.join("subject"), "00.tif", 0);
    std::fs::create_dir_all(root.join("thumbs")).unwrap();
    std::fs::write(root.join("thumbs").join("readme.txt"), b"not a frame").unwrap();
    assert!(matches!(
        common::open_and_settle(controller, std::slice::from_ref(&root)),
        OpenOutcome::Opened(_)
    ));
    root
}

fn settle_with_thumbnails(controller: &mut AppController, timeout: Duration) {
    let start = std::time::Instant::now();
    loop {
        if controller.settle_job().is_some()
            || !focusforge_gui::job::is_live(&controller.job_view().state)
        {
            common::settle_thumbnails(controller);
            return;
        }
        assert!(start.elapsed() < timeout, "job did not settle in time");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn find_project_file(dir: &Path) -> PathBuf {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("ffp"))
        .expect("a sealed project file must exist")
}

fn card_by_kind<'a>(cards: &'a [CardView], kind: &str) -> &'a CardView {
    cards
        .iter()
        .find(|c| c.kind == kind)
        .unwrap_or_else(|| panic!("no {kind:?} card among {cards:#?}"))
}

/// A card field as the window words it, empty when the card has none.
fn words(text: &Option<Text>) -> String {
    text.as_ref().map(english).unwrap_or_default()
}

/// A card's meta line as the window words it.
fn meta_line(card: &CardView) -> String {
    card.meta_text
        .iter()
        .map(english)
        .collect::<Vec<_>>()
        .join(" · ")
}

// ---------------------------------------------------------------------
// The four-square button and Escape both close the overlay.
// ---------------------------------------------------------------------

#[test]
fn toggle_and_escape_both_close() {
    let mut controller = AppController::new();
    assert!(!controller.projects_overlay_open());

    controller.toggle_projects_overlay();
    assert!(controller.projects_overlay_open());

    controller.toggle_projects_overlay();
    assert!(
        !controller.projects_overlay_open(),
        "the same button closes it again"
    );

    controller.toggle_projects_overlay();
    assert!(controller.projects_overlay_open());
    assert_eq!(
        controller.chrome_key("\u{1b}", Modifiers::NONE),
        ChromeKey::Consumed,
        "Escape must be a chrome key while the overlay is open"
    );
    assert!(!controller.projects_overlay_open(), "Escape closes it too");
}

// ---------------------------------------------------------------------
// Every open project has a card; a running one shows progress; clicking
// switches to it.
// ---------------------------------------------------------------------

#[test]
fn every_open_project_has_a_card() {
    let mut controller = controller_with_frames("every_open", 3);
    open_mantis64_tab(&mut controller, "every_open_second", 2);
    controller.select_project(1);

    let cards = controller.project_cards();
    assert_eq!(cards.len(), 2);
    for card in &cards {
        assert_eq!(card.kind, "open");
        assert!(
            meta_line(card).contains("frame"),
            "meta text must carry the frame count: {}",
            meta_line(card)
        );
        assert!(
            meta_line(card).contains("no checkpoint yet"),
            "an unfused project has no checkpoint yet: {}",
            meta_line(card)
        );
    }
    assert_eq!(
        cards.iter().filter(|c| c.current).count(),
        1,
        "exactly the front tab reads current"
    );
    assert!(cards[1].current, "tab 1 was selected");
}

#[test]
fn running_project_shows_progress_on_its_card() {
    let mut controller = controller_with_frames("running_progress", 2);
    assert!(controller.start_fuse());
    assert!(controller.job_running());

    let cards = controller.project_cards();
    let card = card_by_kind(&cards, "open");
    assert!(card.fusing, "the card whose tab is fusing must show it");
    assert!(
        (0.0..=1.0).contains(&card.fusing_fraction),
        "fusing_fraction must be a valid fraction: {}",
        card.fusing_fraction
    );

    settle_with_thumbnails(&mut controller, Duration::from_secs(120));
}

fn align_progress(align_done: usize, align_total: usize) -> focusforge_core::job::JobProgress {
    use focusforge_core::job::JobStage;
    focusforge_core::job::JobProgress {
        stage: JobStage::Align,
        units_done: 0,
        unit_total: 0,
        align_done,
        align_total,
        prepare_done: 0,
        prepare_total: 0,
        develop_done: 0,
        develop_total: 0,
    }
}

fn fuse_progress(units_done: usize, unit_total: usize) -> focusforge_core::job::JobProgress {
    use focusforge_core::job::JobStage;
    focusforge_core::job::JobProgress {
        stage: JobStage::Fuse,
        units_done,
        unit_total,
        align_done: 0,
        align_total: 0,
        prepare_done: 0,
        prepare_total: 0,
        develop_done: 0,
        develop_total: 0,
    }
}

#[test]
fn live_card_meta_names_the_phase() {
    use focusforge_gui::job::{self, RunState};

    assert_eq!(
        job::phase_line(&RunState::Running, Some(&align_progress(3, 8)))
            .map(|line| english(&line))
            .as_deref(),
        Some("aligning, 3 of 8")
    );
    assert_eq!(
        job::phase_line(&RunState::Running, Some(&align_progress(0, 0)))
            .map(|line| english(&line))
            .as_deref(),
        Some("aligning, reused")
    );
    assert_eq!(
        job::phase_line(&RunState::Running, Some(&fuse_progress(4, 10)))
            .map(|line| english(&line))
            .as_deref(),
        Some("fusing, 40%")
    );
    assert_eq!(
        job::phase_line(&RunState::Running, Some(&fuse_progress(0, 0)))
            .map(|line| english(&line))
            .as_deref(),
        Some("fusing")
    );
    assert_eq!(
        job::phase_line(&RunState::Paused, Some(&fuse_progress(4, 10))),
        None
    );
    assert_eq!(
        job::phase_line(&RunState::Running, Some(&fuse_progress(10, 10)))
            .map(|line| english(&line))
            .as_deref(),
        Some("finishing")
    );

    let mut controller = controller_with_frames("live_card_meta", 2);
    assert!(controller.start_fuse());
    let cards = controller.project_cards();
    let card = card_by_kind(&cards, "open");
    assert!(
        meta_line(card).starts_with("2 frames · "),
        "meta text must open with the frame count: {}",
        meta_line(card)
    );
    assert!(
        !meta_line(card).contains("step"),
        "meta text must never contain 'step': {}",
        meta_line(card)
    );

    settle_with_thumbnails(&mut controller, Duration::from_secs(120));
}

#[test]
fn clicking_a_card_switches_to_it() {
    let mut controller = controller_with_frames("click_switch", 2);
    open_mantis64_tab(&mut controller, "click_switch_second", 2);
    controller.select_project(0);
    controller.toggle_projects_overlay();
    assert!(controller.projects_overlay_open());

    controller.select_gallery_card(1);
    assert_eq!(controller.active_project(), Some(1));
    assert!(
        !controller.projects_overlay_open(),
        "switching closes the overlay, same as the tab strip"
    );

    // A not-opened card (index past every open tab) has nowhere to switch
    // to -- a no-op, never a panic.
    controller.toggle_projects_overlay();
    open_folder_with_a_skipped_subfolder(&mut controller, "click_switch_skip");
    let active_before = controller.active_project();
    let failure_index = controller.project_cards().len() - 1;
    controller.select_gallery_card(failure_index);
    assert_eq!(
        controller.active_project(),
        active_before,
        "a failure card click changes nothing"
    );
}

// ---------------------------------------------------------------------
// A card's picture: the project's own composite, downsampled once and
// cached; an unfused card carries its first frame; nothing is written.
// ---------------------------------------------------------------------

#[test]
fn card_picture_is_the_projects_composite() {
    let mut a = controller_with_frames("picture_a", 3);
    assert!(a.start_fuse());
    settle_with_thumbnails(&mut a, Duration::from_secs(120));
    let picture_a = card_by_kind(&a.project_cards(), "open")
        .picture
        .clone()
        .expect("a fused project must carry a picture");

    let mut b = controller_with_frames("picture_b", 2);
    assert!(b.start_fuse());
    settle_with_thumbnails(&mut b, Duration::from_secs(120));
    let picture_b = card_by_kind(&b.project_cards(), "open")
        .picture
        .clone()
        .expect("a fused project must carry a picture");

    assert_ne!(
        picture_a.rgba, picture_b.rgba,
        "two different projects' own composites must not render the same picture"
    );
}

#[test]
fn thumbnail_is_downsampled_once_and_cached() {
    let (mut controller, project_dir) =
        controller_with_frames_and_dir("mantis-512", "cached_once", 3);
    assert!(controller.start_fuse());
    settle_with_thumbnails(&mut controller, Duration::from_secs(120));

    controller.toggle_projects_overlay();
    let first_open = card_by_kind(&controller.project_cards(), "open")
        .picture
        .clone()
        .expect("a fused project must carry a picture");
    controller.toggle_projects_overlay();

    assert!(controller.save_active_project(|proposed| Some(proposed.to_path_buf())));
    let project_file = find_project_file(&project_dir);
    std::fs::remove_file(&project_file).expect("the sealed project must be removable");

    controller.toggle_projects_overlay();
    let second_open = card_by_kind(&controller.project_cards(), "open")
        .picture
        .clone()
        .expect("a cached picture must survive the project file's own removal");
    assert_eq!(
        first_open.rgba, second_open.rgba,
        "the picture must not be recomputed -- there is nothing left to read it from"
    );
}

#[test]
fn an_unfused_card_shows_its_first_frame() {
    let controller = controller_with_frames("unfused_picture", 3);
    let cards = controller.project_cards();
    let card = card_by_kind(&cards, "open");
    let picture = card
        .picture
        .as_ref()
        .expect("an unfused card still has a picture");
    assert_eq!(picture.width, focusforge_gui::overlay::THUMBNAIL_WIDTH);
    assert_eq!(picture.height, focusforge_gui::overlay::THUMBNAIL_HEIGHT);
    assert!(
        picture.rgba.iter().any(|&b| b != 0),
        "a real frame, not a blank slot"
    );
}

#[test]
fn overlay_writes_nothing_to_the_project() {
    let (mut controller, project_dir) =
        controller_with_frames_and_dir("mantis-64", "writes_nothing", 3);
    assert!(controller.start_fuse());
    settle_with_thumbnails(&mut controller, Duration::from_secs(120));

    assert!(controller.save_active_project(|proposed| Some(proposed.to_path_buf())));
    let project_file = find_project_file(&project_dir);
    let before_bytes = std::fs::read(&project_file).unwrap();
    let before_mtime = std::fs::metadata(&project_file)
        .unwrap()
        .modified()
        .unwrap();

    controller.toggle_projects_overlay();
    let _ = controller.project_cards();
    controller.scroll_gallery(10.0);
    controller.toggle_projects_overlay();

    let after_bytes = std::fs::read(&project_file).unwrap();
    let after_mtime = std::fs::metadata(&project_file)
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        before_bytes, after_bytes,
        "the overlay must not rewrite the project"
    );
    assert_eq!(
        before_mtime, after_mtime,
        "the overlay must not even touch the project's mtime"
    );
}

// ---------------------------------------------------------------------
// The four not-opened cards, and the one property the surface exists for.
// ---------------------------------------------------------------------

#[test]
fn four_failure_cards_have_their_shapes() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("four_kinds_scratch"));

    open_folder_with_a_skipped_subfolder(&mut controller, "four_kinds_skip");

    let as_given = seal_as_given_project("four_kinds_as_given");
    assert!(matches!(
        common::open_and_settle(&mut controller, &[as_given]),
        OpenOutcome::Opened(_)
    ));

    open_unreadable_frames(&mut controller, "four_kinds_fail");
    controller.select_project(controller.project_tabs().len() - 1);
    assert!(controller.start_fuse());
    settle_with_thumbnails(&mut controller, Duration::from_secs(60));

    open_mantis64_tab(&mut controller, "four_kinds_cancel", 2);
    controller.select_project(controller.project_tabs().len() - 1);
    assert!(controller.start_fuse());
    controller.cancel_fuse();
    settle_with_thumbnails(&mut controller, Duration::from_secs(120));

    let cards = controller.project_cards();
    assert_eq!(
        cards.len(),
        controller.project_tabs().len() + 1,
        "one card per open tab, plus the one not-a-project card with no tab"
    );

    let not_a_project = card_by_kind(&cards, "not-a-project");
    assert_eq!(words(&not_a_project.headline), "Not a project");
    assert_eq!(
        not_a_project.action_label, None,
        "Not a project has no action"
    );
    assert_eq!(not_a_project.stage, None);
    assert_eq!(
        words(&not_a_project.reason),
        "No stack images in this folder."
    );
    assert_eq!(not_a_project.meta_text, []);
    assert!(!not_a_project.opened, "the only unopened card");

    let sources_missing = card_by_kind(&cards, "sources-missing");
    assert_eq!(words(&sources_missing.headline), "Frames missing");
    assert_eq!(
        sources_missing.action_label,
        Some(Text::new(TextKey::FindFrames))
    );
    assert_eq!(words(&sources_missing.action_label), "Find frames…");
    assert_eq!(sources_missing.stage, None);
    assert_eq!(words(&sources_missing.reason), "2 of 2 frames are missing.");
    assert!(sources_missing.opened, "merged onto its own open project");

    let failed = card_by_kind(&cards, "failed");
    assert_eq!(words(&failed.headline), "Stacking failed");
    assert_eq!(words(&failed.action_label), "Run again");
    assert!(!words(&failed.reason).is_empty());
    assert!(failed.opened, "merged onto its own open project");

    let cancelled = card_by_kind(&cards, "cancelled");
    assert_eq!(words(&cancelled.headline), "Cancelled");
    assert_eq!(words(&cancelled.action_label), "Run again");
    assert_eq!(words(&cancelled.reason), "Nothing was saved.");
    assert!(words(&cancelled.stage).starts_with("Stopped while "));
    assert!(cancelled.opened, "merged onto its own open project");

    assert_eq!(
        english(&controller.gallery_heading()),
        "Projects",
        "a failure retitles it"
    );
    assert_eq!(controller.gallery_count_text(), "5", "every card shows");
    assert_eq!(
        words(&controller.gallery_note()),
        "1 did not open",
        "did not open counts only the not-a-project card"
    );
}

#[test]
fn the_gallery_heading_and_note_follow_the_cards_that_did_not_open() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("gallery_note_scratch"));
    let shown = |controller: &AppController| {
        (
            english(&controller.gallery_heading()),
            controller.gallery_note().as_ref().map(english),
        )
    };
    assert_eq!(shown(&controller), ("Open projects".to_string(), None));
    for (folder, note) in [
        ("gallery_note_one", "1 did not open"),
        ("gallery_note_two", "2 did not open"),
    ] {
        open_folder_with_a_skipped_subfolder(&mut controller, folder);
        assert_eq!(
            shown(&controller),
            ("Projects".to_string(), Some(note.to_string()))
        );
    }
}

#[test]
fn a_failed_stack_updates_the_open_tab_not_a_second_card() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("present_not_absent_scratch"));
    open_unreadable_frames(&mut controller, "present_not_absent");
    assert!(controller.start_fuse());
    settle_with_thumbnails(&mut controller, Duration::from_secs(60));

    // The tab itself stays open; its own card takes on the failure instead
    // of a second card appearing for the same attempt.
    assert_eq!(controller.project_tabs().len(), 1);
    let cards = controller.project_cards();
    assert_eq!(cards.len(), 1, "one tab, one card -- no duplicate");
    let failure = card_by_kind(&cards, "failed");
    assert_eq!(words(&failure.headline), "Stacking failed");
    assert!(failure.opened);
}

#[test]
fn a_failed_run_updates_its_own_card() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("abc_scratch"));
    open_mantis64_tab(&mut controller, "abc_a", 2);
    let mid_dir = open_mantis64_tab(&mut controller, "abc_mid", 3);
    open_mantis64_tab(&mut controller, "abc_c", 2);
    std::fs::write(mid_dir.join("01.tif"), b"not a tiff").unwrap();

    controller.select_project(1);
    assert!(controller.start_fuse());
    settle_with_thumbnails(&mut controller, Duration::from_secs(60));

    let cards = controller.project_cards();
    assert_eq!(cards.len(), 3, "one card per open tab, no duplicate");
    assert_eq!(cards[0].kind, "open");
    assert_eq!(cards[1].kind, "failed");
    assert!(
        cards[1].opened,
        "the merged card stays its own open project's card"
    );
    assert!(cards[1].current, "the failed tab is still the active one");
    assert_eq!(cards[2].kind, "open");
    assert_eq!(controller.gallery_count_text(), "3");
    assert_eq!(controller.gallery_note(), None);
}

#[test]
fn a_failed_run_titles_match_the_card_stage() {
    use focusforge_gui::job::{FailedOperation, Phase, failure_copy};

    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("titles_scratch"));
    let dir = open_mantis64_tab(&mut controller, "titles", 2);
    // Pixel data cut short: the header reads, the prepare pass fails.
    let frame = dir.join("01.tif");
    let bytes = std::fs::read(&frame).unwrap();
    std::fs::write(&frame, &bytes[..bytes.len() / 2]).unwrap();
    controller.set_param_value("prepare", "equalize", ParamValue::Bool(true));
    assert!(controller.start_fuse());
    settle_with_thumbnails(&mut controller, Duration::from_secs(60));
    let title = &controller
        .notifications()
        .last()
        .expect("a failure record")
        .title;
    assert_eq!(focusforge_gui::texts::english(title), "Preparing failed");
    let cards = controller.project_cards();
    assert_eq!(
        words(&card_by_kind(&cards, "failed").stage),
        "Failed while preparing"
    );

    let phases = [
        Phase::Developing,
        Phase::Preparing,
        Phase::Aligning,
        Phase::Fusing,
        Phase::Writing,
    ];
    for operation in [
        FailedOperation::Setup,
        FailedOperation::Alignment,
        FailedOperation::Fusion,
    ] {
        for phase in phases {
            let copy = failure_copy(operation, phase, None, false);
            let title = focusforge_gui::texts::english(&copy.title);
            let word = title
                .strip_suffix(" failed")
                .unwrap_or_else(|| panic!("{:?} is not '<stage> failed'", copy.title));
            let stage_line = english(&copy.stage);
            let stage = stage_line
                .strip_prefix("Failed while ")
                .unwrap_or_else(|| panic!("{:?} is not 'Failed while <stage>'", copy.stage));
            let expected = match operation {
                FailedOperation::Setup => ("Setup", "setting up"),
                FailedOperation::Alignment => ("Alignment", "aligning"),
                _ => match phase {
                    Phase::Developing => ("Developing", "developing"),
                    Phase::Preparing => ("Preparing", "preparing"),
                    Phase::Aligning | Phase::Fusing => ("Fusing", "fusing"),
                    Phase::Writing => ("Writing", "writing"),
                },
            };
            assert_eq!((word, stage), expected, "{operation:?} in {phase:?}");
        }
    }
}

#[test]
fn a_failure_keeps_earlier_checkpoints() {
    let (mut controller, dir) = controller_with_frames_and_dir("mantis-64", "keeps_checkpoints", 2);
    assert!(controller.start_fuse());
    settle_with_thumbnails(&mut controller, Duration::from_secs(60));
    assert_eq!(controller.checkpoint_count(), Some(1));

    std::fs::write(dir.join("01.tif"), b"not a tiff").unwrap();
    assert!(controller.start_fuse());
    settle_with_thumbnails(&mut controller, Duration::from_secs(60));

    assert_eq!(
        controller.checkpoint_count(),
        Some(1),
        "the earlier checkpoint survives a later failure"
    );
    let cards = controller.project_cards();
    let card = card_by_kind(&cards, "failed");
    assert!(meta_line(card).ends_with("1 checkpoint"));
    assert!(card.unsaved, "the held checkpoint keeps the tab unsaved");
}

#[test]
fn run_again_stays_on_one_card_until_success() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("run_again_scratch"));
    open_mantis64_tab(&mut controller, "run_again_healthy", 2);
    let fail_dir = open_unreadable_frames(&mut controller, "run_again_fail");
    assert!(controller.start_fuse());
    settle_with_thumbnails(&mut controller, Duration::from_secs(60));

    assert!(
        !controller.run_gallery_action(0),
        "the healthy card's own tab carries no failure to replay"
    );

    assert!(controller.run_gallery_action(1));
    settle_with_thumbnails(&mut controller, Duration::from_secs(60));
    assert_eq!(
        controller.active_project(),
        Some(1),
        "run again makes its tab active"
    );
    assert_eq!(
        controller.project_cards().len(),
        2,
        "still one card per tab"
    );

    assert!(controller.run_gallery_action(1));
    settle_with_thumbnails(&mut controller, Duration::from_secs(60));
    assert_eq!(
        controller.project_cards().len(),
        2,
        "a repeated failure updates the same card, not a new one"
    );

    std::fs::copy(
        common::fixture_frame("mantis-64", 1),
        fail_dir.join("01.tif"),
    )
    .unwrap();
    assert!(controller.run_gallery_action(1));
    settle_with_thumbnails(&mut controller, Duration::from_secs(60));
    let cards = controller.project_cards();
    assert_eq!(cards.len(), 2);
    assert_eq!(cards[1].kind, "open");
    assert_eq!(controller.checkpoint_count(), Some(1));
}

/// Run again on a failed card, started from inside the open overview,
/// raises no toast for its own failure: the overview stays open, a second
/// record is kept, and the card it re-ran still reads `failed` with one
/// card per tab.
#[test]
fn run_again_failure_over_the_overview_raises_no_toast() {
    use slint::ComponentHandle;
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));

    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("run_again_over_overview_scratch"));
    open_mantis64_tab(&mut controller, "run_again_over_overview_healthy", 2);
    open_unreadable_frames(&mut controller, "run_again_over_overview_failing");
    let controller = Arc::new(Mutex::new(controller));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);

    // The first failure, from the tab's own Fuse stack -- let its toast
    // expire so the second opening below is the one under test.
    app.global::<Shell>().invoke_fuse_requested();
    common::settle_via_job_timer(&controller, Duration::from_secs(60));
    assert!(app.global::<Shell>().get_toast_open());
    controller
        .lock()
        .unwrap()
        .expire_toast(std::time::Instant::now() + Duration::from_secs(7));
    focusforge_gui::bridge::push_toast(
        &app,
        &controller,
        &std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    assert!(
        !app.global::<Shell>().get_toast_open(),
        "the first toast must have expired before the retry"
    );

    controller.lock().unwrap().toggle_projects_overlay();
    focusforge_gui::bridge::push_projects_overlay(&app, &controller.lock().unwrap());

    let failing_index = 1;
    app.global::<Shell>()
        .invoke_projects_card_action_clicked(failing_index as i32);
    common::settle_via_job_timer(&controller, Duration::from_secs(60));

    assert!(
        !app.global::<Shell>().get_toast_open(),
        "Projects shows no toast for Run again's failure"
    );
    assert_eq!(controller.lock().unwrap().notifications().len(), 2);
    assert!(
        app.global::<Shell>().get_projects_overlay_open(),
        "the overview must stay open"
    );

    let cards = controller.lock().unwrap().project_cards();
    assert_eq!(cards.len(), 2, "still one card per tab");
    assert_eq!(cards[failing_index].kind, "failed");
}

#[test]
fn a_cancelled_run_stays_on_its_own_card() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("cancel_scratch"));
    open_mantis64_tab(&mut controller, "cancel_a", 2);
    open_mantis64_tab(&mut controller, "cancel_b", 2);
    controller.select_project(1);
    assert!(controller.start_fuse());
    controller.cancel_fuse();
    settle_with_thumbnails(&mut controller, Duration::from_secs(120));

    let cards = controller.project_cards();
    assert_eq!(
        cards.len(),
        2,
        "one card per tab, no separate cancelled card"
    );
    let cancelled = card_by_kind(&cards, "cancelled");
    assert!(cancelled.opened);
    assert_eq!(cancelled.project_name, "cancel_b_frames");
    assert_eq!(controller.gallery_count_text(), "2");
    assert_eq!(controller.gallery_note(), None);
}

#[test]
fn a_failure_survives_a_save_and_leaves_with_its_tab() {
    let (mut controller, dir) = controller_with_frames_and_dir("mantis-64", "survives_save", 2);
    assert!(controller.start_fuse());
    settle_with_thumbnails(&mut controller, Duration::from_secs(60));
    assert_eq!(controller.checkpoint_count(), Some(1));

    std::fs::write(dir.join("01.tif"), b"not a tiff").unwrap();
    assert!(controller.start_fuse());
    settle_with_thumbnails(&mut controller, Duration::from_secs(60));
    assert_eq!(
        card_by_kind(&controller.project_cards(), "failed").project_name,
        "survives_save_frames"
    );

    assert!(controller.save_active_project(|proposed| Some(proposed.to_path_buf())));
    let cards = controller.project_cards();
    assert_eq!(cards.len(), 1);
    assert_eq!(
        cards[0].kind, "failed",
        "the failure survives the Unsaved -> Opened identity change"
    );

    controller.close_project(0);
    assert!(
        controller.project_cards().is_empty(),
        "the failure leaves with its tab"
    );
}

#[test]
fn sources_missing_is_located_on_its_own_card() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("sources_missing_scratch"));
    let project_path = seal_as_given_project("sources_missing");
    let frames_dir =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("sources_missing_source_frames");
    assert!(matches!(
        common::open_and_settle(&mut controller, &[project_path]),
        OpenOutcome::Opened(_)
    ));

    assert_eq!(controller.gallery_failure_kind(0), Some("sources-missing"));

    // The right folder, byte-identical to what the project was sealed
    // over -- `copy_frame` always copies from the same golden fixture, so
    // recreating it here reproduces the same content hash.
    std::fs::create_dir_all(&frames_dir).unwrap();
    for i in 0..2 {
        copy_frame_from("mantis-64", &frames_dir, &format!("{i:02}.tif"), i);
    }
    let tab_id = controller.tab_id_at(0).unwrap();
    common::locate_and_settle(
        &mut controller,
        focusforge_gui::entry::LocateTarget::Tab(tab_id),
        frames_dir,
    );
    assert_eq!(controller.gallery_failure_kind(0), None);
    assert_eq!(controller.project_cards()[0].kind, "open");
}

#[test]
fn locate_frames_refuses_a_folder_of_different_content() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("sources_missing_wrong_scratch"));
    let project_path = seal_as_given_project("sources_missing_wrong");
    let wrong_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("sources_missing_wrong_folder");
    std::fs::create_dir_all(&wrong_dir).unwrap();
    std::fs::write(wrong_dir.join("00.tif"), b"not the right bytes").unwrap();
    std::fs::write(wrong_dir.join("01.tif"), b"not the right bytes either").unwrap();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[project_path]),
        OpenOutcome::Opened(_)
    ));

    let tab_id = controller.tab_id_at(0).unwrap();
    common::locate_and_settle(
        &mut controller,
        focusforge_gui::entry::LocateTarget::Tab(tab_id),
        wrong_dir,
    );
    assert_eq!(
        controller.gallery_failure_kind(0),
        Some("sources-missing"),
        "a folder of different content must not clear the card"
    );
    assert!(controller.last_refusal().is_some());
}

// ---------------------------------------------------------------------
// No card shows a measure; no control acts on several cards at once.
// ---------------------------------------------------------------------

#[test]
fn no_card_shows_a_measure() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("no_measure_scratch"));
    open_folder_with_a_skipped_subfolder(&mut controller, "no_measure_skip");
    let as_given = seal_as_given_project("no_measure_as_given");
    assert!(matches!(
        common::open_and_settle(&mut controller, &[as_given]),
        OpenOutcome::Opened(_)
    ));
    open_unreadable_frames(&mut controller, "no_measure_fail");
    controller.select_project(controller.project_tabs().len() - 1);
    assert!(controller.start_fuse());
    settle_with_thumbnails(&mut controller, Duration::from_secs(60));

    let forbidden = ["%", "ratio", "sharpn", "coheren"];
    let mut found = Vec::new();
    for card in controller.project_cards() {
        for field in [
            card.project_name.clone(),
            meta_line(&card),
            words(&card.headline),
            words(&card.stage),
            words(&card.reason),
            words(&card.action_label),
        ] {
            let lower = field.to_lowercase();
            for needle in forbidden {
                if lower.contains(needle) {
                    found.push(format!("{needle:?} in {field:?}"));
                }
            }
        }
    }
    assert!(found.is_empty(), "found measure-shaped text: {found:?}");
}

#[test]
fn no_control_acts_on_several_cards() {
    // A scan, not a type check: every gallery action the controller exposes
    // takes exactly one card's own index, never a collection of them.
    let path = common::src_dir().join("controller.rs");
    let contents = std::fs::read_to_string(&path).unwrap();
    let start = contents
        .find("-- The projects overlay:")
        .expect("the overlay section must exist");
    let after = &contents[start..];
    let end = after[1..]
        .find("\n    // -- ")
        .map(|i| i + 1)
        .unwrap_or(after.len());
    let section = common::strip_line_comments(&after[..end]);

    // "selected" is deliberately not in this list: a single tab's own
    // one-frame `selected` field is a scalar, not a batch of cards.
    let forbidden = ["Vec<usize>", "[usize]", "indices", "multi"];
    let mut found = Vec::new();
    for needle in forbidden {
        if section.contains(needle) {
            found.push(needle);
        }
    }
    assert!(
        found.is_empty(),
        "the overlay's own controller section names a batch control: {found:?}"
    );
}

// ---------------------------------------------------------------------
// The rail's actions and shortcuts; `Esc`/`Ctrl+N/O/S/W` cannot be
// shadowed by a rebind; the `Recent` list persists.
// ---------------------------------------------------------------------

#[test]
fn rail_actions_and_shortcuts() {
    let mut controller = controller_with_frames("rail_actions", 2);
    controller.toggle_projects_overlay();

    assert_eq!(
        controller.chrome_key(
            "n",
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            }
        ),
        ChromeKey::NewProject
    );
    assert_eq!(
        controller.chrome_key(
            "o",
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            }
        ),
        ChromeKey::OpenProject
    );
    assert_eq!(
        controller.chrome_key(
            "s",
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            }
        ),
        ChromeKey::Consumed,
        "Ctrl+S does nothing while Save project is disabled"
    );
    let tabs_before = controller.project_tabs().len();
    assert_eq!(
        controller.chrome_key(
            "w",
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            }
        ),
        ChromeKey::Consumed
    );
    assert_eq!(
        controller.project_tabs().len(),
        tabs_before - 1,
        "Ctrl+W actually closes the active project"
    );

    // A bare, unmodified key is not a chrome key at all.
    assert_eq!(controller.chrome_key("n", Modifiers::NONE), ChromeKey::None);
}

#[test]
fn a_rebind_cannot_shadow_a_chrome_key() {
    let mut controller = controller_with_frames("rebind_shadow", 2);
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::NONE
    };
    let mut table = InputTable::default();
    for key in ['\u{1b}', 'n', 'o', 's', 'w'] {
        table.bindings.push(Binding {
            trigger: Trigger::Key {
                key,
                mods: if key == '\u{1b}' {
                    Modifiers::NONE
                } else {
                    ctrl
                },
            },
            stacking: Some(Action::ZoomAtCursor),
            editor: Some(Action::ZoomAtCursor),
        });
    }
    controller.install_input_table(table);

    // The overlay closed: the rebind still cannot shadow the chords.
    assert!(!controller.projects_overlay_open());
    assert_eq!(controller.chrome_key("n", ctrl), ChromeKey::NewProject);
    assert_eq!(controller.chrome_key("o", ctrl), ChromeKey::OpenProject);
    assert_eq!(controller.chrome_key("s", ctrl), ChromeKey::Consumed);
    let tabs_before = controller.project_tabs().len();
    assert_eq!(controller.chrome_key("w", ctrl), ChromeKey::Consumed);
    assert_eq!(
        controller.project_tabs().len(),
        tabs_before - 1,
        "Ctrl+W closes a tab with the overlay closed too"
    );

    // A fresh tab for the overlay-open half of the test. Past
    // `AppController::CLOSE_DEBOUNCE`, so this close is not the first one's
    // double-click guard swallowing it.
    open_mantis64_tab(&mut controller, "rebind_shadow_reopen", 2);
    std::thread::sleep(Duration::from_millis(350));

    controller.toggle_projects_overlay();
    assert_eq!(controller.chrome_key("n", ctrl), ChromeKey::NewProject);
    assert_eq!(controller.chrome_key("o", ctrl), ChromeKey::OpenProject);
    assert_eq!(controller.chrome_key("s", ctrl), ChromeKey::Consumed);
    let tabs_before = controller.project_tabs().len();
    assert_eq!(controller.chrome_key("w", ctrl), ChromeKey::Consumed);
    assert_eq!(controller.project_tabs().len(), tabs_before - 1);
    assert_eq!(
        controller.chrome_key("\u{1b}", Modifiers::NONE),
        ChromeKey::Consumed
    );
    assert!(!controller.projects_overlay_open());
}

#[test]
fn chrome_keys_work_with_the_overlay_closed() {
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::NONE
    };
    let mut controller = controller_with_frames("closed_chords", 2);
    assert!(!controller.projects_overlay_open());

    assert_eq!(controller.chrome_key("n", ctrl), ChromeKey::NewProject);
    assert_eq!(controller.chrome_key("N", ctrl), ChromeKey::NewProject);
    assert_eq!(controller.chrome_key("o", ctrl), ChromeKey::OpenProject);
    assert_eq!(controller.chrome_key("O", ctrl), ChromeKey::OpenProject);
    assert_eq!(
        controller.chrome_key("s", ctrl),
        ChromeKey::Consumed,
        "nothing fused yet"
    );

    assert!(controller.start_fuse());
    settle_with_thumbnails(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.chrome_key("s", ctrl), ChromeKey::SaveProject);
    assert_eq!(controller.chrome_key("S", ctrl), ChromeKey::SaveProject);
    assert!(controller.save_active_project(|proposed| Some(proposed.to_path_buf())));
    assert!(!controller.save_enabled(), "the save leaves nothing held");

    // Boundaries: `Esc`, a bare letter, `Ctrl+W` with zero tabs.
    assert_eq!(
        controller.chrome_key("\u{1b}", Modifiers::NONE),
        ChromeKey::None
    );
    assert!(!controller.projects_overlay_open());
    assert_eq!(controller.chrome_key("n", Modifiers::NONE), ChromeKey::None);

    let tabs_before = controller.project_tabs().len();
    assert_eq!(controller.chrome_key("w", ctrl), ChromeKey::Consumed);
    assert_eq!(
        controller.project_tabs().len(),
        tabs_before - 1,
        "Ctrl+W closes a tab with nothing to lose"
    );
    assert!(controller.pending_close().is_none());

    assert_eq!(
        controller.chrome_key("w", ctrl),
        ChromeKey::Consumed,
        "Ctrl+W with no project tab open must not panic"
    );
}

#[test]
fn recent_list_persists_and_caps_at_five() {
    use focusforge_gui::recent;

    let config_dir = tree("recent_config");
    let mut controller = AppController::new();
    controller.install_recent(recent::load(&config_dir), config_dir.clone());
    controller.set_scratch_root_for_test(tree("recent_scratch"));

    for i in 0..6 {
        let project = seal_as_given_project(&format!("recent_open_{i}"));
        common::open_and_settle(&mut controller, &[project]);
    }

    let rows = controller.recent_rows(0);
    assert_eq!(rows.len(), 5, "the list caps at five entries");
    assert!(
        rows[0].folder.contains("recent_open_5_project"),
        "the newest open is first: {}",
        rows[0].folder
    );

    let mut fresh = AppController::new();
    fresh.install_recent(recent::load(&config_dir), config_dir.clone());
    assert_eq!(
        fresh.recent_rows(0),
        rows,
        "the list must survive a restart, loaded from the same config dir"
    );

    let missing_dir = tree("recent_missing");
    assert!(recent::load(&missing_dir).is_empty());

    let corrupt_dir = tree("recent_corrupt");
    std::fs::write(corrupt_dir.join("settings.toml"), b"not valid toml {{{").unwrap();
    assert!(
        recent::load(&corrupt_dir).is_empty(),
        "an unparsable file must read as an empty list, not a panic"
    );
    let mut after_corrupt = AppController::new();
    after_corrupt.install_recent(recent::load(&corrupt_dir), corrupt_dir);
    assert!(after_corrupt.recent_rows(0).is_empty());
}

#[test]
fn opening_a_folder_group_records_nothing_in_recent() {
    use focusforge_gui::recent;

    let config_dir = tree("recent_folder_group_config");
    let mut controller = AppController::new();
    controller.install_recent(recent::load(&config_dir), config_dir.clone());
    open_mantis64_tab(&mut controller, "recent_folder_group", 2);
    assert!(controller.recent_rows(0).is_empty());
    assert!(!config_dir.join("settings.toml").exists());

    let project = seal_as_given_project("recent_folder_group_sealed");
    common::open_and_settle(&mut controller, std::slice::from_ref(&project));
    assert_eq!(controller.recent_rows(0).len(), 1);
    let loaded = recent::load(&config_dir);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].path, project);
}

#[test]
fn old_folder_entries_are_dropped_when_recent_loads() {
    use focusforge_gui::recent;

    let config_dir = tree("recent_old_folders_config");
    let entry = |name: &str, path: &str| RecentEntry {
        name: name.to_string(),
        folder: config_dir.clone(),
        path: config_dir.join(path),
        opened_at: 0,
    };
    let written = [
        entry("frames", "frames"),
        entry("lower", "lower.ffp"),
        entry("upper", "UPPER.FFP"),
        entry("gone", "gone/missing.ffp"),
        entry("other", "notes.txt"),
    ];
    recent::save(&config_dir, &written).unwrap();

    let names: Vec<String> = recent::load(&config_dir)
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, ["lower", "upper", "gone"]);
}

// ---------------------------------------------------------------------
// A click on a `Recent` row opens what that row names.
// ---------------------------------------------------------------------

#[test]
fn recent_row_opens_its_target() {
    let project_path = seal_as_given_project("recent_open_target");
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("recent_open_target_scratch"));
    controller.install_recent(
        vec![RecentEntry {
            name: "demo".to_string(),
            folder: project_path.parent().unwrap().to_path_buf(),
            path: project_path.clone(),
            opened_at: 0,
        }],
        tree("recent_open_target_config"),
    );
    controller.toggle_projects_overlay();
    assert!(controller.projects_overlay_open());

    let handle = controller
        .open_recent(0)
        .expect("a target with no open tab must start a load, same as `Open project…`");
    handle.join().expect("the load worker did not panic");
    let outcome = controller.settle_open();
    assert!(
        matches!(outcome, Some(OpenOutcome::Opened(_))),
        "the same outcome `Open project…` gives for this target"
    );

    assert_eq!(
        controller.project_tabs().len(),
        1,
        "the opened project is added as a tab"
    );
    assert_eq!(
        controller.active_project(),
        Some(0),
        "the first opened project is selected"
    );
    assert!(
        !controller.projects_overlay_open(),
        "a successful open closes the overlay"
    );
}

/// A fresh directory of `count` copied fixture frames, not yet opened.
fn frames_dir(name: &str, count: usize) -> PathBuf {
    let root = tree(&format!("{name}_frames"));
    for i in 0..count {
        copy_frame_from("mantis-64", &root, &format!("{i:02}.tif"), i);
    }
    root
}

#[test]
fn overlay_opened_during_a_load_survives_it() {
    let mut controller = AppController::new();
    let first = frames_dir("overlay_during_load_first", 2);
    let second = frames_dir("overlay_during_load_second", 2);

    let handle = controller
        .open_paths(std::slice::from_ref(&first))
        .expect("the first load starts");
    assert!(controller.load_in_flight());
    controller.toggle_projects_overlay();
    handle.join().expect("the load worker did not panic");
    assert!(matches!(
        controller.settle_open(),
        Some(OpenOutcome::Opened(_))
    ));
    assert!(
        controller.projects_overlay_open(),
        "an overlay opened while the load ran stays open when it lands"
    );

    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&second)),
        OpenOutcome::Opened(_)
    ));
    assert!(
        controller.projects_overlay_open(),
        "a second load landing leaves it open too"
    );

    controller.select_project(0);
    assert!(
        !controller.projects_overlay_open(),
        "a tab switch closes an overlay that survived a load"
    );

    let third = frames_dir("overlay_during_load_third", 2);
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&third)),
        OpenOutcome::Opened(_)
    ));
    assert!(
        !controller.projects_overlay_open(),
        "the overlay stays closed after a later load"
    );
}

#[test]
fn overlay_opened_before_a_load_still_closes_when_it_lands() {
    let mut controller = AppController::new();
    let first = frames_dir("overlay_before_load_first", 2);
    controller.toggle_projects_overlay();
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&first)),
        OpenOutcome::Opened(_)
    ));
    assert!(
        !controller.projects_overlay_open(),
        "an overlay open before the load started closes on arrival"
    );
}

#[test]
fn recent_row_switches_to_an_open_tab() {
    let (mut controller, first_dir) =
        controller_with_frames_and_dir("mantis-64", "recent_switch", 2);
    open_mantis64_tab(&mut controller, "recent_switch_second", 2);
    assert_eq!(controller.active_project(), Some(1));

    controller.install_recent(
        vec![RecentEntry {
            name: "first".to_string(),
            folder: first_dir.clone(),
            path: first_dir,
            opened_at: 0,
        }],
        tree("recent_switch_config"),
    );
    controller.toggle_projects_overlay();

    assert!(
        controller.open_recent(0).is_none(),
        "a target already open in a tab starts no new load"
    );
    assert_eq!(
        controller.active_project(),
        Some(0),
        "the click switches to the tab already holding that target"
    );
    assert_eq!(
        controller.project_tabs().len(),
        2,
        "no second tab is opened for the same target"
    );
    assert!(
        !controller.projects_overlay_open(),
        "switching tabs closes the overlay too"
    );
}

#[test]
fn recent_row_missing_target_is_refused() {
    let mut controller = controller_with_frames("recent_missing_target", 1);
    let missing_dir = tree("recent_missing_target_gone");
    std::fs::remove_dir_all(&missing_dir).expect("the target must exist, then vanish");
    controller.install_recent(
        vec![RecentEntry {
            name: "gone".to_string(),
            folder: missing_dir.clone(),
            path: missing_dir.clone(),
            opened_at: 0,
        }],
        tree("recent_missing_target_config"),
    );
    controller.toggle_projects_overlay();
    let tabs_before = controller.project_tabs();
    let active_before = controller.active_project();

    assert!(
        controller.open_recent(0).is_none(),
        "a missing target starts no worker"
    );
    assert_eq!(
        controller.project_tabs(),
        tabs_before,
        "the tab list is unchanged"
    );
    assert_eq!(
        controller.active_project(),
        active_before,
        "the active tab is unchanged"
    );

    let mut baseline = AppController::new();
    baseline.open_paths(&[missing_dir]);
    assert_eq!(
        controller.last_refusal(),
        baseline.last_refusal(),
        "the same refusal `open_paths` raises for the same missing path"
    );
}

#[test]
fn recent_row_out_of_range_or_busy_is_ignored() {
    let mut controller = controller_with_frames("recent_out_of_range", 1);
    let only_dir = tree("recent_out_of_range_folder");
    controller.install_recent(
        vec![RecentEntry {
            name: "only".to_string(),
            folder: only_dir.clone(),
            path: only_dir,
            opened_at: 0,
        }],
        tree("recent_out_of_range_config"),
    );
    let tabs_before = controller.project_tabs();
    let active_before = controller.active_project();

    assert!(
        controller.open_recent(5).is_none(),
        "an index past the end of the list starts no worker"
    );
    assert_eq!(controller.project_tabs(), tabs_before);
    assert_eq!(controller.active_project(), active_before);

    let busy_dir = tree("recent_out_of_range_busy_target");
    copy_frame_from("mantis-64", &busy_dir, "00.tif", 0);
    let second_dir = tree("recent_out_of_range_second_target");
    copy_frame_from("mantis-64", &second_dir, "00.tif", 1);
    let mut busy_controller = AppController::new();
    busy_controller.set_scratch_root_for_test(tree("recent_out_of_range_busy_scratch"));
    busy_controller.install_recent(
        vec![RecentEntry {
            name: "second".to_string(),
            folder: second_dir.clone(),
            path: second_dir,
            opened_at: 0,
        }],
        tree("recent_out_of_range_busy_config"),
    );
    let handle = busy_controller
        .open_paths(&[busy_dir])
        .expect("the first load must start");

    assert!(
        busy_controller.open_recent(0).is_none(),
        "a click while a load is in flight starts no second worker"
    );
    assert!(
        busy_controller.project_tabs().is_empty(),
        "the dropped click adds no tab"
    );

    handle.join().expect("the load worker did not panic");
    busy_controller.settle_open();
}

#[test]
fn recent_row_opens_its_path_not_its_folder() {
    use focusforge_gui::recent;

    let project_path = seal_as_given_project("recent_path_project");

    let config_dir = tree("recent_path_config");
    recent::save(
        &config_dir,
        &[RecentEntry {
            name: "demo".to_string(),
            folder: config_dir.join("no_such_folder"),
            path: project_path,
            opened_at: 0,
        }],
    )
    .unwrap();

    let entries = recent::load(&config_dir);
    assert_eq!(entries.len(), 1, "the saved row loads back");

    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("recent_path_scratch"));
    controller.install_recent(entries, config_dir);
    controller.toggle_projects_overlay();

    let handle = controller
        .open_recent(0)
        .expect("the row's `path` starts a load although its `folder` does not exist");
    handle.join().expect("the load worker did not panic");
    let outcome = controller.settle_open();
    assert!(
        matches!(outcome, Some(OpenOutcome::Opened(_))),
        "the path opens the same as any other target"
    );
    assert_eq!(controller.project_tabs().len(), 1);
}

// ---------------------------------------------------------------------
// The grid arithmetic and the scroll offset it clamps against.
// ---------------------------------------------------------------------

#[test]
fn gallery_lays_out_and_scrolls() {
    use focusforge_gui::overlay::{
        CARD_GAP, CARD_HEIGHT, CARD_WIDTH, card_origin, columns, content_height,
    };

    // A width that fits two whole columns and half of a third.
    let width = 2.0 * CARD_WIDTH + CARD_GAP + CARD_WIDTH / 2.0;
    assert_eq!(columns(width), 2);
    assert_eq!(content_height(5, 2), 3.0 * CARD_HEIGHT + 2.0 * CARD_GAP);
    assert_eq!(card_origin(2, 2), (0.0, CARD_HEIGHT + CARD_GAP));
    assert_eq!(
        card_origin(3, 2),
        (CARD_WIDTH + CARD_GAP, CARD_HEIGHT + CARD_GAP)
    );

    let mut controller = controller_with_frames("gallery_scroll", 1);
    for i in 0..5 {
        open_mantis64_tab(&mut controller, &format!("gallery_scroll_{i}"), 1);
    }
    controller.set_gallery_width(width);
    controller.set_gallery_viewport_height(300.0);

    controller.scroll_gallery(100_000.0);
    let content = controller.gallery_content_height_px();
    let max_scroll = (content - 300.0).max(0.0);
    assert_eq!(
        controller.gallery_scroll_y(),
        max_scroll,
        "scroll clamps at the bottom"
    );

    controller.scroll_gallery(-100_000.0);
    assert_eq!(
        controller.gallery_scroll_y(),
        0.0,
        "scroll clamps at the top"
    );
}

/// The projects gallery's scrollbar grabs the thumb without jumping, centres
/// it on a bare-track press, drags by content over viewport, clamps at both
/// ends and re-clamps on a resize that fits the content.
#[test]
fn gallery_scrollbar_press_jump_drag_and_clamp() {
    use focusforge_gui::overlay::{CARD_GAP, CARD_WIDTH};

    let mut controller = controller_with_frames("gallery_scrollbar_pane", 1);
    for i in 0..5 {
        open_mantis64_tab(&mut controller, &format!("gallery_scrollbar_pane_{i}"), 1);
    }
    controller.set_gallery_width(2.0 * CARD_WIDTH + CARD_GAP + CARD_WIDTH / 2.0);
    controller.set_gallery_viewport_height(300.0);
    let content = controller.gallery_content_height_px();
    common::assert_scrollbar_pane(
        &mut controller,
        &common::ScrollbarPane {
            press: AppController::gallery_scrollbar_pointer,
            drag: AppController::gallery_scrollbar_dragged,
            offset: AppController::gallery_scroll_y,
            resize: AppController::set_gallery_viewport_height,
            content,
            viewport: 300.0,
        },
        "projects gallery",
    );
}

// ---------------------------------------------------------------------
// Scrolling and progress reuse every picture; a hidden overlay publishes
// nothing until it opens again.
// ---------------------------------------------------------------------

/// `(row_updates, thumbnail_bytes)` so far.
fn overlay_counters() -> (u64, u64) {
    let snapshot = focusforge_core::timing::timing_snapshot().expect("trace accounting is enabled");
    (snapshot.row_updates, snapshot.thumbnail_bytes)
}

type Captured = std::sync::Arc<std::sync::Mutex<Vec<focusforge_gui::ShellEvent>>>;

/// A 1100x500 window over three two-frame projects with project 0 active,
/// the bridge installed and every event captured rather than performed.
fn overlay_window(
    name: &str,
    recent_dir: Option<&Path>,
) -> (
    focusforge_gui::AppWindow,
    std::sync::Arc<std::sync::Mutex<AppController>>,
    Captured,
    focusforge_gui::bridge::Installed,
) {
    use slint::ComponentHandle;
    use std::sync::{Arc, Mutex};

    focusforge_core::timing::enable_trace_accounting();
    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1100, 500));
    let mut controller = AppController::new();
    if let Some(dir) = recent_dir {
        controller.install_recent(focusforge_gui::recent::load(dir), dir.to_path_buf());
    }
    controller.set_scratch_root_for_test(tree(&format!("{name}_scratch")));
    for i in 0..3 {
        open_mantis64_tab(&mut controller, &format!("{name}_{i}"), 2);
    }
    controller.select_project(0);
    let controller = Arc::new(Mutex::new(controller));
    let installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    let events: Captured = Arc::new(Mutex::new(Vec::new()));
    controller.lock().unwrap().set_sink(Arc::new({
        let events = events.clone();
        move |event| events.lock().unwrap().push(event)
    }));
    app.global::<Shell>().set_project_loaded(true);
    (app, controller, events, installed)
}

fn shown_pictures(app: &focusforge_gui::AppWindow) -> Vec<slint::Image> {
    use slint::Model;
    app.global::<Shell>()
        .get_project_cards()
        .iter()
        .map(|c| c.picture)
        .collect()
}

#[test]
fn gallery_scrolling_and_progress_reuse_every_picture() {
    use focusforge_gui::ShellEvent;
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::{ComponentHandle, Model};

    if common::ran_in_child("projects_overlay::gallery_scrolling_and_progress_reuse_every_picture")
    {
        return;
    }
    let (app, controller, events, _installed) = overlay_window("gallery_reuse", None);
    let push = || {
        focusforge_gui::bridge::push_projects_overlay(&app, &controller.lock().unwrap());
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    };
    // What the event loop does with each captured event.
    let perform = || {
        let drained: Vec<ShellEvent> = events.lock().unwrap().drain(..).collect();
        for event in &drained {
            match event {
                ShellEvent::GalleryScrolled => app
                    .global::<Shell>()
                    .set_gallery_scroll_y(controller.lock().unwrap().gallery_scroll_y()),
                ShellEvent::OverlayChanged => push(),
                _ => {}
            }
        }
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
        drained
    };
    let dispatch = |event: WindowEvent| {
        app.window().dispatch_event(event);
        perform()
    };

    controller.lock().unwrap().toggle_projects_overlay();
    perform();
    perform();
    let before = overlay_counters();
    let pictures = shown_pictures(&app);
    assert_eq!(pictures.len(), 3);

    let hit = i_slint_backend_testing::ElementQuery::from_root(&app)
        .match_id("FFProjectsGallery::hit-area")
        .find_first()
        .expect("the open gallery is mounted");
    let mut seen = dispatch(WindowEvent::PointerScrolled {
        position: element_center(&hit),
        delta_x: 0.0,
        delta_y: -100_000.0,
    });
    let bottom = controller.lock().unwrap().gallery_scroll_y();
    assert!(bottom > 0.0, "the wheel moved the gallery");
    assert_eq!(app.global::<Shell>().get_gallery_scroll_y(), bottom);

    // A press on the bare track above the thumb jumps back to the top. The
    // gallery's bar is the nearest one right of its viewport.
    let (hit_pos, hit_size) = (hit.absolute_position(), hit.size());
    let right = hit_pos.x + hit_size.width;
    let track = i_slint_backend_testing::ElementQuery::from_root(&app)
        .match_id("FFScrollbar::track-area")
        .find_all()
        .into_iter()
        .filter(|t| {
            let c = element_center(t);
            c.x > right && c.y > hit_pos.y && c.y < hit_pos.y + hit_size.height
        })
        .min_by(|a, b| element_center(a).x.total_cmp(&element_center(b).x))
        .expect("the gallery scrollbar is mounted");
    let top =
        slint::LogicalPosition::new(element_center(&track).x, track.absolute_position().y + 1.0);
    for event in [
        WindowEvent::PointerMoved { position: top },
        WindowEvent::PointerPressed {
            position: top,
            button: PointerEventButton::Left,
        },
        WindowEvent::PointerReleased {
            position: top,
            button: PointerEventButton::Left,
        },
    ] {
        seen.extend(dispatch(event));
    }
    assert_eq!(controller.lock().unwrap().gallery_scroll_y(), 0.0);
    assert_eq!(app.global::<Shell>().get_gallery_scroll_y(), 0.0);

    controller
        .lock()
        .unwrap()
        .set_gallery_viewport_height(120.0);
    seen.extend(perform());

    assert_eq!(overlay_counters(), before, "scrolling touches no card");
    assert!(!seen.contains(&ShellEvent::OverlayChanged), "{seen:?}");
    assert!(seen.contains(&ShellEvent::GalleryScrolled), "{seen:?}");
    assert!(shown_pictures(&app) == pictures);

    // A live fuse on project 0: progress pushes convert nothing.
    assert!(controller.lock().unwrap().start_fuse());
    let mut saw_progress = false;
    let start = std::time::Instant::now();
    while controller.lock().unwrap().settle_job().is_none() {
        push();
        saw_progress |= app
            .global::<Shell>()
            .get_project_cards()
            .row_data(0)
            .unwrap()
            .fusing;
        assert_eq!(overlay_counters().1, before.1, "progress converts nothing");
        assert!(shown_pictures(&app) == pictures);
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "the fuse settles"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(saw_progress, "a push showed the running card");
    common::settle_thumbnails(&mut controller.lock().unwrap());
    push();
    let settled = shown_pictures(&app);
    let thumbnail = u64::from(
        focusforge_gui::overlay::THUMBNAIL_WIDTH * focusforge_gui::overlay::THUMBNAIL_HEIGHT * 4,
    );
    assert_eq!(overlay_counters().1 - before.1, thumbnail);
    assert!(
        settled[0] != pictures[0],
        "the fused card's picture changed"
    );
    assert!(
        settled[1..] == pictures[1..],
        "no other card's picture changed"
    );

    // Closing project 1 drops its card and its cached handle alone.
    let closed = controller.lock().unwrap().project_cards()[1]
        .picture
        .clone()
        .expect("an open project has a picture");
    assert!(
        std::sync::Arc::weak_count(&closed) > 0,
        "the handle is cached"
    );
    controller.lock().unwrap().close_project(1);
    push();
    let remaining = shown_pictures(&app);
    assert_eq!(remaining.len(), 2);
    assert!(remaining[0] == settled[0] && remaining[1] == settled[2]);
    assert_eq!(
        std::sync::Arc::weak_count(&closed),
        0,
        "its handle is released"
    );
}

#[test]
fn a_hidden_overlay_publishes_nothing_until_reopened() {
    use slint::Model;

    if common::ran_in_child("projects_overlay::a_hidden_overlay_publishes_nothing_until_reopened") {
        return;
    }
    let recent_dir = tree("hidden_overlay_recent");
    let project = seal_as_given_project("hidden_overlay_recent_project");
    focusforge_gui::recent::save(
        &recent_dir,
        &[RecentEntry {
            name: "demo".to_string(),
            folder: project.parent().unwrap().to_path_buf(),
            path: project,
            opened_at: 0,
        }],
    )
    .unwrap();
    let (app, controller, _events, _installed) =
        overlay_window("hidden_overlay", Some(&recent_dir));
    let push = || {
        focusforge_gui::bridge::push_projects_overlay(&app, &controller.lock().unwrap());
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    };
    controller.lock().unwrap().toggle_projects_overlay();
    push();
    controller.lock().unwrap().toggle_projects_overlay();
    push();
    assert!(!app.global::<Shell>().get_projects_overlay_open());
    let before = overlay_counters();

    controller.lock().unwrap().select_project(2);
    push();
    assert!(controller.lock().unwrap().start_fuse());
    let start = std::time::Instant::now();
    while controller.lock().unwrap().settle_job().is_none() {
        push();
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "the fuse settles"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    push();
    assert_eq!(
        overlay_counters(),
        before,
        "a hidden overlay publishes nothing"
    );

    controller.lock().unwrap().toggle_projects_overlay();
    push();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let controller = controller.lock().unwrap();
    let expected = controller.project_cards();
    let shown: Vec<_> = app.global::<Shell>().get_project_cards().iter().collect();
    assert_eq!(shown.len(), expected.len());
    for (card, want) in shown.iter().zip(&expected) {
        assert_eq!(card.current, want.current);
        assert_eq!(card.fusing, want.fusing);
        assert_eq!(card.fusing_fraction, want.fusing_fraction);
        assert_eq!(card.meta_text.as_str(), meta_line(want));
    }
    assert!(expected[2].current, "the selection made while hidden shows");
    let recent: Vec<_> = app
        .global::<Shell>()
        .get_recent_rows()
        .iter()
        .map(|r| {
            (
                r.name.to_string(),
                r.folder.to_string(),
                r.date_text.to_string(),
            )
        })
        .collect();
    let want: Vec<_> = controller
        .recent_rows(now)
        .into_iter()
        .map(|r| (r.name, r.folder, english(&r.date_text)))
        .collect();
    assert!(!want.is_empty(), "the seeded project is recent");
    assert_eq!(recent, want);
}

/// Every rail entry is found by its own id as a labelled button; Save
/// follows `projects-save-enabled`, and Recent has one entry per row.
#[test]
fn rail_entries_are_labelled_buttons() {
    use i_slint_backend_testing::{AccessibleRole, ElementQuery};
    use slint::ComponentHandle;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_projects_overlay_open(true);

    let find = |id: &str| {
        ElementQuery::from_root(&app)
            .match_id(format!("FFProjectsRail::{id}"))
            .find_all()
    };
    let only = |id: &str, label: &str| {
        let found = find(id);
        assert_eq!(found.len(), 1, "one {id}");
        assert_eq!(found[0].accessible_role(), Some(AccessibleRole::Button));
        assert_eq!(found[0].accessible_label().as_deref(), Some(label));
        found[0].accessible_enabled()
    };

    app.global::<Shell>().set_projects_save_enabled(false);
    assert_eq!(only("new-project", "New project"), Some(true));
    assert_eq!(only("open-project", "Open project…"), Some(true));
    assert_eq!(only("save-project", "Save project"), Some(false));
    assert_eq!(only("close-project", "Close project"), Some(true));
    assert!(find("recent-row").is_empty(), "no Recent rows, no entries");

    app.global::<Shell>().set_projects_save_enabled(true);
    assert_eq!(only("save-project", "Save project"), Some(true));

    let recent = |name: &str| focusforge_gui::RecentRowView {
        name: name.into(),
        ..Default::default()
    };
    app.global::<Shell>().set_recent_rows(
        std::rc::Rc::new(slint::VecModel::from(vec![recent("alpha"), recent("beta")])).into(),
    );
    let rows = find("recent-row");
    assert_eq!(rows.len(), 2);
    for (row, name) in rows.iter().zip(["alpha", "beta"]) {
        assert_eq!(row.accessible_role(), Some(AccessibleRole::Button));
        assert_eq!(row.accessible_label().as_deref(), Some(name));
        assert_eq!(row.accessible_enabled(), Some(true), "{name}");
    }
}

/// The rail's key caps are composed from key names: English reads `Ctrl N` and
/// so on, and the pseudo-language translates the modifier.
// tier: synthetic; layer: GUI view
#[test]
fn rail_shortcuts_compose_from_key_names() {
    use i_slint_backend_testing::ElementQuery;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_projects_overlay_open(true);

    let caps = || -> Vec<String> {
        [
            "new-project",
            "open-project",
            "save-project",
            "close-project",
        ]
        .iter()
        .map(|id| {
            ElementQuery::from_root(&app)
                .match_id(format!("FFProjectsRail::{id}"))
                .match_descendants()
                .match_id("FFKeyCap::label")
                .find_first()
                .and_then(|cap| cap.accessible_label())
                .unwrap_or_else(|| panic!("no key cap on {id}"))
                .to_string()
        })
        .collect()
    };
    assert_eq!(caps(), ["Ctrl N", "Ctrl O", "Ctrl S", "Ctrl W"]);

    focusforge_gui::window_language::apply(Some("qps"));
    for cap in caps() {
        assert!(!cap.contains("Ctrl"), "{cap}");
    }
    focusforge_gui::window_language::apply(Some("en"));
}

/// With the bridge installed the rail writes its shortcuts as the platform
/// does: Command on a Mac.
#[test]
fn rail_shortcuts_follow_the_platform() {
    use slint::Model as _;

    let caps = |name| -> Vec<String> {
        common::headless(common::controller_with_frames(name, 2))
            .app
            .global::<Shell>()
            .get_project_shortcuts()
            .iter()
            .map(Into::into)
            .collect()
    };
    let want = if common::MAC {
        ["\u{2318}N", "\u{2318}O", "\u{2318}S", "\u{2318}W"]
    } else {
        ["Ctrl N", "Ctrl O", "Ctrl S", "Ctrl W"]
    };
    assert_eq!(caps("rail_caps"), want);

    // A start selects the language before the bridge installs.
    focusforge_gui::window_language::apply(Some("qps"));
    for cap in caps("rail_caps_qps") {
        assert!(!cap.contains("Ctrl"), "{cap}");
    }
    focusforge_gui::window_language::apply(Some("en"));
}

/// The bell stays reachable over the overview: a pointer press, or Tab to it
/// and Return, closes the overview and opens the center with the keyboard
/// inside it, and opening the overview again closes the center without
/// touching the unread count.
#[test]
fn bell_in_projects_opens_the_center_with_focus_inside() {
    use slint::ComponentHandle;
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));

    let mut controller = controller_with_frames("bell_in_projects", 3);
    assert!(controller.start_fuse());
    for _ in 0..2 {
        assert!(
            controller
                .add_frames(&[common::fixture_frame("mantis-64", 0)])
                .is_err(),
            "a running job refuses an add"
        );
    }
    settle_with_thumbnails(&mut controller, Duration::from_secs(60));
    let newest = controller.notifications().last().unwrap().id;
    let controller = Arc::new(Mutex::new(controller));
    let slot = Rc::new(RefCell::new(None));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        slot.clone(),
    );
    focusforge_gui::bridge::push_toast(&app, &controller, &slot);

    let event = |event: WindowEvent| {
        app.window().dispatch_event(event);
        slint::platform::update_timers_and_animations();
    };
    let key = |key: Key| {
        let text: slint::SharedString = key.into();
        event(WindowEvent::KeyPressed { text: text.clone() });
        event(WindowEvent::KeyReleased { text });
    };
    let settle_slide = || {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
        slint::platform::update_timers_and_animations();
    };
    let open_projects = || {
        controller.lock().unwrap().toggle_projects_overlay();
        focusforge_gui::bridge::push_projects_overlay(&app, &controller.lock().unwrap());
        focusforge_gui::bridge::push_toast(&app, &controller, &slot);
        settle_slide();
    };
    let bell_ringed = || {
        i_slint_backend_testing::ElementQuery::from_root(&app)
            .match_id("FFIconButton::ring")
            .find_all()
            .iter()
            .any(|ring| {
                let at = ring.absolute_position();
                (at.x, at.y) == (6.0, 820.0)
            })
    };
    let selection = || controller.lock().unwrap().notification_selection();
    let center_open = || controller.lock().unwrap().notification_center_open();
    let projects_open = || controller.lock().unwrap().projects_overlay_open();

    open_projects();
    assert!(
        app.global::<Shell>().get_projects_overlay_open()
            && !app.global::<Shell>().get_toast_open()
    );
    assert_eq!(
        app.global::<Shell>().get_notifications_unread(),
        2,
        "the badge stays over Projects"
    );

    // Pointer.
    let position = slint::LogicalPosition::new(22.0, 836.0);
    event(WindowEvent::PointerMoved { position });
    event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    settle_slide();
    assert!(!projects_open() && !app.global::<Shell>().get_projects_overlay_open());
    assert!(center_open() && app.global::<Shell>().get_notification_center_open());
    assert_eq!(app.global::<Shell>().get_notifications_unread(), 0);
    key(Key::DownArrow);
    assert_eq!(
        selection(),
        (Some(newest), false),
        "the keys reach the center"
    );

    // Keyboard.
    open_projects();
    assert!(!center_open(), "Projects closes the center");
    assert_eq!(
        app.global::<Shell>().get_notifications_unread(),
        0,
        "and changes no unread state"
    );
    let mut tabs = 0;
    while !bell_ringed() {
        assert!(tabs < 60, "Tab never reached the bell");
        key(Key::Tab);
        tabs += 1;
    }
    key(Key::Return);
    settle_slide();
    assert!(!projects_open() && center_open());
    let before = selection();
    key(Key::DownArrow);
    assert_ne!(selection(), before, "Down moves the center's selection");
}

/// Escape closes the overview opened by its button after the notification
/// center was open: the center must not keep the key.
#[test]
fn escape_closes_the_overview_after_the_center() {
    use i_slint_backend_testing::{AccessibleRole, ElementQuery};
    use slint::ComponentHandle;
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    let controller = Arc::new(Mutex::new(controller_with_frames(
        "projects_escape_center",
        2,
    )));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    let event = |event: WindowEvent| {
        app.window().dispatch_event(event);
        slint::platform::update_timers_and_animations();
        focusforge_gui::bridge::push_projects(&app, &controller);
        focusforge_gui::bridge::push_overlays(&app, &controller);
    };
    let click = |label: &str| {
        let found: Vec<_> = ElementQuery::from_root(&app)
            .match_accessible_role(AccessibleRole::Button)
            .find_all()
            .into_iter()
            .filter(|b| b.accessible_label().as_deref() == Some(label))
            .collect();
        assert_eq!(found.len(), 1, "exactly one button named {label:?}");
        let (pos, size) = (found[0].absolute_position(), found[0].size());
        let position =
            slint::LogicalPosition::new(pos.x + size.width / 2.0, pos.y + size.height / 2.0);
        event(WindowEvent::PointerMoved { position });
        event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
    };

    click("Notifications");
    assert!(app.global::<Shell>().get_notification_center_open());
    click("Projects");
    assert!(controller.lock().unwrap().projects_overlay_open());
    assert!(!app.global::<Shell>().get_notification_center_open());

    let text: slint::SharedString = Key::Escape.into();
    event(WindowEvent::KeyPressed { text: text.clone() });
    event(WindowEvent::KeyReleased { text });
    assert!(
        !controller.lock().unwrap().projects_overlay_open(),
        "Escape closes the overview"
    );
}

// ---------------------------------------------------------------------
// A folder opened as several projects, and what each card says it holds.
// ---------------------------------------------------------------------

/// Opens a copy of the stack-detection scenario `scenario` as `name`.
fn open_scenario(controller: &mut AppController, scenario: &str, name: &str) -> PathBuf {
    let root = common::fixture_copy(&format!("stack-detection/{scenario}"), name);
    common::open_and_settle(controller, std::slice::from_ref(&root));
    root
}

fn open_as_projects(controller: &mut AppController, scenario: &str, name: &str) -> PathBuf {
    let root = open_scenario(controller, scenario, name);
    common::answer_and_settle(controller, OpenAs::NProjects);
    root
}

fn split_sentence(folder: &str, count: usize) -> String {
    format!(
        "{folder} holds {count} stacks, each opened as its own project. \
         Drag a card onto another to merge them."
    )
}

/// The `HH:MM:SS – HH:MM:SS` span of a proposed stack that lasts longer than
/// one second on one date.
fn span_of(stack: &focusforge_core::io::Group) -> String {
    let first = &stack.first_time.as_ref().expect("timed").text;
    let last = &stack.last_time.as_ref().expect("timed").text;
    assert!(first != last && first[..10] == last[..10]);
    format!("{} \u{2013} {}", &first[11..], &last[11..])
}

/// Fuses the active tab and saves it, returning the project file.
fn fuse_and_save(controller: &mut AppController) -> PathBuf {
    controller.set_align_algorithm("dummy-align");
    assert!(controller.start_fuse());
    common::wait_for_settle(controller, Duration::from_secs(120));
    common::save_to_proposed(controller)
}

#[test]
fn n_projects_answer_opens_the_overview_with_a_notice() {
    let mut controller = AppController::new();
    open_scenario(
        &mut controller,
        "om-two-brackets-same-second",
        "split_notice_two",
    );
    let question = controller.pending_question().expect("two stacks ask");
    assert_eq!(question.stack_sizes, [15, 15]);
    let body = focusforge_gui::overlay::grouping_body(&question.stack_sizes, &question.kinds);
    assert_eq!(english(&body[1]), "focus bracket \u{d7}2");
    assert!(!controller.projects_overlay_open());
    assert!(controller.notifications().is_empty());

    common::answer_and_settle(&mut controller, OpenAs::NProjects);

    assert_eq!(controller.project_tabs().len(), 2);
    assert!(controller.projects_overlay_open());
    assert_eq!(controller.unread_notifications(), 1);
    let [record] = controller.notifications() else {
        panic!("one notification: {:?}", controller.notifications());
    };
    assert_eq!(record.kind, Kind::Info);
    assert!(!record.read);
    assert_eq!(
        focusforge_gui::texts::english(&record.title),
        "Opened as 2 projects"
    );
    assert_eq!(
        focusforge_gui::texts::english(&record.message),
        split_sentence("split_notice_two", 2)
    );
}

#[test]
fn split_sentence_clears_on_first_close() {
    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    let shown = |controller: &AppController| {
        focusforge_gui::bridge::push_projects_overlay(&app, controller);
        app.global::<Shell>().get_gallery_notice().to_string()
    };
    let mut controller = AppController::new();
    open_as_projects(
        &mut controller,
        "om-two-brackets-same-second",
        "split_sentence_first",
    );
    let sentence = split_sentence("split_sentence_first", 2);
    assert_eq!(
        controller
            .split_notice()
            .map(focusforge_gui::texts::english),
        Some(sentence.clone())
    );
    assert_eq!(shown(&controller), sentence);

    controller.close_projects_overlay();
    assert_eq!(controller.split_notice(), None);
    controller.toggle_projects_overlay();
    assert_eq!(controller.split_notice(), None);
    assert_eq!(shown(&controller), "");

    open_as_projects(
        &mut controller,
        "om-two-brackets-same-second",
        "split_sentence_second",
    );
    assert_eq!(
        controller
            .split_notice()
            .map(focusforge_gui::texts::english),
        Some(split_sentence("split_sentence_second", 2))
    );
    // The four-square button closes it for good too.
    controller.toggle_projects_overlay();
    assert_eq!(controller.split_notice(), None);
}

#[test]
fn one_project_answer_and_single_stack_keep_the_overview_closed() {
    let quiet = |controller: &AppController, label: &str| {
        assert!(!controller.projects_overlay_open(), "{label}");
        assert_eq!(controller.split_notice(), None, "{label}");
        assert!(controller.notifications().is_empty(), "{label}");
    };

    let mut controller = AppController::new();
    open_scenario(&mut controller, "om-two-brackets-same-second", "quiet_one");
    common::answer_and_settle(&mut controller, OpenAs::OneProject);
    assert_eq!(controller.project_tabs().len(), 1);
    quiet(&controller, "one project");

    let mut controller = AppController::new();
    open_scenario(
        &mut controller,
        "om-two-brackets-same-second",
        "quiet_cancel",
    );
    controller.cancel_question();
    assert!(controller.project_tabs().is_empty());
    quiet(&controller, "cancel");

    let mut controller = AppController::new();
    open_scenario(&mut controller, "om-bracket-missing-shot", "quiet_single");
    assert!(controller.pending_question().is_none());
    assert_eq!(controller.project_tabs().len(), 1);
    quiet(&controller, "single stack");
}

#[test]
fn cards_show_time_span_and_photo_count() {
    let mut controller = AppController::new();
    let root = open_as_projects(&mut controller, "om-two-brackets-same-second", "span_two");
    let proposal = focusforge_core::io::propose(&root).unwrap();
    let cards = controller.project_cards();
    assert_eq!(cards.len(), 2);
    for (card, stack) in cards.iter().zip(&proposal.groups) {
        assert!(
            meta_line(card).starts_with("15 frames"),
            "{}",
            meta_line(card)
        );
        // Both brackets were shot within one second: one time, not a range.
        let first = &stack.first_time.as_ref().expect("timed").text;
        assert_eq!(card.time_span, first[11..]);
    }

    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("span_saved_scratch"));
    let root = open_scenario(&mut controller, "om-bracket-missing-shot", "span_saved");
    let span = span_of(&focusforge_core::io::propose(&root).unwrap().groups[0]);
    assert_eq!(controller.project_cards()[0].time_span, span);
    let target = fuse_and_save(&mut controller);
    let mut reopened = AppController::new();
    common::open_and_settle(&mut reopened, &[target]);
    for (label, controller) in [("saved", &controller), ("reopened", &reopened)] {
        let card = &controller.project_cards()[0];
        assert!(meta_line(card).starts_with("14 frames"), "{label}");
        assert_eq!(card.time_span, span, "{label}");
    }

    let mut controller = AppController::new();
    open_scenario(&mut controller, "no-capture-time", "span_untimed");
    assert!(controller.pending_question().is_none());
    let card = &controller.project_cards()[0];
    assert!(
        meta_line(card).starts_with("6 frames"),
        "{}",
        meta_line(card)
    );
    assert_eq!(card.time_span, "");
}

#[test]
fn cards_show_capture_kind_badge() {
    let mut controller = AppController::new();
    let root = open_as_projects(&mut controller, "om-mixed-day", "badge_mixed");
    let proposal = focusforge_core::io::propose(&root).unwrap();
    let cards = controller.project_cards();
    assert_eq!(cards.len(), 10);
    let badges: Vec<&str> = cards.iter().map(|c| c.badge.as_str()).collect();
    let expected: Vec<String> = proposal.groups.iter().map(|g| g.badge()).collect();
    assert_eq!(badges, expected);
    for word in [
        "burst",
        "Pro Capture",
        "manual",
        "in-camera stacked",
        "singles",
    ] {
        assert!(
            badges.iter().any(|b| b.starts_with(word)),
            "{word}: {badges:?}"
        );
    }
    assert!(
        badges
            .iter()
            .any(|b| b.starts_with("focus bracket ") && b.contains('-')),
        "a focus bracket with its shot range: {badges:?}"
    );
    assert!(cards.iter().all(|c| !c.unsure));
    assert!(!proposal.boundaries.is_empty());
    for card in &cards {
        let text = [
            card.project_name.clone(),
            meta_line(card),
            card.badge.clone(),
            card.time_span.clone(),
            words(&card.headline),
            words(&card.stage),
            words(&card.reason),
            words(&card.action_label),
        ]
        .join("\n");
        for boundary in &proposal.boundaries {
            let reason = boundary.reason.to_string();
            assert!(!text.contains(&reason), "{reason:?} on {text:?}");
        }
    }
    assert!(!controller.any_job_running());

    let mut controller = AppController::new();
    open_scenario(&mut controller, "om-bracket-missing-shot", "badge_unsure");
    let card = &controller.project_cards()[0];
    assert!(card.badge.starts_with("focus bracket"), "{}", card.badge);
    assert!(card.unsure);
}

#[test]
fn changed_frame_set_drops_badge() {
    let single = |name: &str| {
        let mut controller = AppController::new();
        controller.set_scratch_root_for_test(tree(&format!("{name}_scratch")));
        open_scenario(&mut controller, "om-bracket-missing-shot", name);
        let badge = controller.project_cards()[0].badge.clone();
        assert_ne!(badge, "", "{name}");
        (controller, badge)
    };
    let dropped = |controller: &AppController, label: &str| {
        let card = &controller.project_cards()[0];
        assert_eq!(card.badge, "", "{label}");
        assert!(!card.unsure, "{label}");
        assert!(meta_line(card).contains("frames"), "{label}");
        assert_ne!(card.time_span, "", "{label}");
    };

    let (mut controller, badge) = single("frames_reorder");
    controller.move_frame(0, 3);
    controller.toggle_frame_excluded(1);
    let card = &controller.project_cards()[0];
    assert_eq!(card.badge, badge, "reorder and exclude");
    assert!(card.unsure, "reorder and exclude");

    let (mut controller, _) = single("frames_remove");
    controller.remove_frame(0);
    dropped(&controller, "remove");

    let (mut controller, _) = single("frames_add");
    let extra = tree("frames_add_extra");
    copy_frame_from("mantis-64", &extra, "extra.tif", 0);
    common::add_and_settle(&mut controller, &[extra.join("extra.tif")]).unwrap();
    dropped(&controller, "add");

    let mut controller = AppController::new();
    open_scenario(&mut controller, "om-two-brackets-same-second", "frames_one");
    common::answer_and_settle(&mut controller, OpenAs::OneProject);
    dropped(&controller, "one project");

    let (mut controller, badge) = single("frames_reopen");
    let target = fuse_and_save(&mut controller);
    assert_eq!(controller.project_cards()[0].badge, badge, "saved");
    let mut reopened = AppController::new();
    common::open_and_settle(&mut reopened, &[target]);
    dropped(&reopened, "reopened");
}

/// The full scroll of the projects gallery puts its last card row whole inside
/// the viewport: by wheel, by a thumb drag, and again after a resize.
#[test]
fn gallery_scrolls_its_last_row_into_view() {
    use focusforge_gui::ShellEvent;
    use i_slint_backend_testing::ElementQuery;
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::sync::{Arc, Mutex};

    let mut controller = AppController::new();
    open_as_projects(&mut controller, "om-mixed-day", "gallery_last_row");
    let w = common::headless_at(controller, slint::PhysicalSize::new(1200, 760));
    let events: Captured = Arc::new(Mutex::new(Vec::new()));
    w.controller.lock().unwrap().set_sink(Arc::new({
        let events = events.clone();
        move |event| events.lock().unwrap().push(event)
    }));
    let app = &w.app;
    app.global::<Shell>().set_project_loaded(true);
    app.show().unwrap();
    let perform = || {
        loop {
            let drained: Vec<ShellEvent> = events.lock().unwrap().drain(..).collect();
            if drained.is_empty() {
                break;
            }
            for event in &drained {
                match event {
                    ShellEvent::GalleryScrolled => app
                        .global::<Shell>()
                        .set_gallery_scroll_y(w.controller.lock().unwrap().gallery_scroll_y()),
                    ShellEvent::OverlayChanged => focusforge_gui::bridge::push_projects_overlay(
                        app,
                        &w.controller.lock().unwrap(),
                    ),
                    _ => {}
                }
            }
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
        }
    };
    let dispatch = |event: WindowEvent| {
        app.window().dispatch_event(event);
        perform();
    };
    {
        let mut controller = w.controller.lock().unwrap();
        if !controller.projects_overlay_open() {
            controller.toggle_projects_overlay();
        }
    }
    perform();
    focusforge_gui::bridge::push_projects_overlay(app, &w.controller.lock().unwrap());
    perform();

    let find = |id: &str| {
        ElementQuery::from_root(app)
            .match_id(id)
            .find_first()
            .unwrap_or_else(|| panic!("{id} is mounted"))
    };
    // (the viewport's bottom edge, the lowest card's bottom edge)
    let measure = |label: &str| {
        let viewport = find("FFProjectsGallery::viewport");
        let viewport_bottom = viewport.absolute_position().y + viewport.size().height;
        let cards = ElementQuery::from_root(app)
            .match_inherits("FFProjectCard")
            .find_all();
        assert!(!cards.is_empty(), "{label}: cards are mounted");
        let last = cards
            .iter()
            .map(|c| c.absolute_position().y + c.size().height)
            .fold(f32::MIN, f32::max);
        (viewport_bottom, last)
    };
    let assert_last_row_in_view = |label: &str| {
        let (viewport_bottom, last) = measure(label);
        assert!(
            last <= viewport_bottom && viewport_bottom - last <= 2.0,
            "{label}: the last row ends at {last}, the viewport at {viewport_bottom}"
        );
    };
    let wheel = |delta: f32| {
        dispatch(WindowEvent::PointerScrolled {
            position: element_center(&find("FFProjectsGallery::hit-area")),
            delta_x: 0.0,
            delta_y: delta,
        });
    };

    wheel(-100_000.0);
    assert_last_row_in_view("wheel to the end");

    wheel(100_000.0);
    assert_eq!(w.controller.lock().unwrap().gallery_scroll_y(), 0.0);
    // The gallery's bar is the nearest one right of its viewport.
    let hit = find("FFProjectsGallery::hit-area");
    let right = hit.absolute_position().x + hit.size().width;
    let track = ElementQuery::from_root(app)
        .match_id("FFScrollbar::track-area")
        .find_all()
        .into_iter()
        .filter(|t| element_center(t).x > right)
        .min_by(|a, b| element_center(a).x.total_cmp(&element_center(b).x))
        .expect("the gallery scrollbar is mounted");
    let thumb = ElementQuery::from_root(app)
        .match_id("FFScrollbar::thumb")
        .find_all()
        .into_iter()
        .find(|t| (element_center(t).x - element_center(&track).x).abs() < 1.0)
        .expect("the gallery thumb is mounted");
    let grab = element_center(&thumb);
    let end = slint::LogicalPosition::new(
        grab.x,
        track.absolute_position().y + track.size().height + 40.0,
    );
    for event in [
        WindowEvent::PointerMoved { position: grab },
        WindowEvent::PointerPressed {
            position: grab,
            button: PointerEventButton::Left,
        },
        WindowEvent::PointerMoved { position: end },
        WindowEvent::PointerReleased {
            position: end,
            button: PointerEventButton::Left,
        },
    ] {
        dispatch(event);
    }
    assert_last_row_in_view("thumb drag to the end");

    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    perform();
    wheel(100_000.0);
    wheel(-100_000.0);
    assert_last_row_in_view("after a resize to 1440x900");
}

/// The first line of one card laid out alone: the drawn widths of its name,
/// kind chip and pills, and the width reserved for the unsure mark.
struct CardLine {
    name: f32,
    kind: f32,
    pills: f32,
    mark: f32,
}

/// Shows `card` alone on `app` and measures its first line. Every label of the
/// card has to stay inside it.
fn lay_out_card(
    app: &focusforge_gui::AppWindow,
    card: focusforge_gui::ProjectCardView,
) -> CardLine {
    use focusforge_gui::overlay::CARD_HEIGHT;
    use i_slint_backend_testing::ElementQuery;

    let shell = app.global::<Shell>();
    shell.set_project_loaded(true);
    shell.set_projects_overlay_open(true);
    shell.set_gallery_content_height(CARD_HEIGHT);
    let labels: Vec<String> = [&card.project_name, &card.badge_text]
        .into_iter()
        .map(|s| s.to_string())
        .chain(
            card.opened
                .then_some(["Unsaved", "Current"])
                .into_iter()
                .flatten()
                .map(String::from),
        )
        .collect();
    let (unsaved, current, unsure) = (
        card.unsaved && card.opened,
        card.current && card.opened,
        card.badge_unsure,
    );
    shell.set_project_cards(slint::ModelRc::new(slint::VecModel::from(vec![card])));
    app.show().unwrap();

    let cards = ElementQuery::from_root(app)
        .match_inherits("FFProjectCard")
        .find_all();
    assert_eq!(cards.len(), 1);
    let (origin, size) = (cards[0].absolute_position(), cards[0].size());
    for label in labels.iter().filter(|l| !l.is_empty()) {
        let wanted = label.clone();
        let found = ElementQuery::from_root(app)
            .match_predicate(move |e| e.accessible_label().is_some_and(|l| l == wanted.as_str()))
            .find_all();
        for e in found {
            let (at, extent) = (e.absolute_position(), e.size());
            assert!(
                at.x >= origin.x && at.x + extent.width <= origin.x + size.width,
                "{label} leaves the card sideways: {at:?} {extent:?}"
            );
        }
    }
    let width_of = |label: &str| {
        let wanted = label.to_string();
        let found = ElementQuery::from_root(app)
            .match_predicate(move |e| e.accessible_label().is_some_and(|l| l == wanted.as_str()))
            .find_all();
        assert_eq!(found.len(), 1, "{label}");
        found[0].size().width
    };
    let mut badges: Vec<_> = ElementQuery::from_root(app)
        .match_inherits("FFBadge")
        .find_all();
    badges.sort_by(|a, b| a.absolute_position().x.total_cmp(&b.absolute_position().x));
    let chips = ElementQuery::from_root(app)
        .match_inherits("FFChip")
        .find_all();
    let name = width_of(&labels[0]);
    let has_kind = !labels[1].is_empty();
    let kind = if has_kind {
        badges[0].size().width
    } else {
        0.0
    };
    let pill_widths: Vec<f32> = chips
        .iter()
        .map(|c| c.size().width)
        .chain(
            badges
                .iter()
                .skip(has_kind as usize)
                .map(|b| b.size().width),
        )
        .collect();
    assert_eq!(
        pill_widths.len(),
        unsaved as usize + current as usize,
        "pills"
    );
    let pills = pill_widths.iter().sum::<f32>() + 4.0 * pill_widths.len().saturating_sub(1) as f32;
    let mark = if unsure && has_kind { 16.0 } else { 0.0 };
    CardLine {
        name,
        kind,
        pills,
        mark,
    }
}

const CARD_LINE: f32 = 286.0;
const NAME_FLOOR: f32 = 24.0;

/// The whole chip fits beside a one-glyph name, the unsure mark and the pills.
fn chip_fits(natural: f32, line: &CardLine) -> bool {
    let mark = if line.mark > 0.0 {
        line.mark + 8.0
    } else {
        0.0
    };
    natural + mark + line.pills + NAME_FLOOR + 16.0 <= CARD_LINE
}

#[test]
fn card_kind_chip_keeps_its_word_and_the_name_gives_way() {
    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1200, 760));
    let app = &app;
    let long = "a folder name far longer than any card is wide, twice over and more";
    let mut whole = 0;
    let mut cut = 0;
    for kind in [
        "manual",
        "singles",
        "in-camera stacked",
        "focus bracket 1-15",
        "Pro Capture 1-20",
        "focus bracket 101-115",
    ] {
        let card = |name: &str, unsaved: bool, current: bool, unsure: bool| {
            focusforge_gui::ProjectCardView {
                kind: "open".into(),
                opened: unsaved || current,
                unsaved,
                current,
                project_name: name.into(),
                meta_text: "12 frames".into(),
                badge_text: kind.into(),
                badge_unsure: unsure,
                time_span: "2026-05-14".into(),
                ..Default::default()
            }
        };
        let natural = lay_out_card(app, card("P", false, false, false)).kind;
        assert!(natural > 0.0, "{kind}: the reference chip is drawn");
        for name in ["P", long] {
            let alone = {
                let mut c = card(name, false, false, false);
                c.badge_text = "".into();
                lay_out_card(app, c).name
            };
            for bits in 0..8u8 {
                let (unsaved, current, unsure) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
                let case = format!(
                    "{kind} / {name:.4} / unsaved {unsaved} current {current} unsure {unsure}"
                );
                let line = lay_out_card(app, card(name, unsaved, current, unsure));
                if chip_fits(natural, &line) {
                    whole += 1;
                    assert!(
                        (line.kind - natural).abs() < 0.5,
                        "{case}: the chip is {} wide, its word needs {natural}",
                        line.kind
                    );
                    let used = line.name
                        + line.kind
                        + line.mark
                        + line.pills
                        + 16.0
                        + if line.mark > 0.0 { 8.0 } else { 0.0 };
                    // A name wider than the line gives way until the line is full;
                    // a one-letter name is never cut.
                    if name == long {
                        assert!(
                            used >= CARD_LINE - 1.0,
                            "{case}: the name is cut to {}, the line uses {used} of {CARD_LINE}",
                            line.name
                        );
                    } else {
                        assert!(
                            line.name >= alone - 0.5,
                            "{case}: the name is cut to {} of {alone}",
                            line.name
                        );
                    }
                } else {
                    cut += 1;
                    assert!(
                        line.kind > 0.0 && line.kind <= natural + 0.5,
                        "{case}: chip {}",
                        line.kind
                    );
                }
            }
        }
    }
    assert!(
        whole > 0 && cut > 0,
        "both branches are exercised: {whole} whole, {cut} cut"
    );
}

#[test]
fn card_fields_fit_the_card_footprint() {
    use focusforge_gui::overlay::CARD_HEIGHT;
    use i_slint_backend_testing::ElementQuery;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let name = "a folder name far longer than any card is wide, twice over and more";
    let badge = "exposure bracket 1000-9999";
    let count = "1000 frames \u{b7} no checkpoint yet";
    let span = "2026-05-14 23:59:58 \u{2013} 2026-05-15 00:00:03";
    let card = focusforge_gui::ProjectCardView {
        kind: "open".into(),
        opened: true,
        unsaved: true,
        project_name: name.into(),
        meta_text: count.into(),
        badge_text: badge.into(),
        badge_unsure: true,
        time_span: span.into(),
        ..Default::default()
    };
    let shell = app.global::<Shell>();
    shell.set_project_loaded(true);
    shell.set_projects_overlay_open(true);
    shell.set_gallery_content_height(CARD_HEIGHT);
    shell.set_project_cards(slint::ModelRc::new(slint::VecModel::from(vec![card])));
    app.show().unwrap();

    let cards = ElementQuery::from_root(&app)
        .match_inherits("FFProjectCard")
        .find_all();
    assert_eq!(cards.len(), 1);
    let (origin, size) = (cards[0].absolute_position(), cards[0].size());
    assert_eq!(size.height, CARD_HEIGHT);
    let mut tops = Vec::new();
    for label in [name, badge, count, span] {
        let wanted = label.to_string();
        let found = ElementQuery::from_root(&app)
            .match_predicate(move |e| e.accessible_label().is_some_and(|l| l == wanted.as_str()))
            .find_all();
        assert_eq!(found.len(), 1, "{label}");
        let (at, extent) = (found[0].absolute_position(), found[0].size());
        assert!(extent.width > 0.0, "{label} is squeezed away");
        assert!(
            at.x >= origin.x && at.x + extent.width <= origin.x + size.width,
            "{label} leaves the card sideways: {at:?} {extent:?}"
        );
        assert!(
            at.y >= origin.y && at.y + extent.height <= origin.y + size.height,
            "{label} leaves the card downwards: {at:?} {extent:?}"
        );
        tops.push(at.y);
    }
    // Name, count and time span are three lines, in that order.
    assert!(tops[0] < tops[2] && tops[2] < tops[3], "{tops:?}");

    // The kind chip keeps its natural width when a one-glyph name leaves room,
    // and never grows past it.
    let card = |name: &str, unsaved: bool| focusforge_gui::ProjectCardView {
        opened: unsaved,
        unsaved,
        project_name: name.into(),
        badge_text: badge.into(),
        badge_unsure: unsaved,
        ..Default::default()
    };
    let natural = lay_out_card(&app, card("P", false)).kind;
    let line = lay_out_card(&app, card(name, true));
    if chip_fits(natural, &line) {
        assert!(
            (line.kind - natural).abs() < 0.5,
            "{} of {natural}",
            line.kind
        );
    } else {
        assert!(
            line.kind > 0.0 && line.kind <= natural + 0.5,
            "{} of {natural}",
            line.kind
        );
    }
}

/// The card's size is written once in `ShellGeometry`; the grid maths in
/// `overlay.rs` reads the same numbers, so a card never overlaps or leaves a
/// gap its neighbours do not expect.
#[test]
fn project_card_size_matches_the_geometry() {
    use focusforge_gui::overlay::{CARD_HEIGHT, CARD_WIDTH};
    use i_slint_backend_testing::ElementQuery;

    let width = common::geometry_px("project-card-width");
    let height = 2.0
        + common::geometry_px("project-card-picture-height")
        + common::geometry_px("project-card-band-height");
    assert_eq!(CARD_WIDTH, width, "overlay::CARD_WIDTH");
    assert_eq!(CARD_HEIGHT, height, "overlay::CARD_HEIGHT");

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let card = focusforge_gui::ProjectCardView {
        kind: "open".into(),
        opened: true,
        project_name: "card".into(),
        ..Default::default()
    };
    let shell = app.global::<Shell>();
    shell.set_project_loaded(true);
    shell.set_projects_overlay_open(true);
    shell.set_gallery_content_height(CARD_HEIGHT);
    shell.set_project_cards(slint::ModelRc::new(slint::VecModel::from(vec![card])));
    app.show().unwrap();

    let cards = ElementQuery::from_root(&app)
        .match_inherits("FFProjectCard")
        .find_all();
    assert_eq!(cards.len(), 1);
    assert_eq!(
        cards[0].size(),
        slint::LogicalSize::new(CARD_WIDTH, CARD_HEIGHT),
        "the drawn FFProjectCard"
    );
}

// ---------------------------------------------------------------------
// Merging one open project into another.
// ---------------------------------------------------------------------

/// Opens a tab over copies of the `mantis-64` frames `indices`, each with
/// `tag` appended, so two tabs hold the same content only at the same index
/// and tag.
fn open_merge_tab(controller: &mut AppController, name: &str, indices: &[usize], tag: u8) {
    controller.set_scratch_root_for_test(tree(&format!("{name}_scratch")));
    let root = tree(&format!("{name}_frames"));
    for &index in indices {
        add_frame_file(&root, &format!("{name}_{index}.tif"), index, tag);
    }
    assert!(matches!(
        common::open_and_settle(controller, &[root]),
        OpenOutcome::Opened(_)
    ));
    controller.set_align_algorithm("dummy-align");
}

fn add_frame_file(dir: &Path, name: &str, index: usize, tag: u8) -> PathBuf {
    copy_frame_from("mantis-64", dir, name, index);
    let path = dir.join(name);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.push(tag);
    std::fs::write(&path, bytes).unwrap();
    path
}

/// The frame list of tab `index`; selects it.
fn frames_of(controller: &mut AppController, index: usize) -> Vec<PathBuf> {
    controller.select_project(index);
    controller.frame_paths().expect("a project tab")
}

/// What a merge that changes nothing leaves alone: the active tab and every
/// card's name and counts.
fn merge_state(controller: &AppController) -> (Option<usize>, Vec<(String, Vec<Text>)>) {
    let cards = controller.project_cards();
    (
        controller.active_project(),
        cards
            .into_iter()
            .map(|card| (card.project_name, card.meta_text))
            .collect(),
    )
}

fn settle_scan(controller: &mut AppController, scan: Option<std::thread::JoinHandle<()>>) {
    scan.expect("the merge started its import")
        .join()
        .expect("the import worker did not panic");
    controller.settle_import();
}

fn merge_and_settle(controller: &mut AppController, source: usize, onto: usize) {
    controller.request_merge(source, onto);
    assert!(controller.merge_confirmation().is_some());
    let scan = controller.confirm_merge();
    settle_scan(controller, scan);
}

fn fuse_and_stay_stacking(controller: &mut AppController) {
    assert!(controller.start_fuse());
    common::wait_for_settle(controller, Duration::from_secs(120));
    controller.set_mode_for_test(ShellMode::Stacking);
}

fn two_merge_tabs(name: &str) -> AppController {
    let mut controller = AppController::new();
    open_merge_tab(&mut controller, &format!("{name}_a"), &[0, 1], 1);
    open_merge_tab(&mut controller, &format!("{name}_b"), &[2], 2);
    controller
}

#[test]
fn merge_confirmed_adds_frames_and_closes_the_source() {
    for (source, onto) in [(1, 0), (0, 1)] {
        let mut controller = two_merge_tabs(&format!("merge_ok{source}"));
        let source_frames = frames_of(&mut controller, source);
        let mut expected = frames_of(&mut controller, onto);
        expected.extend(source_frames);
        controller.select_project(source);
        controller.toggle_projects_overlay();
        let target_name = controller.project_cards()[onto].project_name.clone();

        merge_and_settle(&mut controller, source, onto);

        assert!(controller.pending_frame_change().is_none());
        assert!(controller.projects_overlay_open(), "{source} into {onto}");
        let cards = controller.project_cards();
        assert_eq!(cards.len(), 1, "{source} into {onto}");
        assert_eq!(cards[0].project_name, target_name);
        assert!(
            meta_line(&cards[0]).starts_with("3 frames"),
            "{}",
            meta_line(&cards[0])
        );
        assert_eq!(controller.active_project(), Some(0));
        assert_eq!(controller.frame_paths().unwrap(), expected);
    }
}

#[test]
fn merge_into_a_one_frame_project_enables_fuse() {
    let mut controller = AppController::new();
    open_merge_tab(&mut controller, "merge_one_a", &[0], 1);
    open_merge_tab(&mut controller, "merge_one_b", &[1], 2);
    controller.select_project(0);
    assert!(!controller.fuse_enabled());

    merge_and_settle(&mut controller, 1, 0);

    assert!(controller.fuse_enabled());
    controller.remove_frame(1);
    assert!(!controller.fuse_enabled(), "back to one frame");
}

#[test]
fn merge_cancelled_at_the_confirmation_changes_nothing() {
    let mut controller = AppController::new();
    open_as_projects(&mut controller, "panasonic-bracket-pair", "merge_asked");
    controller.select_project(1);
    controller.toggle_frame_excluded(0);
    let frames = [frames_of(&mut controller, 0), frames_of(&mut controller, 1)];
    let before = merge_state(&controller);
    let cards = controller.project_cards();
    assert!(!cards[0].time_span.is_empty() && !cards[1].time_span.is_empty());

    controller.request_merge(1, 0);
    assert_eq!(
        controller.merge_confirmation().as_ref().map(worded_merge),
        Some((
            "Merge these projects?".to_string(),
            format!(
                "Merge \"{}\" (9 frames, {}) into \"{}\" (10 frames, {})?",
                cards[1].project_name,
                cards[1].time_span,
                cards[0].project_name,
                cards[0].time_span
            )
        ))
    );
    controller.cancel_merge();

    assert!(controller.merge_confirmation().is_none());
    assert!(
        controller.confirm_merge().is_none(),
        "nothing left to confirm"
    );
    assert_eq!(merge_state(&controller), before);
    assert_eq!(
        [frames_of(&mut controller, 0), frames_of(&mut controller, 1)],
        frames
    );

    // Frames without capture times: counts only.
    let mut controller = two_merge_tabs("merge_untimed");
    let cards = controller.project_cards();
    controller.request_merge(1, 0);
    assert_eq!(
        worded_merge(&controller.merge_confirmation().unwrap()).1,
        format!(
            "Merge \"{}\" (1 frame) into \"{}\" (2 frames)?",
            cards[1].project_name, cards[0].project_name
        )
    );
}

#[test]
fn merge_leaves_excluded_source_frames_behind() {
    let mut controller = AppController::new();
    open_merge_tab(&mut controller, "merge_excl_a", &[0], 1);
    open_merge_tab(&mut controller, "merge_excl_b", &[0, 1, 2], 2);
    let mut expected = frames_of(&mut controller, 0);
    let source = frames_of(&mut controller, 1);
    controller.toggle_frame_excluded(1);
    expected.extend([source[0].clone(), source[2].clone()]);

    merge_and_settle(&mut controller, 1, 0);

    assert_eq!(controller.project_tabs().len(), 1);
    assert_eq!(controller.frame_paths().unwrap(), expected);
    assert!(source[1].is_file());
}

#[test]
fn merge_with_duplicates_asks_the_duplicate_question() {
    let mut controller = AppController::new();
    open_merge_tab(&mut controller, "merge_dup_a", &[0, 1], 1);
    open_merge_tab(&mut controller, "merge_dup_b", &[0, 2], 1);
    let target = frames_of(&mut controller, 0);
    let source = frames_of(&mut controller, 1);
    let asks = |controller: &AppController| {
        controller
            .pending_frame_change()
            .is_some_and(|copy| english(&copy.title) == "Replace 1 existing image?")
    };

    merge_and_settle(&mut controller, 1, 0);
    assert!(asks(&controller));
    controller.cancel_frame_change();
    assert_eq!(controller.frame_paths().unwrap(), target);
    // A later ordinary import, with no tab switch in between, closes nothing.
    let extra = add_frame_file(&tree("merge_dup_extra"), "extra.tif", 2, 3);
    common::add_and_settle(&mut controller, std::slice::from_ref(&extra)).unwrap();
    assert_eq!(controller.project_tabs().len(), 2);
    assert_eq!(frames_of(&mut controller, 1), source);
    controller.select_project(0);

    merge_and_settle(&mut controller, 1, 0);
    assert!(asks(&controller));
    assert!(controller.keep_existing());
    assert_eq!(controller.project_tabs().len(), 1);
    let mut expected = target;
    expected.extend([extra, source[1].clone()]);
    assert_eq!(controller.frame_paths().unwrap(), expected);

    // Every source frame a duplicate: nothing is added, the source closes.
    open_merge_tab(&mut controller, "merge_dup_c", &[1], 1);
    merge_and_settle(&mut controller, 1, 0);
    assert!(asks(&controller));
    assert!(controller.keep_existing());
    assert_eq!(controller.project_tabs().len(), 1);
    assert_eq!(controller.frame_paths().unwrap(), expected);
}

/// The merge question's title and body in English.
fn worded_merge(copy: &MergeCopy) -> (String, String) {
    (english(&copy.title), english(&copy.worded_body(english)))
}

/// A refused merge pops up `message` with an OK button and records no
/// notification; dismisses the popup.
fn assert_refusal_popup(controller: &mut AppController, published: usize, message: &str) {
    assert!(controller.modal_open(), "{message}");
    assert_eq!(
        (
            controller.refusal_title().map(english).as_deref(),
            controller.last_refusal().map(english).as_deref(),
            controller.refusal_action()
        ),
        (
            Some("Cannot merge these projects"),
            Some(message),
            Some(RefusalAction::Acknowledge)
        )
    );
    assert_eq!(controller.notifications().len(), published, "{message}");
    controller.dismiss_refusal();
}

/// Asking to merge card `source` into card `onto` pops up `message`, asks
/// nothing and changes nothing.
fn assert_merge_refused(controller: &mut AppController, source: usize, onto: usize, message: &str) {
    let before = merge_state(controller);
    let published = controller.notifications().len();
    controller.request_merge(source, onto);
    assert!(controller.merge_confirmation().is_none(), "{message}");
    assert_eq!(merge_state(controller), before, "{message}");
    assert_refusal_popup(controller, published, message);
}

fn modified_message(controller: &AppController, index: usize) -> String {
    format!(
        "\"{}\" was already modified. Only fresh stacks can be merged.",
        controller.project_cards()[index].project_name
    )
}

#[test]
fn merge_of_a_modified_project_is_refused() {
    let mut controller = two_merge_tabs("merge_modified");
    controller.select_project(0);
    fuse_and_stay_stacking(&mut controller);
    // The modified project as the dragged one, then as the target; unsaved,
    // then saved, where closing would lose nothing.
    for saved in [false, true] {
        if saved {
            common::save_to_proposed(&mut controller);
        }
        let message = modified_message(&controller, 0);
        for (source, onto) in [(0, 1), (1, 0)] {
            assert_merge_refused(&mut controller, source, onto, &message);
            assert!(controller.pending_close().is_none(), "saved: {saved}");
        }
    }
}

#[test]
fn merge_of_a_project_modified_while_asking_is_refused() {
    let mut controller = two_merge_tabs("merge_late");
    controller.request_merge(1, 0);
    assert!(controller.merge_confirmation().is_some());
    fuse_and_stay_stacking(&mut controller);
    let message = modified_message(&controller, 1);
    let published = controller.notifications().len();

    assert!(controller.confirm_merge().is_none());

    assert!(controller.merge_confirmation().is_none());
    assert!(controller.pending_close().is_none());
    assert_eq!(controller.project_tabs().len(), 2);
    assert_refusal_popup(&mut controller, published, &message);
}

#[test]
fn merge_is_refused_for_frames_that_cannot_join() {
    let mut controller = two_merge_tabs("merge_kinds");
    let raw = tree("merge_kinds_raw");
    std::fs::copy(
        common::workspace_root().join("fixtures/panasonic-lx7-rw2/frame.rw2"),
        raw.join("frame.rw2"),
    )
    .unwrap();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[raw]),
        OpenOutcome::Opened(_)
    ));
    assert_merge_refused(
        &mut controller,
        2,
        0,
        "Cannot mix camera RAW and TIFF in one stack",
    );

    controller.select_project(1);
    controller.toggle_frame_excluded(0);
    assert_merge_refused(&mut controller, 1, 0, "No TIFF, JPEG or RAW images to add");
}

#[test]
fn merge_is_refused_while_a_job_or_a_save_runs() {
    let mut controller = two_merge_tabs("merge_busy");
    controller.select_project(0);
    let hold = std::sync::Arc::new(focusforge_gui::job::AlignHold::default());
    controller.hold_alignment_for_test(std::sync::Arc::clone(&hold));
    assert!(controller.start_fuse());
    for (source, onto) in [(0, 1), (1, 0)] {
        assert_merge_refused(
            &mut controller,
            source,
            onto,
            "Adding images waits for the run to finish",
        );
    }
    hold.open();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    controller.set_mode_for_test(ShellMode::Stacking);

    assert!(controller.start_save_active_project(|proposed| Some(proposed.to_path_buf())));
    assert_merge_refused(
        &mut controller,
        0,
        1,
        "Merging waits for the save to finish",
    );
}

#[test]
fn merge_is_refused_while_something_else_is_under_way() {
    let mut controller = two_merge_tabs("merge_open");
    controller.select_project(0);
    let extra = add_frame_file(&tree("merge_open_extra"), "extra.tif", 0, 1);
    let scan = controller.add_frames(std::slice::from_ref(&extra)).unwrap();
    assert_merge_refused(
        &mut controller,
        1,
        0,
        "Still checking the last images added",
    );
    settle_scan(&mut controller, scan);
    assert!(controller.pending_frame_change().is_some());
    // An open dialog covers the overview, so this refusal says nothing.
    let published = controller.notifications().len();
    controller.request_merge(1, 0);
    assert!(controller.merge_confirmation().is_none());
    assert_eq!(controller.notifications().len(), published);
    controller.cancel_frame_change();
    assert!(!controller.modal_open(), "no popup behind the question");

    controller.set_mode_for_test(ShellMode::Editor);
    assert_merge_refused(&mut controller, 1, 0, "Switch to Stacking to add images");
    // The checks run again when the confirmation is answered.
    controller.set_mode_for_test(ShellMode::Stacking);
    controller.request_merge(1, 0);
    controller.set_mode_for_test(ShellMode::Editor);
    let published = controller.notifications().len();
    assert!(controller.confirm_merge().is_none());
    assert_eq!(controller.project_tabs().len(), 2);
    assert_refusal_popup(
        &mut controller,
        published,
        "Switch to Stacking to add images",
    );
    controller.set_mode_for_test(ShellMode::Stacking);

    open_folder_with_a_skipped_subfolder(&mut controller, "merge_open_skip");
    let not_opened = controller.project_tabs().len();
    assert!(!controller.project_cards()[not_opened].opened);
    assert_merge_refused(
        &mut controller,
        0,
        not_opened,
        "Only open projects can be merged",
    );

    // Onto itself or past the last card: nothing at all.
    let published = controller.notifications().len();
    for onto in [0, not_opened + 1] {
        controller.request_merge(0, onto);
        assert!(controller.merge_confirmation().is_none());
        assert!(!controller.modal_open());
    }
    assert_eq!(controller.notifications().len(), published);
}

#[test]
fn merge_dropped_with_its_scan_leaves_the_source_open() {
    type Disturb = fn(&mut AppController);
    let leaves_stacking: Disturb = |c| c.set_mode_for_test(ShellMode::Editor);
    let switches_away: Disturb = |c| c.select_project(1);
    // A target fused while its scan ran is no fresh stack any more.
    let fuses: Disturb = fuse_and_stay_stacking;
    for (name, disturb) in [
        ("idle", leaves_stacking),
        ("active", switches_away),
        ("fused", fuses),
    ] {
        let mut controller = two_merge_tabs(&format!("merge_drop_{name}"));
        let target = frames_of(&mut controller, 0);
        controller.request_merge(1, 0);
        let scan = controller.confirm_merge();
        disturb(&mut controller);
        settle_scan(&mut controller, scan);
        controller.set_mode_for_test(ShellMode::Stacking);
        assert!(controller.pending_frame_change().is_none(), "{name}");
        assert_eq!(frames_of(&mut controller, 0), target, "{name}");

        let extra = add_frame_file(&tree("merge_drop_extra"), "extra.tif", 0, 3);
        common::add_and_settle(&mut controller, std::slice::from_ref(&extra)).unwrap();
        assert_eq!(controller.project_tabs().len(), 2, "{name}");
    }
}

#[test]
fn merge_drag_targets_only_another_open_card() {
    use focusforge_gui::overlay::{CARD_GAP, CARD_HEIGHT, CARD_WIDTH, card_origin};

    let mut controller = two_merge_tabs("merge_drag");
    open_folder_with_a_skipped_subfolder(&mut controller, "merge_drag_skip");
    assert_eq!(controller.project_tabs().len(), 3);
    assert_eq!(controller.project_cards().len(), 4);

    for columns in [1, 3] {
        controller.set_gallery_width(columns as f32 * (CARD_WIDTH + CARD_GAP) - CARD_GAP);
        let center = |index| {
            let (x, y) = card_origin(index, columns);
            (x + CARD_WIDTH / 2.0, y + CARD_HEIGHT / 2.0)
        };
        let gap = if columns == 1 {
            (CARD_WIDTH / 2.0, CARD_HEIGHT + CARD_GAP / 2.0)
        } else {
            (CARD_WIDTH + CARD_GAP / 2.0, CARD_HEIGHT / 2.0)
        };
        let press = |c: &mut AppController, card, (x, y): (f32, f32)| {
            c.card_drag_pointer(card, PointerKind::Down, x, y)
        };
        let move_to = |c: &mut AppController, (x, y): (f32, f32)| {
            c.card_drag_pointer(0, PointerKind::Move, x, y)
        };
        let release = |c: &mut AppController, (x, y): (f32, f32)| {
            c.card_drag_pointer(0, PointerKind::Up, x, y)
        };

        // Up to 8 px on either axis is still a click.
        let (x, y) = center(0);
        press(&mut controller, 0, (x, y));
        move_to(&mut controller, (x + 8.0, y - 8.0));
        assert_eq!(controller.dragged_card(), None);
        release(&mut controller, (x + 8.0, y - 8.0));
        for strayed in [(x + 9.0, y), (x, y - 9.0)] {
            press(&mut controller, 0, (x, y));
            move_to(&mut controller, strayed);
            assert_eq!(controller.dragged_card(), Some(0));
            assert_eq!(
                controller.card_drag_offset(),
                (strayed.0 - x, strayed.1 - y)
            );
            release(&mut controller, strayed);
        }

        press(&mut controller, 0, center(0));
        for (point, target) in [
            (center(1), Some(1)),
            (gap, None),
            (center(0), None),
            (center(3), None),
            (center(2), Some(2)),
        ] {
            move_to(&mut controller, point);
            assert_eq!(controller.dragged_card(), Some(0), "{columns}: {point:?}");
            assert_eq!(controller.drop_target(), target, "{columns}: {point:?}");
        }

        let published = controller.notifications().len();
        for silent in [gap, center(0)] {
            press(&mut controller, 0, center(0));
            move_to(&mut controller, center(1));
            move_to(&mut controller, silent);
            release(&mut controller, silent);
            assert!(controller.merge_confirmation().is_none());
            assert!(!controller.modal_open());
            assert_eq!(controller.dragged_card(), None);
        }

        press(&mut controller, 0, center(0));
        move_to(&mut controller, center(3));
        release(&mut controller, center(3));
        assert_refusal_popup(
            &mut controller,
            published,
            "Only open projects can be merged",
        );

        press(&mut controller, 3, center(3));
        move_to(&mut controller, center(1));
        assert_eq!(controller.dragged_card(), None, "a not-opened card stays");
        release(&mut controller, center(1));
        assert!(controller.merge_confirmation().is_none());

        press(&mut controller, 0, center(0));
        move_to(&mut controller, center(1));
        release(&mut controller, center(1));
        assert!(controller.merge_confirmation().is_some(), "{columns}");
        controller.cancel_merge();
    }
}

#[test]
fn merge_drag_in_the_window_asks_and_a_return_is_no_click() {
    use slint::platform::{PointerEventButton, WindowEvent};

    let (app, controller, _events, _installed) = overlay_window("merge_window", None);
    {
        let mut controller = controller.lock().unwrap();
        controller.select_project(1);
        controller.toggle_projects_overlay();
    }
    focusforge_gui::bridge::push_projects_overlay(&app, &controller.lock().unwrap());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    let cards: Vec<_> = i_slint_backend_testing::ElementQuery::from_root(&app)
        .match_id("FFProjectCard::card-area")
        .find_all()
        .iter()
        .map(element_center)
        .collect();
    let drag = |through: &[slint::LogicalPosition]| {
        let button = PointerEventButton::Left;
        let send = |event| {
            app.window().dispatch_event(event);
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
        };
        let position = through[0];
        send(WindowEvent::PointerMoved { position });
        send(WindowEvent::PointerPressed { position, button });
        for &position in &through[1..] {
            send(WindowEvent::PointerMoved { position });
        }
        let position = through[through.len() - 1];
        send(WindowEvent::PointerReleased { position, button });
    };

    drag(&[cards[0], cards[1], cards[0]]);
    {
        let controller = controller.lock().unwrap();
        assert!(controller.projects_overlay_open(), "the return switched");
        assert_eq!(controller.active_project(), Some(1));
        assert!(controller.merge_confirmation().is_none());
    }
    drag(&[cards[0], cards[1]]);
    {
        let mut controller = controller.lock().unwrap();
        assert!(controller.merge_confirmation().is_some());
        controller.cancel_merge();
    }
    // The same events without movement are the card's click.
    drag(&[cards[0]]);
    let controller = controller.lock().unwrap();
    assert!(!controller.projects_overlay_open());
    assert_eq!(controller.active_project(), Some(0));
}
