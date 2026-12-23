// SPDX-License-Identifier: GPL-3.0-only
//! The window's bundled languages, selected and read back headlessly.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use focusforge_capture::setup::{JogError, Outcome, Step, StepStatus};
use focusforge_capture::{CaptureError, ErrorKind};
use focusforge_core::params::ParamValue;
use focusforge_gui::export_settings::ExportChoice;
use focusforge_gui::job::ExportFormat;
use focusforge_gui::picker::DialogRequest;
use focusforge_gui::rig::TestRun;
use focusforge_gui::texts::{Text, TextKey, english_phrases, render, render_dialog, render_line};
use focusforge_gui::{
    AppController, AppWindow, CloseGuardCopy, Shell, StorageFolder, bridge, window_language,
};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery, ElementRoot as _};
use slint::{ComponentHandle as _, Model as _, SelectBundledTranslationError};

use crate::common;

/// The language directories of the catalog both windows are built from.
fn catalog_languages() -> Vec<String> {
    let mut languages: Vec<String> = std::fs::read_dir(common::ui_dir().join("../translations"))
        .expect("the catalog directory")
        .map(|entry| entry.expect("a catalog directory entry").path())
        .filter(|path| path.is_dir())
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    languages.sort();
    languages
}

// tier: synthetic; layer: GUI view
#[test]
fn every_catalog_language_selects_and_unknown_codes_are_refused() {
    common::init_window_backend();
    // Selection needs a component on this thread.
    let _app = AppWindow::new().unwrap();

    let mut bundled = window_language::BUNDLED.to_vec();
    bundled.sort_unstable();
    assert_eq!(catalog_languages(), bundled);

    for code in bundled.into_iter().chain(["", "en"]) {
        slint::select_bundled_translation(code).unwrap_or_else(|error| panic!("{code:?}: {error}"));
    }
    for code in ["xx", "pt_BR"] {
        let refused = slint::select_bundled_translation(code);
        assert!(
            matches!(
                refused,
                Err(SelectBundledTranslationError::LanguageNotFound { .. })
            ),
            "{code}: {refused:?}"
        );
    }
}

// tier: synthetic; layer: GUI view
#[test]
fn canary() {
    let headless = common::headless(AppController::new());
    let note = || common::label(&headless.app, "FFDock::no-project-note");

    assert_eq!(note(), "No project open.");
    for (code, text) in [
        ("de", "Kein Projekt geöffnet."),
        ("fr", "Aucun projet ouvert."),
        ("es", "Ningún proyecto abierto."),
        ("it", "Nessun progetto aperto."),
        ("qps", "Ñó pŕóĵéçţ ópéñ. ~~~~ ~"),
        ("en", "No project open."),
    ] {
        window_language::apply(Some(code));
        assert_eq!(note(), text, "{code}");
    }
}

/// The `text-overflow` of the component instance `id`, in logical px.
fn text_overflow(app: &AppWindow, id: &str) -> f32 {
    ElementQuery::from_root(app)
        .match_id(id)
        .find_first()
        .unwrap_or_else(|| panic!("no element matched id {id:?}"))
        .testable_property_value("text-overflow")
        .unwrap_or_else(|| panic!("{id}: no text-overflow"))
        .parse()
        .unwrap_or_else(|error| panic!("{id}: text-overflow is not a number: {error}"))
}

// tier: synthetic; layer: GUI view
#[test]
fn a_button_grows_with_a_label_wider_than_its_minimum() {
    let headless = common::headless_at(AppController::new(), slint::PhysicalSize::new(1200, 760));
    let button = "FFEmptyState::live-stack";
    let width = |headless: &common::Headless| {
        let element = ElementQuery::from_root(&headless.app)
            .match_id(button)
            .find_first()
            .expect("the empty state's live stack button");
        element.size().width
    };

    window_language::apply(Some("en"));
    headless.pump();
    assert_eq!(text_overflow(&headless.app, button), 0.0, "English label");
    let english = width(&headless);

    window_language::apply(Some("qps"));
    headless.pump();
    assert_eq!(
        text_overflow(&headless.app, button),
        0.0,
        "pseudo-language label"
    );
    assert!(
        width(&headless) > english,
        "the button is wider than its minimum"
    );
}

/// The widest `text-overflow` among the drawn elements of type `kind`, in
/// logical px.
fn widest_overflow(app: &AppWindow, kind: &str) -> f32 {
    let found = ElementQuery::from_root(app)
        .match_descendants()
        .match_inherits(kind)
        .find_all();
    assert!(!found.is_empty(), "no {kind} is drawn");
    found
        .iter()
        .map(|element| {
            element
                .testable_property_value("text-overflow")
                .unwrap_or_else(|| panic!("{kind} has no text-overflow"))
                .parse::<f32>()
                .unwrap_or_else(|error| panic!("{kind}: text-overflow is not a number: {error}"))
        })
        .fold(0.0, f32::max)
}

/// A control the walk measures, set up with one text and, for a control whose
/// room is fixed by the window, the width that is too narrow for it.
struct Measured {
    name: &'static str,
    kind: &'static str,
    fill: fn(&Shell, &str),
    fits: &'static str,
    narrow: Option<u32>,
}

fn card_with(shell: &Shell, card: focusforge_gui::ProjectCardView) {
    shell.set_project_loaded(true);
    shell.set_projects_overlay_open(true);
    shell.set_gallery_content_height(focusforge_gui::overlay::CARD_HEIGHT);
    shell.set_project_cards(slint::ModelRc::new(slint::VecModel::from(vec![card])));
}

fn not_opened_card(headline: &str, stage: &str, reason: &str) -> focusforge_gui::ProjectCardView {
    focusforge_gui::ProjectCardView {
        kind: "failed".into(),
        project_name: "P".into(),
        headline: headline.into(),
        stage: stage.into(),
        reason: reason.into(),
        ..Default::default()
    }
}

// tier: synthetic; layer: GUI view
#[test]
fn a_text_too_long_for_its_control_is_reported() {
    use focusforge_gui::{LiveSettings, ProjectCardView, RecentRowView, RunSummaryRow};

    let measured = [
        Measured {
            name: "status line",
            kind: "FFStatusText",
            fill: |shell, text| {
                shell.set_settings_open(true);
                shell.set_settings_section("about".into());
                shell.set_update_controls(focusforge_gui::UpdateControlsState {
                    status: text.into(),
                    ..Default::default()
                });
            },
            fits: "Up to date",
            narrow: None,
        },
        Measured {
            name: "badge",
            kind: "FFBadge",
            fill: |shell, text| {
                card_with(
                    shell,
                    ProjectCardView {
                        kind: "open".into(),
                        opened: true,
                        project_name: "P".into(),
                        badge_text: text.into(),
                        ..Default::default()
                    },
                )
            },
            fits: "manual",
            narrow: None,
        },
        Measured {
            name: "pane label",
            kind: "FFPaneLabel",
            fill: |shell, text| {
                shell.set_project_loaded(true);
                shell.set_frame_label(text.into());
            },
            fits: "IMG_9800.tif",
            narrow: None,
        },
        Measured {
            name: "overlay note",
            kind: "FFOverlayFrame",
            fill: |shell, _| shell.set_projects_overlay_open(true),
            fits: "",
            narrow: Some(160),
        },
        Measured {
            name: "recent date",
            kind: "FFRecentRow",
            fill: |shell, text| {
                shell.set_projects_overlay_open(true);
                shell.set_recent_rows(slint::ModelRc::new(slint::VecModel::from(vec![
                    RecentRowView {
                        name: "alpha".into(),
                        date_text: text.into(),
                        ..Default::default()
                    },
                ])));
            },
            fits: "Today",
            narrow: None,
        },
        Measured {
            name: "palette empty line",
            kind: "FFSearchPalette",
            fill: |shell, text| {
                shell.set_mode("editor".into());
                shell.set_function_search_available(true);
                shell.set_function_search_open(true);
                shell.set_function_search_empty_text(text.into());
            },
            fits: "No match",
            narrow: None,
        },
        Measured {
            name: "palette footer",
            kind: "FFSearchPalette",
            fill: |shell, text| {
                shell.set_mode("editor".into());
                shell.set_function_search_available(true);
                shell.set_function_search_open(true);
                shell.set_function_search_footer_text(text.into());
            },
            fits: "3 functions",
            narrow: None,
        },
        Measured {
            name: "card headline",
            kind: "CardText",
            fill: |shell, text| card_with(shell, not_opened_card(text, "Stage", "Reason")),
            fits: "Failed",
            narrow: None,
        },
        Measured {
            name: "card stage",
            kind: "CardText",
            fill: |shell, text| card_with(shell, not_opened_card("Failed", text, "Reason")),
            fits: "Fusing",
            narrow: None,
        },
        Measured {
            name: "card reason",
            kind: "CardText",
            fill: |shell, text| card_with(shell, not_opened_card("Failed", "Stage", text)),
            fits: "A short reason.",
            narrow: None,
        },
        Measured {
            name: "run card value",
            kind: "BodyText",
            fill: |shell, text| {
                shell.set_live_stack_selected(true);
                shell.set_show_empty_state(false);
                shell.set_dock_tab("images".into());
                shell.set_live_next_run_shown(true);
                shell.set_live_settings(LiveSettings {
                    summary: slint::ModelRc::new(slint::VecModel::from(vec![RunSummaryRow {
                        label: "Frames".into(),
                        value: text.into(),
                        tail: "".into(),
                    }])),
                    ..Default::default()
                });
            },
            fits: "3 \u{d7} 1284",
            narrow: None,
        },
    ];

    common::init_window_backend();
    window_language::apply(Some("en"));
    let long = "a text far wider than any room the control gives it ".repeat(6);
    for control in &measured {
        let headless =
            common::headless_at(AppController::new(), slint::PhysicalSize::new(1440, 900));
        let shell = headless.app.global::<Shell>();
        let over = |text: &str, width: u32| {
            headless
                .app
                .window()
                .set_size(slint::PhysicalSize::new(width, 900));
            headless.pump();
            (control.fill)(&shell, text);
            headless.app.show().unwrap();
            common::settle_slide();
            widest_overflow(&headless.app, control.kind)
        };
        assert_eq!(
            over(control.fits, 1440),
            0.0,
            "{}: its own text",
            control.name
        );
        let (text, width) = match control.narrow {
            Some(width) => (control.fits, width),
            None => (long.as_str(), 1440),
        };
        assert!(
            over(text, width) > 0.0,
            "{}: a text too long for it is not reported",
            control.name
        );
    }
}

// tier: synthetic; layer: GUI view
#[test]
fn a_run_card_list_is_as_tall_as_its_rows_up_to_the_shown_rows() {
    use focusforge_gui::LiveRunCard;

    const ROW: f32 = 20.0;
    const SHOWN: usize = 6;
    let wrapping =
        "a position line far wider than the card, which has to wrap onto more lines ".repeat(3);
    let cases: [(&str, Vec<String>); 3] = [
        ("fewer rows than shown", vec!["3 positions".into(); 3]),
        ("a wrapped row", vec!["3 positions".into(), wrapping]),
        ("more rows than shown", vec!["3 positions".into(); 10]),
    ];

    common::init_window_backend();
    window_language::apply(Some("en"));
    for (name, rows) in cases {
        let headless =
            common::headless_at(AppController::new(), slint::PhysicalSize::new(1440, 900));
        let shell = headless.app.global::<Shell>();
        shell.set_live_stack_selected(true);
        shell.set_show_empty_state(false);
        shell.set_live_run_card(LiveRunCard {
            heading: "Run".into(),
            positions: slint::ModelRc::new(slint::VecModel::from(
                rows.iter()
                    .map(|row| row.into())
                    .collect::<Vec<slint::SharedString>>(),
            )),
            ..Default::default()
        });
        headless.app.show().unwrap();
        common::settle_slide();
        let size = |id: &str| {
            ElementQuery::from_root(&headless.app)
                .match_id(id)
                .find_first()
                .unwrap_or_else(|| panic!("{name}: no element {id:?}"))
                .size()
        };
        let (list, content) = (
            size("RowScroller::scroller").height,
            size("RowScroller::rows").height,
        );
        match name {
            "fewer rows than shown" => {
                assert_eq!((list, content), (3.0 * ROW, 3.0 * ROW), "{name}")
            }
            "a wrapped row" => {
                assert!(content > 2.0 * ROW, "{name}: {content}");
                assert_eq!(list, content.min(SHOWN as f32 * ROW), "{name}: {list}");
            }
            _ => {
                assert_eq!(list, SHOWN as f32 * ROW, "{name}: capped");
                assert_eq!(content, 10.0 * ROW, "{name}: scrolls to the last row");
            }
        }
    }
}

/// The directories a walk's windows are built over; `name` is in every frame
/// folder's name, so tests running side by side never share one.
fn temp_dirs(name: &'static str) -> Dirs {
    Dirs {
        name,
        config: tempfile::tempdir().unwrap(),
        live: tempfile::tempdir().unwrap(),
        rigs: tempfile::tempdir().unwrap(),
    }
}

/// The state called `name`.
fn state_named(name: &str) -> State {
    states()
        .into_iter()
        .find(|state| state.name == name)
        .unwrap_or_else(|| panic!("no state {name:?}"))
}

/// The window of the state `name` in language `code` the instant the state
/// opens at `size`: nothing has been updated since.
fn opening(code: &'static str, name: &str, size: (u32, u32), dirs: &Dirs) -> common::Headless {
    common::init_window_backend();
    window_language::apply(Some(code));
    let state = state_named(name);
    let window = build(state.window, code, dirs);
    window
        .app
        .window()
        .set_size(slint::PhysicalSize::new(size.0, size.1));
    window.pump();
    close_everything(&window);
    (state.open)(&window);
    window
}

/// [`opening`] with the slide of an overlay settled.
fn opened(code: &'static str, name: &str, size: (u32, u32), dirs: &Dirs) -> common::Headless {
    let window = opening(code, name, size, dirs);
    common::settle_slide();
    window
}

/// `FFRowLabel` wraps inside its `wrap-width` and its row grows with it.
// tier: synthetic; layer: GUI view
#[test]
fn a_long_row_label_takes_a_second_line_and_its_row_grows() {
    let dirs = temp_dirs("row-label-wrap");
    let first_row = |code: &'static str| {
        let window = opened(code, "grbl rail", (1200, 760), &dirs);
        let row = find(&window.app, "FieldRow").expect("the rig sheet's first field row");
        let label = row
            .query_descendants()
            .match_descendants()
            .match_type_name("FFRowLabel")
            .find_first()
            .expect("the row's label");
        let overflow: f32 = label
            .testable_property_value("text-overflow")
            .expect("a text-overflow")
            .parse()
            .expect("a number");
        (row.size().height, label.size().height, overflow)
    };

    let (english_row, english_label, english_overflow) = first_row("en");
    let (row, label, overflow) = first_row("qps");
    assert_eq!(english_overflow, 0.0, "English label");
    assert_eq!(overflow, 0.0, "pseudo-language label");
    assert!(
        label > english_label,
        "the label takes a second line: {label} against {english_label}"
    );
    assert!(
        row > english_row,
        "the row grows with its label: {row} against {english_row}"
    );
}

/// The re-shoot row's caption gets the room its stepper leaves and wraps in it.
// tier: synthetic; layer: GUI view
#[test]
fn the_reshoot_caption_wraps_beside_its_stepper() {
    let dirs = temp_dirs("reshoot-caption");
    let caption = |code: &'static str, text: &str| {
        let window = opened(code, "live settings", (1440, 900), &dirs);
        ElementQuery::from_root(&window.app)
            .match_descendants()
            .match_id("FFRowLabel::name-text")
            .find_all()
            .into_iter()
            .find(|label| label.accessible_label().as_deref() == Some(text))
            .unwrap_or_else(|| panic!("no caption {text:?}"))
            .size()
            .height
    };
    let one_line = caption("en", "Re-shoot passes");
    let german = caption("de", "Durchgänge zum Nachfotografieren");
    assert!(
        german > one_line + 5.0,
        "the caption takes a second line: {german} against {one_line}"
    );
}

/// A toast's and a notification row's title wrap inside the card, which grows
/// by what the title takes; the component reports a shortened context.
// tier: synthetic; layer: GUI view
#[test]
fn a_long_title_wraps_in_a_toast_and_a_notification_row() {
    let headless = common::headless_at(AppController::new(), slint::PhysicalSize::new(1200, 760));
    window_language::apply(Some("en"));
    headless.pump();
    let app = &headless.app;
    let shell = app.global::<Shell>();
    let overflow = |element: &ElementHandle| -> f32 {
        element
            .testable_property_value("text-overflow")
            .expect("a text-overflow")
            .parse()
            .expect("a number")
    };
    let short = "Heads up";
    let two_lines = "Two images were left out because they could not be read";
    let many_lines = "A title that goes on and on and on. ".repeat(8);

    shell.set_toast_open(true);
    common::settle_slide();
    let toast = |title: &str| {
        shell.set_toast_title(title.into());
        let card = find(app, "FFToast").expect("the toast is drawn");
        let height = find(app, "FFToast::title-text")
            .expect("the toast's title")
            .size()
            .height;
        (height, card.size().height, overflow(&card))
    };
    let (one_line, closed, fits) = toast(short);
    assert_eq!(fits, 0.0, "a one-line title");
    assert_eq!(closed, 60.0, "a one-line title keeps the toast's height");
    for title in [two_lines, &many_lines] {
        let (height, card, fits) = toast(title);
        assert_eq!(fits, 0.0, "a wrapped title fits the card");
        assert!(
            height > one_line + 5.0,
            "the title takes a second line: {height} against {one_line}"
        );
        assert_eq!(card - closed, height - one_line, "the toast grows");
    }
    shell.set_toast_context(many_lines.as_str().into());
    let (_, _, fits) = toast(short);
    assert!(fits > 0.0, "a shortened context is reported");

    shell.set_toast_open(false);
    shell.set_notification_center_open(true);
    let rows = |title: &str, context: &str| {
        let row = focusforge_gui::NotificationRowView {
            id: 1,
            kind: "info".into(),
            title: title.into(),
            context: context.into(),
            message: "".into(),
            action: "".into(),
            ..Default::default()
        };
        shell.set_notification_rows(std::rc::Rc::new(slint::VecModel::from(vec![row])).into());
        common::settle_slide();
        let row = find(app, "FFNotificationRow").expect("the row is drawn");
        let height = find(app, "FFNotificationRow::title-text")
            .expect("the row's title")
            .size()
            .height;
        (height, row.size().height, overflow(&row))
    };
    let (one_line, closed, fits) = rows(short, "Project");
    assert_eq!(fits, 0.0, "a one-line title");
    assert_eq!(
        closed, 52.0,
        "a one-line title keeps the closed row's height"
    );
    let long = format!("{two_lines}, so the run goes on without them");
    let (height, row, fits) = rows(&long, "Project");
    assert_eq!(fits, 0.0, "a wrapped title fits its row");
    assert!(
        height > one_line + 5.0,
        "the title takes a second line: {height} against {one_line}"
    );
    assert_eq!(row - closed, height - one_line, "the closed row grows");
    let (_, _, fits) = rows(short, &many_lines);
    assert!(fits > 0.0, "a shortened context is reported");
}

/// The export dialog's controls start past its widest label, in the same
/// column for every format.
// tier: synthetic; layer: GUI view
#[test]
fn the_export_controls_start_past_the_widest_label() {
    let dirs = temp_dirs("export-label-column");
    // Each control's offset from the form's left edge, for each format.
    let columns = |code: &'static str| -> Vec<Vec<f32>> {
        ["export png", "export jpeg"]
            .map(|name| {
                let window = opened(code, name, (1440, 900), &dirs);
                let dialog = find(&window.app, "FFExportDialog").expect("the dialog");
                let form = find(&window.app, "FFExportDialog::export-form").expect("the form");
                let controls = |type_name: &str| {
                    dialog
                        .query_descendants()
                        .match_descendants()
                        .match_type_name(type_name)
                        .find_all()
                };
                let format = controls("FFSegmented")
                    .into_iter()
                    .next()
                    .expect("the format switch");
                let labels = controls("FFRowText");
                assert!(
                    labels.iter().all(|label| label
                        .testable_property_value("text-overflow")
                        .as_deref()
                        == Some("0")),
                    "{code} {name}: a label is cut"
                );
                let mut column: Vec<f32> = ["FFSegmented", "FFMenu", "FFSlider"]
                    .iter()
                    .flat_map(|type_name| controls(type_name))
                    .map(|control| control.absolute_position().x - form.absolute_position().x)
                    .collect();
                column.push(format.absolute_position().x - form.absolute_position().x);
                column
            })
            .to_vec()
    };
    let same = |column: &[f32]| column.iter().all(|x| (x - column[0]).abs() < TOLERANCE);

    let english = columns("en");
    assert!(
        english
            .iter()
            .all(|column| same(column) && column[0] == 128.0),
        "English controls at 128 px: {english:?}"
    );
    let pseudo = columns("qps");
    let past = pseudo[0][0];
    assert!(past > 128.0, "the pseudo-language column is wider: {past}");
    assert!(
        pseudo
            .iter()
            .flatten()
            .all(|x| (x - past).abs() < TOLERANCE),
        "one column for every control and format: {pseudo:?}"
    );
}

/// A switch's thumb and its chosen segment as `(x, width)` from the switch's
/// left edge. A query repeats the whole list of segments three times (Normal,
/// Lighten, Darken, Detail, Normal, ...), which is why the first `count`
/// matches are distinct.
fn thumb_and_chosen(switch: &ElementHandle, count: usize) -> [(f32, f32); 2] {
    let from_edge = |element: &ElementHandle| {
        (
            element.absolute_position().x - switch.absolute_position().x,
            element.size().width,
        )
    };
    let segments = switch
        .query_descendants()
        .match_descendants()
        .match_id("FFSegmented::segment")
        .find_all();
    let chosen = segments[..count]
        .iter()
        .find(|segment| segment.accessible_checked() == Some(true))
        .expect("a chosen segment");
    let thumb = switch
        .query_descendants()
        .match_descendants()
        .match_type_name("Rectangle")
        .find_first()
        .expect("the thumb");
    [from_edge(&thumb), from_edge(chosen)]
}

fn lies_on([thumb, chosen]: [(f32, f32); 2]) -> bool {
    (thumb.0 - chosen.0).abs() < TOLERANCE && (thumb.1 - chosen.1).abs() < TOLERANCE
}

/// The first `FFSegmented` under the element named `holder`.
fn first_switch(app: &AppWindow, holder: &str) -> ElementHandle {
    find(app, holder)
        .unwrap_or_else(|| panic!("no {holder}"))
        .query_descendants()
        .match_descendants()
        .match_type_name("FFSegmented")
        .find_first()
        .expect("a switch")
}

/// Advances the mocked clock by `ms` and runs what is due.
fn advance(ms: u64) {
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(ms));
    slint::platform::update_timers_and_animations();
}

/// A switch whose selection just moved, its thumb standing at `from`: read
/// right after, the thumb is not yet on the chosen segment; 60 ms on it lies
/// between `from` and that segment; after the slide it lies on it.
/// `tick_first` runs the pending change handlers before the segments are first
/// read, as an event loop does between a push and a draw.
fn assert_slides(
    what: &str,
    switch: &dyn Fn() -> ElementHandle,
    count: usize,
    from: f32,
    tick_first: bool,
) {
    if tick_first {
        advance(0);
    }
    let at = thumb_and_chosen(&switch(), count);
    assert!(
        !lies_on(at),
        "{what}: the thumb is already on the chosen segment: {at:?}"
    );
    advance(60);
    let [thumb, chosen] = thumb_and_chosen(&switch(), count);
    let (low, high) = (from.min(chosen.0), from.max(chosen.0));
    assert!(
        thumb.0 > low + TOLERANCE && thumb.0 < high - TOLERANCE,
        "{what}: 60 ms on, the thumb at {} is not between {from} and {}",
        thumb.0,
        chosen.0
    );
    common::settle_slide();
    let at = thumb_and_chosen(&switch(), count);
    assert!(
        lies_on(at),
        "{what}: the thumb is not on the chosen segment after the slide: {at:?}"
    );
}

/// A switch rebuilt around the same selection keeps its thumb on the chosen
/// segment once the change handlers have run, and 60 ms on. The first read
/// makes the segments, the change handlers that follow place them.
fn assert_stays(what: &str, switch: &dyn Fn() -> ElementHandle, count: usize) {
    thumb_and_chosen(&switch(), count);
    advance(0);
    let at = thumb_and_chosen(&switch(), count);
    assert!(
        lies_on(at),
        "{what}: the thumb is off the chosen segment: {at:?}"
    );
    advance(60);
    let at = thumb_and_chosen(&switch(), count);
    assert!(lies_on(at), "{what}: the thumb moved: {at:?}");
}

/// A switch opens with its thumb on the chosen segment, so only a change of
/// the selection moves it.
// tier: synthetic; layer: GUI view
#[test]
fn a_switch_opens_with_its_thumb_on_its_chosen_segment() {
    let dirs = temp_dirs("switch-thumb-opens");
    for code in ["en", "qps"] {
        for state in ["export png", "export jpeg"] {
            let window = opening(code, state, (1440, 900), &dirs);
            let on_chosen = |when: &str| {
                let at = thumb_and_chosen(&first_switch(&window.app, "FFExportDialog"), 4);
                assert!(
                    lies_on(at),
                    "{code} {state}: thumb and chosen segment are {at:?} {when}"
                );
            };
            on_chosen("when the dialog opens");
            window.pump();
            on_chosen("after the first update");
            common::settle_slide();
            on_chosen("after the slide settles");
        }
    }
}

/// The export format switch keeps its segments when the format changes: its
/// thumb slides to the newly chosen format.
// tier: synthetic; layer: GUI view
#[test]
fn the_export_format_thumb_slides_to_a_newly_chosen_format() {
    let dirs = temp_dirs("export-format-thumb");
    for code in ["en", "qps"] {
        let window = opened(code, "export png", (1440, 900), &dirs);
        let format = || first_switch(&window.app, "FFExportDialog");
        for to in [ExportFormat::Jpeg, ExportFormat::Tiff, ExportFormat::Png] {
            let from = thumb_and_chosen(&format(), 4)[0].0;
            export_rows(&window, to);
            assert_slides(&format!("{code} {}", to.id()), &format, 4, from, true);
        }
    }
}

/// `FFSegmented`'s cells are as wide as their labels need and the thumb lies
/// on the chosen one, also after another mode is chosen.
// tier: synthetic; layer: GUI view
#[test]
fn brush_mode_segments_fit_their_labels_and_the_thumb_follows_the_chosen_one() {
    let dirs = temp_dirs("brush-mode-segments");
    let cells = |code: &'static str| {
        let window = opened(code, "brush flyout", (1440, 900), &dirs);
        let modes = || first_switch(&window.app, "FFFunctionFlyout");
        let overflow: f32 = modes()
            .testable_property_value("text-overflow")
            .expect("a text-overflow")
            .parse()
            .expect("a number");
        // The first four matches are the four modes.
        let segments: Vec<ElementHandle> = modes()
            .query_descendants()
            .match_descendants()
            .match_id("FFSegmented::segment")
            .find_all();
        let widths: Vec<f32> = segments[..4]
            .iter()
            .map(|segment| segment.size().width)
            .collect();
        let on_chosen = lies_on(thumb_and_chosen(&modes(), 4));

        // Another mode is chosen: the thumb slides to it, whether the change
        // handlers run before the new segments are first read or after.
        let mut last = None;
        for (pick, tick_first) in [(3, false), (1, true)] {
            let from = thumb_and_chosen(&modes(), 4)[0].0;
            let segments = modes()
                .query_descendants()
                .match_descendants()
                .match_id("FFSegmented::segment")
                .find_all();
            last = segments[pick].accessible_label();
            window.click(&segments[pick]);
            bridge::push_editor_toolbar(&window.app, &window.controller.lock().unwrap());
            assert_slides(
                &format!("{code} brush mode {pick}"),
                &modes,
                4,
                from,
                tick_first,
            );
        }
        // The labels change with the language, the selection does not: the
        // thumb stays on the chosen mode in the other language and back.
        for other in [if code == "en" { "qps" } else { "en" }, code] {
            window_language::apply(Some(other));
            bridge::push_editor_toolbar(&window.app, &window.controller.lock().unwrap());
            assert_stays(&format!("{code} brush in {other}"), &modes, 4);
        }
        let segments = modes()
            .query_descendants()
            .match_descendants()
            .match_id("FFSegmented::segment")
            .find_all();
        let chosen = segments[..4]
            .iter()
            .find(|segment| segment.accessible_checked() == Some(true))
            .map(|segment| segment.accessible_label());
        let moved = chosen == Some(last) && lies_on(thumb_and_chosen(&modes(), 4));

        // The flyout opens again on that mode: the first update, which gives
        // unequal cells their places, leaves the thumb on it without a slide.
        close_everything(&window);
        {
            let mut controller = window.controller.lock().unwrap();
            controller.toggle_function_flyout(focusforge_gui::function_registry::FunctionId::BRUSH);
            bridge::push_editor_toolbar(&window.app, &controller);
        }
        window.pump();
        assert_stays(&format!("{code} brush reopened"), &modes, 4);
        (overflow, widths, on_chosen, moved)
    };

    let (overflow, widths, on_chosen, moved) = cells("en");
    assert_eq!(overflow, 0.0, "English labels");
    assert!(on_chosen, "the English thumb lies on the chosen mode");
    assert!(moved, "the English thumb follows a newly chosen mode");
    assert!(
        widths.iter().all(|w| (w - widths[0]).abs() < TOLERANCE),
        "English cells are equally wide: {widths:?}"
    );
    let (overflow, widths, on_chosen, moved) = cells("qps");
    assert_eq!(overflow, 0.0, "pseudo-language labels");
    assert!(
        on_chosen,
        "the pseudo-language thumb lies on the chosen mode"
    );
    assert!(
        moved,
        "the pseudo-language thumb follows a newly chosen mode"
    );
    assert!(
        widths.iter().any(|w| (w - widths[0]).abs() > TOLERANCE),
        "a longer label takes a wider cell: {widths:?}"
    );
}

/// The window sizes every state is walked at: the default and the minimum.
const WALK_SIZES: [(u32, u32); 2] = [(1440, 900), (1200, 760)];

/// A text box of an image row taller than this is its preview status line.
const TALL_BOX: f32 = 100.0;

/// A text counts as inside, or two texts as meeting across, past this many px.
const TOLERANCE: f32 = 0.5;

/// An element's rectangle in window coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl Area {
    fn of(element: &ElementHandle) -> Self {
        let (at, size) = (element.absolute_position(), element.size());
        Self {
            left: at.x,
            top: at.y,
            right: at.x + size.width,
            bottom: at.y + size.height,
        }
    }

    fn holds(&self, inner: &Area) -> bool {
        inner.left >= self.left - TOLERANCE
            && inner.top >= self.top - TOLERANCE
            && inner.right <= self.right + TOLERANCE
            && inner.bottom <= self.bottom + TOLERANCE
    }

    /// Whether the boxes cover each other across by more than the tolerance
    /// and down by more than a quarter of the smaller height: a text box is
    /// taller than its glyphs, so boxes of neighbouring lines meet by their
    /// line gap.
    fn meets(&self, other: &Area) -> bool {
        let across = self.right.min(other.right) - self.left.max(other.left);
        let down = self.bottom.min(other.bottom) - self.top.max(other.top);
        let height = (self.bottom - self.top).min(other.bottom - other.top);
        across > TOLERANCE && down > TOLERANCE.max(height / 4.0)
    }
}

fn has_text_overflow(element: &ElementHandle) -> bool {
    element.testable_property_value("text-overflow").is_some()
}

/// Every text of `root` that is cut, shortened, outside the window or on top
/// of another, one line each. A component that measures its own text reports
/// it through `text-overflow`, read on every instance found by that property;
/// the rest is geometry.
fn clip_failures(
    window: &slint::Window,
    root: &ElementHandle,
    language: &str,
    size: (u32, u32),
    state: &str,
) -> Vec<String> {
    let at = format!("{language} {}x{} {state}", size.0, size.1);
    let mut failures = std::collections::BTreeSet::new();
    let window = Area {
        left: 0.0,
        top: 0.0,
        right: size.0 as f32 / window.scale_factor(),
        bottom: size.1 as f32 / window.scale_factor(),
    };
    // A component's own label is empty when its text sits in a child.
    let label = |element: &ElementHandle| {
        let own = element.accessible_label().unwrap_or_default();
        if !own.is_empty() {
            return own.to_string();
        }
        element
            .query_descendants()
            .match_descendants()
            .match_accessible_role(AccessibleRole::Text)
            .find_all()
            .iter()
            .find_map(|text| text.accessible_label().filter(|label| !label.is_empty()))
            .unwrap_or_default()
            .to_string()
    };

    let mut probed = root
        .query_descendants()
        .match_descendants()
        .match_predicate(has_text_overflow)
        .find_all();
    if has_text_overflow(root) {
        probed.push(root.clone());
    }
    for element in &probed {
        let over: f32 = element
            .testable_property_value("text-overflow")
            .and_then(|value| value.parse().ok())
            .expect("a numeric text-overflow");
        if over > TOLERANCE {
            failures.insert(format!(
                "{at}: {} {} {over:.1} px over {:?}",
                element.type_name().unwrap_or_default(),
                element.id().unwrap_or_default(),
                label(element)
            ));
        }
    }

    let texts = drawn_text_elements(root);
    for element in &texts {
        // An element with no text draws nothing, wherever it sits.
        if !label(element).is_empty() && !window.holds(&Area::of(element)) {
            failures.insert(format!(
                "{at}: {} {} {:?} lies outside the window",
                element.type_name().unwrap_or_default(),
                element.id().unwrap_or_default(),
                label(element)
            ));
        }
    }
    // A text on a menu list, popover or toast floats over the texts beneath.
    let floating: Vec<(Area, String)> = ["FFMenuList", "FFFloatingSurface", "FFToast"]
        .into_iter()
        .flat_map(|kind| {
            root.query_descendants()
                .match_descendants()
                .match_inherits(kind)
                .find_all()
        })
        .flat_map(|surface| {
            surface
                .query_descendants()
                .match_descendants()
                .match_accessible_role(AccessibleRole::Text)
                .find_all()
        })
        .map(|text| (Area::of(&text), label(&text)))
        .collect();
    // A preview's status line is one centred text in a box as large as the
    // image area: it lies under the row's captions. Only the tall texts of an
    // image row are such lines.
    let preview_status: Vec<Area> = root
        .query_descendants()
        .match_descendants()
        .match_type_name("FFImageRow")
        .find_all()
        .iter()
        .flat_map(|row| {
            row.query_descendants()
                .match_descendants()
                .match_accessible_role(AccessibleRole::Text)
                .find_all()
        })
        .map(|text| Area::of(&text))
        .filter(|area| area.bottom - area.top > TALL_BOX)
        .collect();
    // One text is reported once per merged element: repeats of one
    // rectangle and label collapse first.
    let mut shown: Vec<(Area, String)> = Vec::new();
    for text in &texts {
        let (area, words) = (Area::of(text), label(text));
        let empty = words.is_empty()
            || area.right <= area.left
            || area.bottom <= area.top
            || preview_status.contains(&area);
        if empty || text.computed_opacity() == 0.0 || shown.contains(&(area, words.clone())) {
            continue;
        }
        shown.push((area, words));
    }
    let covered = covered_by_pinned_headings(root);
    // A scroll pane shows a text only where it lies inside its view.
    for (view, held) in scroll_views(root) {
        shown = shown
            .into_iter()
            .filter_map(|(area, words)| {
                if !held.contains(&(area, words.clone())) {
                    return Some((area, words));
                }
                area.meets(&view).then_some((
                    Area {
                        left: area.left.max(view.left),
                        top: area.top.max(view.top),
                        right: area.right.min(view.right),
                        bottom: area.bottom.min(view.bottom),
                    },
                    words,
                ))
            })
            .collect();
    }
    for (i, (area, words)) in shown.iter().enumerate() {
        for (other_area, other_words) in &shown[i + 1..] {
            let (above, other_above) = (
                floating.contains(&(*area, words.clone())),
                floating.contains(&(*other_area, other_words.clone())),
            );
            let hidden = covered
                .contains(&((*area, words.clone()), (*other_area, other_words.clone())))
                || covered.contains(&((*other_area, other_words.clone()), (*area, words.clone())));
            if area.meets(other_area) && above == other_above && !hidden {
                failures.insert(format!("{at}: {words:?} overlaps {other_words:?}"));
            }
        }
    }
    failures.into_iter().collect()
}

/// A text with its box, as the walk compares it.
type Placed = (Area, String);

fn placed(text: &ElementHandle) -> Placed {
    (
        Area::of(text),
        text.accessible_label().unwrap_or_default().to_string(),
    )
}

/// Each scroll pane's view, a `Flickable` or a rectangle of `CLIPPED_PANES`,
/// with the texts it holds: it draws only the part of them inside the view.
fn scroll_views(root: &ElementHandle) -> Vec<(Area, Vec<Placed>)> {
    let panes = root
        .query_descendants()
        .match_descendants()
        .match_predicate(|element| {
            element.type_name().as_deref() == Some("Flickable")
                || element
                    .id()
                    .is_some_and(|id| CLIPPED_PANES.iter().any(|(pane, _)| *pane == id.as_str()))
        })
        .find_all();
    panes
        .iter()
        .map(|pane| {
            let texts = drawn_text_elements(pane).iter().map(placed).collect();
            (Area::of(pane), texts)
        })
        .collect()
}

/// The pairs `(beneath, heading)` of texts that never show together: a heading
/// that paints an opaque ground over scrolled rows hides the texts of its own
/// scroll area that are drawn before it, wherever they meet its texts.
fn covered_by_pinned_headings(root: &ElementHandle) -> Vec<(Placed, Placed)> {
    let everything = root.query_descendants().match_descendants().find_all();
    let mut covered = Vec::new();
    for (at, heading) in everything.iter().enumerate().filter(|(_, element)| {
        element.type_name().as_deref() == Some("FFSectionHeading")
            && element.testable_property_value("covers-rows").as_deref() == Some("true")
    }) {
        // The heading's own texts follow it in the walk.
        let own: Vec<Placed> = everything[at + 1..]
            .iter()
            .take_while(|element| element.type_name().as_deref() == Some("Text"))
            .map(placed)
            .collect();
        let span = Area::of(heading);
        // The innermost element that spans the heading's width, reaches its
        // bottom edge and holds all its texts: the scroll area it is pinned in.
        let pane = everything
            .iter()
            .filter(|element| {
                let area = Area::of(element);
                area.left <= span.left + TOLERANCE
                    && area.right >= span.right - TOLERANCE
                    && area.top <= span.bottom
                    && area.bottom >= span.bottom - TOLERANCE
            })
            .map(|element| {
                drawn_text_elements(element)
                    .iter()
                    .map(placed)
                    .collect::<Vec<_>>()
            })
            .filter(|texts| own.iter().all(|text| texts.contains(text)) && texts.len() > own.len())
            .min_by_key(Vec::len);
        let Some(pane) = pane else { continue };
        let first = pane
            .iter()
            .position(|text| own.contains(text))
            .expect("the heading's texts are in its pane");
        for beneath in pane[..first].iter().filter(|text| !own.contains(text)) {
            for text in &own {
                covered.push((beneath.clone(), text.clone()));
            }
        }
    }
    covered
}

/// The first number in `line` before its `px` word.
fn px_over(line: &str) -> f32 {
    let words: Vec<&str> = line.split_whitespace().collect();
    let at = words.iter().position(|w| *w == "px").expect("a px value");
    words[at - 1].parse().expect("a number before px")
}

// tier: synthetic; layer: GUI view
#[test]
fn clip_walker_names_an_over_long_label() {
    let headless = common::headless_at(AppController::new(), slint::PhysicalSize::new(1200, 760));
    window_language::apply(Some("en"));
    headless.pump();
    let app = &headless.app;
    let shell = app.global::<Shell>();
    let walk =
        |state: &str| clip_failures(app.window(), &app.root_element(), "en", (1200, 760), state);
    assert_eq!(walk("empty window"), Vec::<String>::new());

    shell.set_close_guard_confirm_label("Discard every change and close ".repeat(8).into());
    shell.set_close_guard_open(true);
    common::settle_slide();
    let failures = walk("close guard");
    assert!(
        failures
            .iter()
            .any(|line| line.contains("Discard every") && line.contains("lies outside the window")),
        "no line for the button label past the window in {failures:#?}"
    );
    shell.set_close_guard_open(false);

    shell.set_show_empty_state(false);
    shell.set_live_stack_selected(true);
    shell.set_rail_message(
        "The rail stopped because the jog would leave its travel "
            .repeat(4)
            .into(),
    );
    common::settle_slide();
    let failures = walk("rail message");
    let row = failures
        .iter()
        .find(|line| line.contains("FFErrorRow"))
        .unwrap_or_else(|| panic!("no FFErrorRow line in {failures:#?}"));
    assert!(px_over(row) > 0.0, "{row}");
    shell.set_rail_message("".into());

    // A wrapped paragraph taller than 100 px is read like any other text: this
    // one covers the empty window's texts behind the dialog.
    let body = "A paragraph that wraps over many lines. ".repeat(40);
    shell.set_close_guard_confirm_label("Close".into());
    shell.set_close_guard_body(body.as_str().into());
    shell.set_close_guard_open(true);
    common::settle_slide();
    let failures = walk("wrapped body");
    assert!(
        failures
            .iter()
            .any(|line| line.contains("overlaps") && line.contains("A paragraph that wraps")),
        "no overlap line for the wrapped body in {failures:#?}"
    );
}

// tier: mantis-64; layer: GUI view
#[test]
fn clip_walker_lets_rows_scroll_beneath_a_pinned_heading() {
    common::init_window_backend();
    window_language::apply(Some("de"));
    let dirs = temp_dirs("walker-pinned-heading");
    let window = build(Win::Stacks, "de", &dirs);
    let mut depth_map = state_named("stacking depth map");
    let walk = |state: &State| {
        let mut walk = Walk::new("de");
        walk.state(&window, state);
        assert_eq!(walk.unshown, Vec::<String>::new());
        walk.failures
    };

    // The pinned section heading covers the rows that scroll beneath it.
    let rows = walk(&depth_map);
    assert!(
        rows.iter().all(|line| !line.contains("Vorbereiten")),
        "a row beneath the pinned heading is named in {rows:#?}"
    );

    // An overlap with texts outside the heading's pane is still named.
    let open = std::mem::replace(&mut depth_map.open, Box::new(|_| {}));
    depth_map.open = Box::new(move |w| {
        open(w);
        let shell = w.app.global::<Shell>();
        shell.set_close_guard_confirm_label("Close".into());
        shell.set_close_guard_body("A paragraph that wraps over many lines. ".repeat(40).into());
        shell.set_close_guard_open(true);
    });
    let beside = walk(&depth_map);
    assert!(
        beside
            .iter()
            .any(|line| line.contains("overlaps") && line.contains("A paragraph that wraps")),
        "a real overlap is not named in {beside:#?}"
    );
}

/// What the English walk of `state` could not scroll into view.
fn unreached(window: &common::Headless, state: &State) -> Vec<String> {
    let mut walk = Walk::new("en");
    walk.state(window, state);
    walk.unreached
}

// tier: mantis-64; layer: GUI view
#[test]
fn clip_walker_names_a_scrolled_pane_whose_content_it_could_not_reach() {
    common::init_window_backend();
    window_language::apply(Some("en"));
    let dirs = temp_dirs("walker-unreached-pane");
    let window = build(Win::Live, "en", &dirs);
    let settings = || state_named("live settings");
    let walk = |state: &State| unreached(&window, state);

    // The panel scrolls at the small size only; the dock's wheel reaches its end.
    assert_eq!(walk(&settings()), Vec::<String>::new());

    // A wheel over the tab strip moves no panel.
    let blind = State {
        scroll: Some("FFTabStrip"),
        ..settings()
    };
    let unreached = walk(&blind);
    assert!(
        unreached.len() == 1
            && unreached[0].contains("1200x760")
            && unreached[0].contains("FFLiveSettingsPanel::scroller"),
        "the panel's unreached content is named once, at the small size: {unreached:#?}"
    );
}

/// The wheel moves the stacking settings panel, which the walk follows to its
/// last row.
// tier: mantis-64; layer: GUI view
#[test]
fn clip_walker_scrolls_the_settings_panel_to_its_end() {
    common::init_window_backend();
    window_language::apply(Some("en"));
    let dirs = temp_dirs("walker-settings-end");
    let window = build(Win::Stacks, "en", &dirs);
    let settings = || state_named("stacking settings");
    let walk = |state: &State| unreached(&window, state);

    assert_eq!(walk(&settings()), Vec::<String>::new());

    // A wheel over the tab strip moves no panel.
    let blind = State {
        scroll: Some("FFTabStrip"),
        ..settings()
    };
    let unreached = walk(&blind);
    assert!(
        unreached.len() == 1
            && unreached[0].contains("1200x760")
            && unreached[0].contains("FFSettingsPanel::clip-area"),
        "the panel's unreached rows are named once, at the small size: {unreached:#?}"
    );
}

// tier: synthetic; layer: GUI view
#[test]
fn boxes_meet_across_a_few_px_but_not_by_a_line_gap() {
    let area = |left, top, right, bottom| Area {
        left,
        top,
        right,
        bottom,
    };

    // Two one-line boxes side by side, 3 px into each other.
    let left = area(0.0, 0.0, 200.0, 20.0);
    let right = area(197.0, 0.0, 397.0, 20.0);
    assert!(left.meets(&right), "3 px across, either way round");
    assert!(right.meets(&left), "3 px across, either way round");
    assert!(!left.meets(&area(200.0, 0.0, 400.0, 20.0)), "touching");

    // Two lines of one column whose boxes share 4 px of the line gap, then 10 px.
    let line = area(0.0, 0.0, 200.0, 20.0);
    assert!(
        !line.meets(&area(0.0, 16.0, 200.0, 36.0)),
        "a 4 px line gap"
    );
    assert!(line.meets(&area(0.0, 10.0, 200.0, 30.0)), "10 px down");
}

/// Narrows `query` to the elements named by an id (`Type::id`) or a type name.
fn select(query: ElementQuery, selector: &str) -> ElementQuery {
    if selector.contains("::") {
        query.match_id(selector)
    } else {
        query.match_type_name(selector)
    }
}

/// The element named by an id (`Type::id`) or a type name, if it is drawn.
fn find(app: &AppWindow, selector: &str) -> Option<ElementHandle> {
    select(ElementQuery::from_root(app).match_descendants(), selector).find_first()
}

/// The elements under `root` that draw text: a `Text` or a component
/// built on it. Other elements may carry a label for assistive tools and
/// have a box that is not a line of text.
fn drawn_text_elements(root: &ElementHandle) -> Vec<ElementHandle> {
    root.query_descendants()
        .match_descendants()
        .match_accessible_role(AccessibleRole::Text)
        .match_predicate(|element| {
            element.type_name().as_deref() == Some("Text")
                || element
                    .bases()
                    .is_some_and(|mut bases| bases.any(|base| base == "Text"))
        })
        .find_all()
}

/// What `root` draws now: each text with its place.
fn drawn_texts(root: &ElementHandle) -> Vec<(String, i32, i32)> {
    drawn_text_elements(root)
        .iter()
        .map(|text| {
            let at = text.absolute_position();
            (
                text.accessible_label().unwrap_or_default().to_string(),
                at.x as i32,
                at.y as i32,
            )
        })
        .collect()
}

/// A clipped rectangle and the content it scrolls, by id: the settings panel
/// and the projects gallery move a rectangle, where other panes are a
/// `Flickable`.
const CLIPPED_PANES: [(&str, &str); 2] = [
    ("FFSettingsPanel::clip-area", "FFSettingsPanel::content"),
    (
        "FFProjectsGallery::viewport",
        "FFProjectsGallery::cards-layer",
    ),
];

/// The scroll panes under `root` whose content reaches below their view.
fn content_below_view(root: &ElementHandle) -> Vec<String> {
    let below = |pane: &ElementHandle, content: Option<ElementHandle>| {
        content.is_some_and(|content| Area::of(&content).bottom > Area::of(pane).bottom + TOLERANCE)
    };
    let inside = |pane: &ElementHandle| pane.query_descendants().match_descendants();
    let mut ids = Vec::new();
    for pane in root
        .query_descendants()
        .match_descendants()
        .match_type_name("Flickable")
        .find_all()
    {
        if below(&pane, inside(&pane).find_first()) {
            ids.push(pane.id().unwrap_or_default().to_string());
        }
    }
    for (pane_id, content_id) in CLIPPED_PANES {
        for pane in root
            .query_descendants()
            .match_descendants()
            .match_id(pane_id)
            .find_all()
        {
            if below(&pane, inside(&pane).match_id(content_id).find_first()) {
                ids.push(pane_id.to_string());
            }
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

/// Shows the settings panel where a wheel moved it: the controller takes the
/// wheel at once and tells the window by an event the headless loop does not
/// deliver.
fn push_settings_offset(window: &common::Headless) {
    let controller = window.controller.lock().unwrap();
    bridge::push_settings_scroll(&window.app, &controller.settings_panel());
}

/// Calls `visit` at the top of the pane under `over` and after every scroll
/// by half its height until the view stops moving: a query skips what a
/// viewport clips away. Returns the scroll panes with content still below
/// their view when it stops.
fn walk_scrolling(
    window: &common::Headless,
    root: &ElementHandle,
    over: &ElementHandle,
    mut visit: impl FnMut(),
) -> Vec<String> {
    let app = &window.app;
    let (at, size) = (over.absolute_position(), over.size());
    let scroll = |delta_y: f32| {
        app.window()
            .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(
                    at.x + size.width / 2.0,
                    at.y + size.height / 2.0,
                ),
                delta_x: 0.0,
                delta_y,
            });
        push_settings_offset(window);
    };
    scroll(100_000.0);
    let mut last = drawn_texts(root);
    visit();
    for _ in 0..60 {
        scroll(-size.height / 2.0);
        let now = drawn_texts(root);
        if now == last {
            return content_below_view(root);
        }
        visit();
        last = now;
    }
    panic!("the pane under {:?} never stopped scrolling", over.id());
}

/// The windows the states are walked in, one built per language.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Win {
    /// An empty controller with a configuration folder.
    Empty,
    /// Two stacks.
    Stacks,
    /// Two refused adds.
    Refused,
    /// A fused tab saved twice, in the editor.
    Editor,
    /// A fuse held in memory and retouched, in the editor.
    HeldFuse,
    /// A live stack.
    Live,
    /// A live stack whose rig sheets open.
    Rigs,
    /// An empty controller with a working folder and a configuration folder
    /// the folder questions read.
    Folders,
}

struct Dirs {
    /// Tells this test's frame folders from every other test's.
    name: &'static str,
    config: tempfile::TempDir,
    live: tempfile::TempDir,
    /// The rig window's own configuration folder, which holds a saved profile.
    rigs: tempfile::TempDir,
}

/// What a state's `shows` looks in: the element the state reads.
struct Probe<'a> {
    app: &'a AppWindow,
    root: &'a ElementHandle,
    language: &'static str,
}

impl Probe<'_> {
    /// The elements under the root named by `selector` (`Type::id`, or a type
    /// name); only what is drawn is found.
    fn all(&self, selector: &str) -> Vec<ElementHandle> {
        select(self.root.query_descendants().match_descendants(), selector).find_all()
    }

    fn found(&self, selector: &str) -> bool {
        !self.all(selector).is_empty()
    }

    /// What the window catalog of the running language says for `msgid`
    /// under `context`.
    fn catalog(&self, context: &str, msgid: &str) -> String {
        if self.language == "en" {
            return msgid.to_string();
        }
        let path = common::ui_dir().join(format!(
            "../translations/{}/LC_MESSAGES/focusforge-ui.po",
            self.language
        ));
        let catalog = std::fs::read_to_string(path).expect("the language's catalog");
        catalog
            .split("\n\n")
            .find_map(|entry| {
                let (mut entry_context, mut entry_id, mut words) =
                    <(String, String, String)>::default();
                let mut field: Option<&mut String> = None;
                for line in entry.lines() {
                    let quoted = if let Some(rest) = line.strip_prefix("msgctxt ") {
                        field = Some(&mut entry_context);
                        rest
                    } else if let Some(rest) = line.strip_prefix("msgid ") {
                        field = Some(&mut entry_id);
                        rest
                    } else if let Some(rest) = line.strip_prefix("msgstr ") {
                        field = Some(&mut words);
                        rest
                    } else if line.starts_with('"') {
                        line
                    } else {
                        field = None;
                        continue;
                    };
                    if let Some(field) = field.as_deref_mut() {
                        field.push_str(&quoted[1..quoted.len() - 1].replace("\\\"", "\""));
                    }
                }
                (entry_context == context && entry_id == msgid).then_some(words)
            })
            .unwrap_or_else(|| panic!("no catalog entry {context:?} {msgid:?}"))
    }

    /// The labels of the options the open menu lists draw.
    fn options(&self) -> Vec<String> {
        self.all("FFMenuList::option-row")
            .iter()
            .filter_map(|row| row.accessible_label())
            .map(|label| label.to_string())
            .collect()
    }

    /// The label of the option the window marks as chosen.
    fn chosen_option(&self) -> Option<String> {
        self.all("FFMenuList::option-row")
            .iter()
            .find(|row| row.accessible_checked() == Some(true))
            .and_then(|row| row.accessible_label())
            .map(|label| label.to_string())
    }

    /// Whether one element named by `selector` draws every one of `words`.
    fn one_draws_all(&self, selector: &str, words: &[String]) -> bool {
        self.all(selector).iter().any(|element| {
            let drawn: Vec<String> = element
                .query_descendants()
                .match_descendants()
                .find_all()
                .iter()
                .filter_map(|inner| inner.accessible_label())
                .map(|label| label.to_string())
                .collect();
            words
                .iter()
                .all(|word| !word.is_empty() && drawn.contains(word))
        })
    }

    /// Whether a text under the root reads `words`.
    fn draws(&self, words: impl AsRef<str>) -> bool {
        let words = words.as_ref().to_string();
        !words.is_empty()
            && !self
                .root
                .query_descendants()
                .match_descendants()
                .match_predicate(move |e| e.accessible_label().is_some_and(|l| l == words))
                .find_all()
                .is_empty()
    }
}

/// One state of the walk. `shows` has no default: a state names something
/// only it draws, and the walk fails when that is not on screen.
struct State {
    window: Win,
    name: String,
    /// The element read: `Type::id`, a type name, or empty for the window.
    root: &'static str,
    scroll: Option<&'static str>,
    shows: Box<dyn Fn(&Probe) -> bool>,
    open: Box<dyn Fn(&common::Headless)>,
}

impl State {
    fn new(
        window: Win,
        name: impl Into<String>,
        root: &'static str,
        shows: impl Fn(&Probe) -> bool + 'static,
        open: impl Fn(&common::Headless) + 'static,
    ) -> Self {
        Self {
            window,
            name: name.into(),
            root,
            scroll: None,
            shows: Box::new(shows),
            open: Box::new(open),
        }
    }

    /// The pane to scroll down, as `walk_input_map` does.
    fn scrolled(mut self, over: &'static str) -> Self {
        self.scroll = Some(over);
        self
    }
}

/// The failures of one language over every state it walks.
struct Walk {
    language: &'static str,
    failures: Vec<String>,
    unshown: Vec<String>,
    /// Scrolled states whose pane has content below the last view the walk saw.
    unreached: Vec<String>,
}

/// The widest time in Inter (54.4 px; `20:00:00` is 53.4, `11:11:11` 37.2), so
/// every run measures a checkpoint line at its widest.
const WIDEST_CLOCK_TIME: &str = "04:44:44";

/// Gives every checkpoint line of the Images panel and every row of the
/// checkpoint panel [`WIDEST_CLOCK_TIME`].
fn widest_clock_time(app: &AppWindow) {
    let shell = app.global::<Shell>();
    let mut images: Vec<_> = shell.get_images_rows().iter().collect();
    for row in images.iter_mut().filter(|row| row.kind == "checkpoint") {
        row.time_text = WIDEST_CLOCK_TIME.into();
    }
    shell.set_images_rows(slint::ModelRc::new(slint::VecModel::from(images)));
    let mut checkpoints: Vec<_> = shell.get_checkpoint_rows().iter().collect();
    for row in checkpoints.iter_mut().filter(|row| row.kind == "row") {
        row.time_text = WIDEST_CLOCK_TIME.into();
    }
    shell.set_checkpoint_rows(slint::ModelRc::new(slint::VecModel::from(checkpoints)));
}

impl Walk {
    fn new(language: &'static str) -> Self {
        Self {
            language,
            failures: Vec::new(),
            unshown: Vec::new(),
            unreached: Vec::new(),
        }
    }

    /// Walks one state of `window` at both sizes: the state is opened again
    /// at each size and closed afterwards.
    fn state(&mut self, window: &common::Headless, state: &State) {
        let app = &window.app;
        for size in WALK_SIZES {
            app.window()
                .set_size(slint::PhysicalSize::new(size.0, size.1));
            window.pump();
            close_everything(window);
            (state.open)(window);
            common::settle_slide();
            widest_clock_time(app);
            let root = if state.root.is_empty() {
                Some(app.root_element())
            } else {
                find(app, state.root)
            };
            let Some(root) = root.filter(|root| {
                (state.shows)(&Probe {
                    app,
                    root,
                    language: self.language,
                })
            }) else {
                self.unshown.push(format!(
                    "{} {}x{} {}",
                    self.language, size.0, size.1, state.name
                ));
                close_everything(window);
                continue;
            };
            let walk = |failures: &mut Vec<String>| {
                failures.extend(clip_failures(
                    app.window(),
                    &root,
                    self.language,
                    size,
                    &state.name,
                ));
            };
            match state.scroll {
                Some(over) => {
                    let pane =
                        find(app, over).unwrap_or_else(|| panic!("nothing to scroll: {over}"));
                    let below = walk_scrolling(window, &root, &pane, || walk(&mut self.failures));
                    self.unreached.extend(below.into_iter().map(|id| {
                        format!(
                            "{} {}x{} {}: {id}",
                            self.language, size.0, size.1, state.name
                        )
                    }));
                }
                None => walk(&mut self.failures),
            }
            close_everything(window);
        }
    }

    /// Walks the comparison window, a window of its own, at both sizes.
    fn comparison_window(&mut self) {
        let comparison = focusforge_gui::ComparisonWindow::new().expect("the comparison window");
        for size in WALK_SIZES {
            comparison
                .window()
                .set_size(slint::PhysicalSize::new(size.0, size.1));
            let title = comparison.get_bar_title();
            let drawn = comparison
                .root_element()
                .query_descendants()
                .match_descendants()
                .match_predicate(move |e| e.accessible_label().is_some_and(|l| l == title))
                .find_all();
            assert!(
                !drawn.is_empty(),
                "{} {}x{}: the comparison window draws no bar title",
                self.language,
                size.0,
                size.1
            );
            self.failures.extend(clip_failures(
                comparison.window(),
                &comparison.root_element(),
                self.language,
                size,
                "comparison window",
            ));
        }
    }

    /// The test's verdict: the states not on screen, the panes not scrolled to
    /// their end, then every failure, one line each.
    fn finish(mut self) {
        assert!(
            self.unshown.is_empty(),
            "states not on screen:\n{}",
            self.unshown.join("\n")
        );
        assert!(
            self.unreached.is_empty(),
            "scroll panes with content below the last view walked:\n{}",
            self.unreached.join("\n")
        );
        self.failures.sort();
        self.failures.dedup();
        assert!(
            self.failures.is_empty(),
            "{} texts do not fit:\n{}",
            self.failures.len(),
            self.failures.join("\n")
        );
    }
}

/// Closes whatever an earlier state opened.
fn close_everything(window: &common::Headless) {
    let shell = window.app.global::<Shell>();
    shell.set_settings_open(false);
    shell.set_appearance_menu_open(false);
    shell.set_appearance_language_menu_open(false);
    shell.set_refusal_open(false);
    shell.set_frame_warning_open(false);
    shell.set_mismatch_open(false);
    shell.set_sources_missing_open(false);
    shell.set_merge_open(false);
    shell.set_divergence_open(false);
    shell.set_resume_list_open(false);
    shell.set_device_choice_open(false);
    shell.set_test_close_open(false);
    shell.set_live_close_open(false);
    shell.set_series_stop_open(false);
    shell.set_projects_overlay_open(false);
    shell.set_project_cards(Default::default());
    shell.set_recent_rows(Default::default());
    shell.set_gallery_note("".into());
    shell.set_gallery_notice("".into());
    shell.set_analytics_open(false);
    shell.set_analytics_state("waiting".into());
    shell.set_analytics_rows(Default::default());
    shell.set_analytics_segments(Default::default());
    shell.set_analytics_proposal("".into());
    shell.set_analytics_error("".into());
    shell.set_load_active(false);
    shell.set_folder_change_row("".into());
    shell.set_folder_change_existing(false);
    shell.set_export_open(false);
    shell.set_rail_message("".into());
    shell.set_rig_test(Default::default());
    shell.set_rig(Default::default());
    shell.set_rig_editor(Default::default());
    shell.set_toast_open(false);
    shell.set_jog_bar(Default::default());
    shell.set_live_info(Default::default());
    shell.set_images_presentation("list".into());
    shell.set_dock_tab("images".into());
    {
        let mut controller = window.controller.lock().unwrap();
        if controller.images_sort_menu_open() {
            controller.toggle_images_sort_menu();
        }
        controller.close_calculator();
        controller.close_rig_settings();
        controller.close_center();
        controller.close_function_flyout();
        controller.close_function_search();
    }
    window.pump();
}

fn say(window: &common::Headless, text: Text) -> String {
    render(&window.app, &text)
}

/// Pushes a close question as the window does.
fn close_guard(window: &common::Headless, copy: &CloseGuardCopy) {
    let shell = window.app.global::<Shell>();
    let say = |text: &Text| render(&window.app, text);
    let context = copy.worded_context(say);
    shell.set_close_guard_title(say(&copy.title).into());
    shell.set_close_guard_context(say(&context).into());
    let body: Vec<String> = copy.body.iter().map(say).collect();
    shell.set_close_guard_body(body.join("\n").into());
    shell.set_close_guard_secondary_label(say(&copy.secondary_label).into());
    shell.set_close_guard_confirm_label(say(&copy.confirm_label).into());
    shell.set_close_guard_open(true);
}

/// A window over a controller whose editor is open and whose previews are
/// drawn.
fn editor_window(mut controller: AppController) -> common::Headless {
    common::settle_thumbnails(&mut controller);
    common::settle_result_previews(&mut controller);
    let window = common::headless(controller);
    // Only the mode event sets the shell's mode, and the bridge was
    // installed after the editor opened.
    window.app.global::<Shell>().set_mode("editor".into());
    let controller = window.controller.lock().unwrap();
    bridge::push_editor_toolbar(&window.app, &controller);
    bridge::push_images_panel(&window.app, &controller);
    drop(controller);
    window
}

fn build(win: Win, code: &'static str, dirs: &Dirs) -> common::Headless {
    use focusforge_gui::appearance_settings::load_language;

    let live = |config: &Path| {
        let mut controller = AppController::with_capture_config_dir(Some(config.to_path_buf()));
        controller.take_live_stack();
        controller
    };
    match win {
        Win::Empty => {
            let mut controller = AppController::new();
            controller.install_recent(Vec::new(), dirs.config.path().to_path_buf());
            controller.install_language(load_language(dirs.config.path()));
            controller.install_window_language(code, None);
            let window = common::headless(controller);
            bridge::push_language_row(&window.app, &window.controller.lock().unwrap());
            window
        }
        Win::Folders => {
            let (config, data) = (
                dirs.config.path().join("folders"),
                dirs.config.path().join("data"),
            );
            let mut controller = AppController::new();
            controller.install_recent(Vec::new(), config.clone());
            controller.install_language(load_language(&config));
            controller.install_window_language(code, None);
            controller.set_default_settings_folder(Some(config.clone()));
            controller.set_diagnostics_dirs(Some(data.clone()));
            controller.install_working_folder_in(Some(&config), Some(&data), false, false);
            common::headless(controller)
        }
        Win::Stacks => common::headless(common::controller_with_two_stacks(&format!(
            "wl-{}-{code}-b",
            dirs.name
        ))),
        Win::Refused => common::headless(crate::shell::notification::controller_with_refusals(
            &format!("wl-{}-{code}-notify", dirs.name),
            2,
        )),
        Win::Editor => {
            let mut controller = common::fused_tab(&format!("wl-{}-{code}-c", dirs.name), 1);
            common::save_two_fuses(&mut controller);
            common::enter_editor(&mut controller);
            editor_window(controller)
        }
        Win::HeldFuse => {
            let mut controller =
                common::controller_with_frames(&format!("wl-{}-{code}-held", dirs.name), 3);
            common::fuse(&mut controller);
            common::open_session(&mut controller);
            common::retouch(&mut controller, &[20]);
            editor_window(controller)
        }
        Win::Live => common::headless(live(dirs.live.path())),
        Win::Rigs => {
            // Written before the session reads its profile folder.
            let folder = focusforge_capture_backends::rig::profile_dir(Some(dirs.rigs.path()))
                .expect("a profile folder");
            let profile = focusforge_capture::profile::Profile {
                backend: "grbl".to_string(),
                backend_settings: Default::default(),
                trigger: None,
                frames: None,
                mechanics: Default::default(),
            };
            focusforge_capture::profile::save(&folder, "mill", &profile)
                .expect("the profile saves");
            let mut controller = live(dirs.rigs.path());
            controller.set_device_lister(Arc::new(|_, _, _| {
                Ok(focusforge_capture_backends::DeviceList {
                    devices: Vec::new(),
                    reason: None,
                })
            }));
            common::headless(controller)
        }
    }
}

/// The settings modal on `section`, with every tab's view pushed.
fn settings(w: &common::Headless, section: &str) {
    let shell = w.app.global::<Shell>();
    shell.set_settings_open(true);
    shell.set_settings_section(section.into());
    bridge::push_performance_view(&w.app, &w.controller);
    bridge::push_storage_view(&w.app, &w.controller);
    bridge::push_input_map_view(&w.app, &w.controller.lock().unwrap());
    bridge::push_diagnostics_view(&w.app, &w.controller);
    bridge::push_about_view(&w.app);
}

/// The About tab with an update outcome.
fn update(w: &common::Headless, result: &str, failure: &str, save_error: &str) {
    settings(w, "about");
    w.app
        .global::<Shell>()
        .set_update_controls(focusforge_gui::UpdateControlsState {
            check_on_start: true,
            check_enabled: true,
            skip_enabled: !result.is_empty(),
            result_text: result.into(),
            failure: failure.into(),
            save_error: save_error.into(),
            ..Default::default()
        });
}

/// The frame-set warning showing `copy`, as the window words it.
fn frame_warning(w: &common::Headless, copy: focusforge_gui::images::FrameSetWarningCopy) {
    let shell = w.app.global::<Shell>();
    let say = |text: &Text| render(&w.app, text);
    let optional = |text: Option<Text>| text.map_or_else(String::new, |text| say(&text));
    shell.set_frame_warning_title(say(&copy.title).into());
    shell.set_frame_warning_body(say(&copy.body).into());
    shell.set_frame_warning_secondary_label(optional(copy.secondary_label()).into());
    shell.set_frame_warning_tertiary_label(optional(copy.tertiary_label()).into());
    shell.set_frame_warning_info(optional(copy.info).into());
    shell.set_frame_warning_confirm_label(say(&copy.confirm_label).into());
    shell.set_frame_warning_open(true);
}

/// The texts a dialog shows, as the product words them for a stack of a
/// project with checkpoints, in the running language.
fn dialog_texts(w: &common::Headless, label: &str) {
    use focusforge_gui::images::{FrameSetChangeKind, frame_set_warning_copy};

    let shell = w.app.global::<Shell>();
    let say = |text: &Text| render(&w.app, text);
    match label {
        "frame-set warning" => {
            frame_warning(w, frame_set_warning_copy(FrameSetChangeKind::Remove, 2))
        }
        "close guard" => close_guard(
            w,
            &CloseGuardCopy {
                title: Text::new(TextKey::SaveStateFirst),
                context: Text::new(TextKey::ClosingProject).value("wl-stack"),
                context_name: None,
                body: vec![
                    Text::new(TextKey::UnsavedStrokes).count(12),
                    Text::new(TextKey::UnsavedCheckpoints).count(2),
                    Text::new(TextKey::CheckpointsToDelete).count(1),
                ],
                secondary_label: Text::new(TextKey::SaveAndClose),
                confirm_label: Text::new(TextKey::CloseAnyway),
            },
        ),
        "checkpoint delete" => {
            let context = [
                Text::new(TextKey::Plain).method("laplacian", "Details"),
                Text::plain("2026-12-15 18:57"),
            ];
            shell.set_checkpoint_delete_context(render_line(&w.app, &context).into());
            shell.set_checkpoint_delete_body(
                say(&Text::new(TextKey::CheckpointInUse).count(14)).into(),
            );
        }
        "fingerprint mismatch" => {
            shell.set_mismatch_context("wl-stack.focusforge".into());
            shell.set_mismatch_body(say(&focusforge_gui::overlay::mismatch_body(12)).into());
        }
        "sources missing" => {
            shell.set_sources_missing_context("wl-stack.focusforge".into());
            shell.set_sources_missing_body(
                say(&focusforge_gui::overlay::sources_missing_body(3, 12)).into(),
            );
        }
        "export, ready" | "export, refused" => {
            export_rows(w, ExportFormat::Tiff);
            let context = Text::new(TextKey::ExportSaved)
                .method("laplacian", "Details")
                .value("2026-12-15 18:57");
            shell.set_export_context(say(&context).into());
            let refusal = Text::new(TextKey::ExportNotSaved)
                .value("result.tif")
                .value("Permission denied (os error 13)");
            shell.set_export_refusal_lines(slint::ModelRc::new(slint::VecModel::from(vec![
                say(&refusal).into(),
            ])));
        }
        "grouping question" => {
            let kinds = ["focus bracket", "burst"];
            let body = focusforge_gui::overlay::grouping_body(&[3, 2], &kinds);
            let lines: Vec<String> = body.iter().map(say).collect();
            shell.set_question_body(lines.join("\n").into());
            shell.set_question_project_count(2);
        }
        _ => {}
    }
}

/// The text a dialog must draw once `dialog_texts` has run.
fn dialog_words(shell: &Shell, label: &str) -> String {
    match label {
        "frame-set warning" => shell.get_frame_warning_body(),
        "close guard" => shell.get_close_guard_context(),
        "checkpoint delete" => shell.get_checkpoint_delete_context(),
        "fingerprint mismatch" => shell.get_mismatch_body(),
        "sources missing" => shell.get_sources_missing_body(),
        "export, ready" => shell.get_export_context(),
        "export, refused" => format!(
            "\u{2022} {}",
            shell
                .get_export_refusal_lines()
                .row_data(0)
                .unwrap_or_default()
        )
        .into(),
        "grouping question" => shell.get_question_body(),
        other => panic!("no words for the dialog {other}"),
    }
    .to_string()
}

/// A rig header as the window shows it: `status` and `action` worded by key.
fn rig_view(w: &common::Headless, connected: bool) {
    let view = if connected {
        focusforge_gui::RigView {
            dot: "connected".into(),
            status: say(w, Text::new(TextKey::RigConnected).value("simulator")).into(),
            action: say(w, Text::new(TextKey::RigDisconnect)).into(),
            connected: true,
            ..Default::default()
        }
    } else {
        let cause = say(w, Text::new(TextKey::CauseDeviceNotFound));
        focusforge_gui::RigView {
            dot: "error".into(),
            status: cause.as_str().into(),
            failed: true,
            action: say(w, Text::new(TextKey::RigConnect)).into(),
            error_title: cause.as_str().into(),
            error_message: "no device on /dev/ttyUSB0".into(),
            ..Default::default()
        }
    };
    w.app.global::<Shell>().set_rig(focusforge_gui::RigView {
        name: "Simulator".into(),
        action_enabled: true,
        chosen: true,
        backend: "simulator".into(),
        ..view
    });
}

/// The connection test's modal after a run that failed at the position check,
/// filled from the run's rows and verdict as the bridge fills it.
fn failed_rig_test(w: &common::Headless) {
    let mut run = TestRun::default();
    run.steps = vec![
        Step {
            name: "capabilities",
            status: StepStatus::Passed(String::new()),
        },
        Step {
            name: "move",
            status: StepStatus::Passed("commanded 50000 nm from 0 nm".to_string()),
        },
        Step {
            name: "read-back",
            status: StepStatus::Failed {
                outcome: Outcome::AxisDidNotMove,
                detail: "axis reads 12000 nm after a move to 50000 nm".to_string(),
            },
        },
        Step {
            name: "return",
            status: StepStatus::Passed(String::new()),
        },
    ];
    run.outcome = Some(Outcome::AxisDidNotMove);
    let steps: Vec<focusforge_gui::TestStepView> = run
        .rows()
        .into_iter()
        .map(|row| focusforge_gui::TestStepView {
            state: row.state.into(),
            name: say(w, row.name).into(),
            detail: say(w, row.detail).into(),
        })
        .collect();
    let shell = w.app.global::<Shell>();
    shell.set_live_stack_selected(true);
    shell.set_rig_test(focusforge_gui::RigTestView {
        open: true,
        running: run.running(),
        steps: slint::ModelRc::new(slint::VecModel::from(steps)),
        outcome: say(w, Text::new(TextKey::FailedAtPositionCheck)).into(),
        outcome_tone: run.outcome_tone().into(),
        refusal: "".into(),
    });
}

/// The export modal's format segments and settings rows for `format`.
fn export_rows(w: &common::Headless, format: ExportFormat) {
    let choice = ExportChoice {
        format,
        ..Default::default()
    };
    bridge::push_export_view(&w.app, &choice.view(None));
}

/// The live stack's own views, pushed from its controller.
fn live_views(w: &common::Headless) {
    bridge::push_live_stack(&w.app, &w.controller.lock().unwrap());
}

// tier: synthetic; layer: GUI view
#[test]
fn the_rig_status_texts_are_centred_in_their_boxes() {
    let config = tempfile::tempdir().unwrap();
    let mut controller = AppController::with_capture_config_dir(Some(config.path().to_path_buf()));
    controller.take_live_stack();
    let w = common::headless(controller);
    live_views(&w);
    rig_view(&w, true);
    let shell = w.app.global::<Shell>();
    shell.set_live_stack_selected(true);
    shell.set_dock_tab("settings".into());
    shell.set_live_info(focusforge_gui::LiveInfo {
        connected: true,
        frames: "".into(),
        duration: "".into(),
        plan_error: say(&w, Text::new(TextKey::PlanOutsideTravel)).into(),
        ..shell.get_live_info()
    });
    let status = say(&w, Text::new(TextKey::RigConnected).value("simulator"));

    let offsets = |property: &'static str| -> Vec<(String, f32)> {
        ElementQuery::from_root(&w.app)
            .match_descendants()
            .match_predicate(|element| element.testable_property_value(property).is_some())
            .find_all()
            .iter()
            .map(|element| {
                let offset = element.testable_property_value(property).unwrap();
                (
                    element.accessible_label().unwrap_or_default().to_string(),
                    offset.parse().expect("a numeric centre offset"),
                )
            })
            .collect()
    };
    let text_offsets = |label: &str| -> Vec<f32> {
        let found: Vec<f32> = offsets("centre-offset")
            .into_iter()
            .filter(|(text, _)| text == label)
            .map(|(_, offset)| offset)
            .collect();
        assert!(!found.is_empty(), "a text reads {label:?}");
        found
    };

    let header = text_offsets(&status);
    assert!(
        header.iter().all(|offset| offset.abs() < 0.05),
        "the header status line is centred in its box: {header:?}"
    );
    let readouts = offsets("value-centre-offset");
    assert!(!readouts.is_empty(), "the rig status shows readouts");
    assert!(
        readouts.iter().all(|(_, offset)| offset.abs() < 0.05),
        "a readout value is centred in its box: {readouts:?}"
    );
}

fn states() -> Vec<State> {
    use focusforge_gui::function_registry::FunctionId;
    use focusforge_gui::live_stack::RangeField;
    use focusforge_gui::rig::Column;

    let mut states = vec![State::new(
        Win::Empty,
        "empty window",
        "",
        |p| p.found("FFEmptyState::live-stack"),
        |_| {},
    )];
    for (slug, tab) in crate::shell::SETTINGS_TABS {
        states.push(
            State::new(
                Win::Empty,
                format!("settings {slug}"),
                "AppWindow::settings-modal",
                move |p| p.found(tab),
                move |w| settings(w, slug),
            )
            .scrolled("AppWindow::settings-modal"),
        );
    }
    for (name, language_list) in [("image list", false), ("language list", true)] {
        states.push(State::new(
            Win::Empty,
            name,
            "AppWindow::settings-modal",
            // The language list draws the language names; the image list the
            // three ways to show images.
            move |p| {
                let options = p.options();
                if language_list {
                    ["Deutsch", "Français"]
                        .iter()
                        .all(|name| options.iter().any(|option| option == name))
                } else {
                    ["Compact", "With thumbnails", "Large previews"]
                        .iter()
                        .all(|name| {
                            let words = p.catalog("Appearance tab, image list option", name);
                            options.contains(&words)
                        })
                }
            },
            move |w| {
                settings(w, "appearance");
                let shell = w.app.global::<Shell>();
                if language_list {
                    shell.set_appearance_language_menu_open(true);
                } else {
                    shell.set_appearance_menu_open(true);
                }
            },
        ));
    }
    states.push(State::new(
        Win::Empty,
        "update newer",
        "AppWindow::settings-modal",
        |p| p.draws(p.app.global::<Shell>().get_update_controls().result_text),
        |w| {
            let newer = say(w, Text::new(TextKey::UpdateNewer).value("999.0.0"));
            update(w, &newer, "", "");
        },
    ));
    states.push(State::new(
        Win::Empty,
        "update failed",
        "AppWindow::settings-modal",
        |p| p.draws(p.app.global::<Shell>().get_update_controls().failure),
        |w| {
            let text = Text::new(TextKey::UpdateCheckFailed).value("connection refused");
            update(w, "", &say(w, text), "");
        },
    ));
    states.push(State::new(
        Win::Empty,
        "update save error",
        "AppWindow::settings-modal",
        |p| p.draws(p.app.global::<Shell>().get_update_controls().save_error),
        |w| update(w, "", "", &say(w, Text::new(TextKey::SaveFailed))),
    ));
    for (name, objective) in [("thin lens", false), ("objective", true)] {
        states.push(State::new(
            Win::Empty,
            format!("calculator {name}"),
            "AppWindow::calculator-overlay",
            // Each kind draws the label of the field only it has.
            move |p| {
                let field = if objective {
                    p.catalog(
                        "Setting name, step-plan na; the part in parentheses is the unit and stays last",
                        "Numerical aperture (NA)",
                    )
                } else {
                    p.catalog("Setting name, step-plan aperture", "f-stop")
                };
                p.found("FFCalculatorOverlay::summary") && p.draws(field)
            },
            move |w| {
                let mut controller = w.controller.lock().unwrap();
                controller.toggle_calculator();
                controller.calculator_set_optics(if objective { "objective" } else { "lens" });
                controller.calculator_edit(3, "95");
                drop(controller);
                w.pump();
            },
        ));
    }
    for dialog in crate::shell::dialog_close::INCLUDED
        .into_iter()
        .chain([crate::shell::dialog_close::GROUPING])
    {
        let (label, open) = (dialog.label, dialog.open);
        states.push(State::new(
            Win::Empty,
            label,
            dialog.type_name,
            // The refused stage draws the context line too; only the ready
            // stage draws the format row.
            move |p| {
                p.draws(dialog_words(&p.app.global::<Shell>(), label))
                    && (label != "export, ready" || p.found("FFExportDialog::format-label"))
            },
            move |w| {
                dialog_texts(w, label);
                open(&w.app);
            },
        ));
    }
    states.push(State::new(
        Win::Empty,
        "refusal",
        "FFRefusalDialog",
        |p| p.draws(p.app.global::<Shell>().get_refusal_body()),
        |w| {
            let shell = w.app.global::<Shell>();
            let error = focusforge_gui::entry::EntryError::NoReadableFrames {
                path: PathBuf::from("wl-empty-folder"),
            };
            shell.set_refusal_title(say(w, Text::new(TextKey::RefusedNoFrames)).into());
            shell.set_refusal_body(say(w, error.text()).into());
            shell.set_refusal_dismiss_label(say(w, Text::new(TextKey::RefusalCancel)).into());
            shell.set_refusal_confirm_label(say(w, Text::new(TextKey::RefusalChooseFolder)).into());
            shell.set_refusal_open(true);
        },
    ));
    states.push(State::new(
        Win::Empty,
        "quit",
        "FFCloseGuard",
        |p| p.draws(p.app.global::<Shell>().get_close_guard_context()),
        |w| {
            close_guard(
                w,
                &CloseGuardCopy {
                    title: Text::new(TextKey::QuitWithoutSavingTitle),
                    context: Text::new(TextKey::QuittingApp),
                    context_name: None,
                    body: vec![Text::new(TextKey::ProjectsUnsaved).count(2)],
                    secondary_label: Text::new(TextKey::SaveAllAndQuit),
                    confirm_label: Text::new(TextKey::QuitWithoutSaving),
                },
            )
        },
    ));

    // Two stacks: the dock's Images and Settings tabs, the grouping question.
    states.push(
        State::new(
            Win::Stacks,
            "stacking images",
            "",
            |p| p.found("FFImageRow"),
            |_| {},
        )
        .scrolled("FFDock"),
    );
    for (name, algorithm) in [
        ("stacking settings", "laplacian"),
        ("stacking depth map", "depth-map"),
    ] {
        states.push(
            State::new(
                Win::Stacks,
                name,
                "",
                // The Fuse section of the focus map names the method it lists.
                move |p| {
                    let method = Text::new(TextKey::Plain).method("depth-map", "Focus map");
                    p.found("FFSettingsPanel")
                        && p.found("FFSettingsPanel::row-area")
                        && p.draws(render(p.app, &method)) == (algorithm == "depth-map")
                },
                move |w| {
                    let mut controller = w.controller.lock().unwrap();
                    controller.set_fuse_algorithm(algorithm);
                    bridge::push_settings_panel(&w.app, &controller);
                    drop(controller);
                    w.app.global::<Shell>().set_dock_tab("settings".into());
                },
            )
            .scrolled("FFDock"),
        );
    }
    for (format, label) in [
        (ExportFormat::Png, "PNG"),
        (ExportFormat::Jpeg, "JPEG"),
        (ExportFormat::Dng, "DNG"),
    ] {
        states.push(State::new(
            Win::Empty,
            format!("export {}", format.id()),
            "FFExportDialog",
            // The format's own heading and the control only it has: a
            // compression menu, a quality slider, or neither and a note.
            move |p| {
                let say = |text: Text| render(p.app, &text);
                let heading = Text::new(TextKey::ExportFormatSettings).value(label);
                let (menu, slider) = (p.found("FFMenu"), p.found("FFSlider::readout"));
                p.draws(say(heading))
                    && match format {
                        ExportFormat::Png => menu && !slider,
                        ExportFormat::Jpeg => slider && !menu,
                        _ => !menu && !slider && p.draws(say(Text::new(TextKey::ExportDngNote))),
                    }
            },
            move |w| {
                dialog_texts(w, "export, ready");
                export_rows(w, format);
                let shell = w.app.global::<Shell>();
                shell.set_export_stage("ready".into());
                shell.set_export_open(true);
            },
        ));
    }
    states.push(State::new(
        Win::Stacks,
        "two-stacks question",
        "AppWindow::grouping-question",
        |p| p.draws(dialog_words(&p.app.global::<Shell>(), "grouping question")),
        |w| {
            dialog_texts(w, "grouping question");
            w.app.global::<Shell>().set_question_open(true);
        },
    ));

    // Two refused adds: the toast, then the centre with one entry open.
    states.push(State::new(
        Win::Refused,
        "refusal toast",
        "",
        |p| p.found("FFToast"),
        |_| {},
    ));
    states.push(State::new(
        Win::Refused,
        "notification centre",
        "AppWindow::notification-center",
        |p| {
            let heights: Vec<f32> = p
                .all("FFNotificationRow::card")
                .iter()
                .map(|card| card.size().height)
                .collect();
            let tallest = heights.iter().copied().fold(0.0, f32::max);
            heights.len() > 1 && heights.iter().any(|height| tallest - height > 1.0)
        },
        |w| {
            let mut controller = w.controller.lock().unwrap();
            let newest = controller.notifications().last().expect("a record").id;
            controller.open_center_at(newest);
            drop(controller);
            w.pump();
        },
    ));

    // The editor.
    states.push(State::new(
        Win::Editor,
        "editor",
        "",
        |p| p.found("FFEditorToolbar"),
        |_| {},
    ));
    for presentation in ["large", "list", "image-list"] {
        states.push(State::new(
            Win::Editor,
            format!("images {presentation}"),
            "FFDock",
            // Each presentation draws elements the others lack.
            move |p| match presentation {
                "large" => p.found("CheckpointLine") && p.found("FFImageRow::large-identity"),
                "list" => p.found("CheckpointLine") && p.found("FFImageRow::list-content"),
                _ => {
                    p.found("FFImageRow::checkpoint-first-line")
                        && p.found("FFImageRow::image-list-details")
                }
            },
            move |w| {
                bridge::push_images_panel(&w.app, &w.controller.lock().unwrap());
                w.app
                    .global::<Shell>()
                    .set_images_presentation(presentation.into());
            },
        ));
    }
    states.push(State::new(
        Win::Editor,
        "brush flyout",
        "",
        |p| p.found("FFFunctionFlyout"),
        |w| {
            let mut controller = w.controller.lock().unwrap();
            controller.toggle_function_flyout(FunctionId::BRUSH);
            bridge::push_editor_toolbar(&w.app, &controller);
        },
    ));
    for (mode, name) in [
        ("depth", TextKey::OverlayDepth),
        ("focus-peaking", TextKey::OverlayFocusPeaking),
    ] {
        states.push(State::new(
            Win::Editor,
            format!("overlay {mode}"),
            "",
            // The list marks the mode that was chosen.
            move |p| p.chosen_option() == Some(render(p.app, &Text::new(name))),
            move |w| {
                let mut controller = w.controller.lock().unwrap();
                controller.choose_overlay_mode(mode);
                controller.toggle_overlay_mode_menu();
                bridge::push_editor_toolbar(&w.app, &controller);
            },
        ));
    }

    // A fuse held in memory: the older result row carries Fusion and Unsaved.
    states.push(State::new(
        Win::HeldFuse,
        "images image-list unsaved fuse",
        "FFDock",
        |p| {
            let say = |key| render(p.app, &Text::new(key));
            p.one_draws_all(
                "FFImageRow",
                &[say(TextKey::BadgeFusion), say(TextKey::BadgeUnsaved)],
            )
        },
        |w| {
            bridge::push_images_panel(&w.app, &w.controller.lock().unwrap());
            w.app
                .global::<Shell>()
                .set_images_presentation("image-list".into());
        },
    ));

    // A live stack.
    states.push(
        State::new(
            Win::Live,
            "live stack",
            "",
            |p| p.found("FFPanePlaceholder"),
            live_views,
        )
        .scrolled("FFDock"),
    );
    states.push(
        State::new(
            Win::Live,
            "live settings",
            "",
            |p| p.found("FFLiveSettingsPanel"),
            |w| {
                live_views(w);
                w.app.global::<Shell>().set_dock_tab("settings".into());
            },
        )
        .scrolled("FFDock"),
    );
    states.push(State::new(
        Win::Live,
        "jog bar menu",
        "",
        |p| p.found("FFMenuList"),
        |w| {
            live_views(w);
            let shell = w.app.global::<Shell>();
            shell.set_jog_bar(focusforge_gui::JogBarView {
                idle: true,
                menu_open: true,
                ..shell.get_jog_bar()
            });
        },
    ));
    for (name, connected) in [("rig connected", true), ("rig failed", false)] {
        states.push(State::new(
            Win::Live,
            name,
            "",
            |p| p.draws(p.app.global::<Shell>().get_rig().status),
            move |w| {
                live_views(w);
                rig_view(w, connected);
            },
        ));
    }
    states.push(State::new(
        Win::Live,
        "readouts with a plan",
        "",
        |p| {
            let info = p.app.global::<Shell>().get_live_info();
            p.draws(info.frames) && p.draws(info.duration)
        },
        |w| {
            {
                let mut controller = w.controller.lock().unwrap();
                controller.live_edit_range(RangeField::Start, "0");
                controller.live_edit_range(RangeField::End, "12.5");
                controller.live_edit_range(RangeField::Step, "0.05");
            }
            live_views(w);
            let shell = w.app.global::<Shell>();
            shell.set_live_info(focusforge_gui::LiveInfo {
                connected: true,
                ..shell.get_live_info()
            });
        },
    ));
    states.push(State::new(
        Win::Live,
        "readouts with a plan error",
        "",
        |p| p.draws(p.app.global::<Shell>().get_live_info().plan_error),
        |w| {
            live_views(w);
            let shell = w.app.global::<Shell>();
            shell.set_live_info(focusforge_gui::LiveInfo {
                connected: true,
                frames: "".into(),
                duration: "".into(),
                plan_error: say(w, Text::new(TextKey::PlanOutsideTravel)).into(),
                ..shell.get_live_info()
            });
        },
    ));
    states.push(State::new(
        Win::Live,
        "rail refusal",
        "AppWindow::bottom-bar",
        |p| p.found("FFBottomBar::rail-row"),
        |w| {
            let refusal = Text::new(TextKey::TravelJogBack)
                .value("-12.500")
                .value("0")
                .value("100");
            let shell = w.app.global::<Shell>();
            shell.set_rail_message(say(w, refusal).into());
            shell.set_rail_tone("failure".into());
        },
    ));
    states.push(State::new(
        Win::Live,
        "stop rail",
        "AppWindow::rail-close",
        |p| p.found("FFButton"),
        |w| w.app.global::<Shell>().set_rail_close_open(true),
    ));
    states.push(State::new(
        Win::Live,
        "connection test",
        "FFConnectionTest",
        |p| {
            let say = |key| render(p.app, &Text::new(key));
            p.draws(say(TextKey::StepPositionCheck)) && p.draws(say(TextKey::FailedAtPositionCheck))
        },
        failed_rig_test,
    ));

    // The rig sheets, in a window of their own.
    let sheet = |w: &common::Headless, edit: fn(&mut focusforge_gui::rig::RigEditor)| {
        let mut controller = w.controller.lock().unwrap();
        controller.open_new_rig_profile();
        controller.edit_rig_settings(edit);
        drop(controller);
        w.pump();
    };
    states.push(State::new(
        Win::Rigs,
        "new rig profile",
        "AppWindow::rig-overlay",
        |p| p.found("FFTextField"),
        move |w| sheet(w, |_| {}),
    ));
    states.push(State::new(
        Win::Rigs,
        "grbl rail",
        "AppWindow::rig-overlay",
        |p| p.found("FFSegmented"),
        move |w| sheet(w, |editor| editor.choose_kind(Column::Rail, Some("grbl"))),
    ));
    // The profile chosen stays chosen, so this state is the window's last.
    states.push(State::new(
        Win::Rigs,
        "saved rig profile",
        "AppWindow::rig-overlay",
        |p| p.draws(p.catalog("Rig settings, button", "Test connection")),
        |w| {
            let mut controller = w.controller.lock().unwrap();
            controller
                .select_rig_profile("mill")
                .expect("the saved profile loads");
            controller.open_rig_settings();
            drop(controller);
            w.pump();
        },
    ));
    states
}

/// A list of cells for a pick-a-row dialog's column.
fn cells<'a>(rows: impl IntoIterator<Item = &'a str>) -> slint::ModelRc<slint::SharedString> {
    let rows: Vec<slint::SharedString> = rows.into_iter().map(Into::into).collect();
    slint::ModelRc::new(slint::VecModel::from(rows))
}

/// Opens a folder question: the row's draft is typed and committed, then the
/// storage view is pushed as the bridge's forward does.
fn open_folder_question(w: &common::Headless, row: StorageFolder, folder: &Path) {
    {
        let mut controller = w.controller.lock().unwrap();
        for row in [
            StorageFolder::Working,
            StorageFolder::Logs,
            StorageFolder::Crashes,
            StorageFolder::Settings,
        ] {
            controller.cancel_folder(row);
            controller.undo_folder(row);
        }
        controller.edit_folder(row, &folder.display().to_string());
        controller.commit_folder(row);
    }
    bridge::push_storage_view(&w.app, &w.controller);
    // The question's body slides in.
    common::settle_slide();
}

/// The states of the dialogs and overlays that `states` leaves out.
fn more_states() -> Vec<State> {
    use focusforge_capture_backends::FoundDevice;
    use focusforge_gui::function_registry::FunctionId;
    use focusforge_gui::images::duplicate_question_copy;
    use focusforge_gui::rig::{Column, DeviceChoice};

    let mut states = Vec::new();

    // Dialogs of the empty window.
    states.push(State::new(
        Win::Empty,
        "merge question",
        "FFMergeQuestion",
        |p| p.draws(p.app.global::<Shell>().get_merge_body()),
        |w| {
            let say = |text: &Text| render(&w.app, text);
            let side =
                |key: TextKey, name: &str, count: usize| Text::new(key).value(name).count(count);
            let copy = focusforge_gui::MergeCopy {
                title: Text::new(TextKey::MergeTitle),
                body: Text::new(TextKey::MergeBody),
                sides: [
                    side(TextKey::MergeSideSpan, "Mantis morning run", 12).value("2026-12-14"),
                    side(TextKey::MergeSide, "wl-stack", 3),
                ],
            };
            let shell = w.app.global::<Shell>();
            shell.set_merge_title(say(&copy.title).into());
            shell.set_merge_body(say(&copy.worded_body(say)).into());
            shell.set_merge_open(true);
        },
    ));
    states.push(State::new(
        Win::Empty,
        "divergence",
        "FFDivergenceWarning",
        |p| p.draws(p.app.global::<Shell>().get_divergence_body()),
        |w| {
            let names: Vec<String> = (1..=7).map(|n| format!("IMG_{n:04}.tif")).collect();
            let body = Text::new(TextKey::DivergenceMany)
                .value(names[..5].join(", "))
                .count(names.len() - 5);
            let shell = w.app.global::<Shell>();
            shell.set_divergence_body(say(w, body).into());
            shell.set_divergence_open(true);
        },
    ));
    states.push(State::new(
        Win::Empty,
        "resume list",
        "FFResumeRuns",
        |p| {
            let titles = p.app.global::<Shell>().get_resume_list_titles();
            p.draws(titles.row_data(0).unwrap_or_default())
        },
        |w| {
            let shell = w.app.global::<Shell>();
            shell.set_resume_list_titles(cells(["2026-12-15 18:57", "2026-12-14 09:30"]));
            shell.set_resume_list_keys(cells(["wl-run-a", "wl-run-b"]));
            let note = |done: &str, folder: &str| {
                say(
                    w,
                    Text::new(TextKey::ResumeListRun)
                        .value(done)
                        .value(folder)
                        .count(40),
                )
            };
            let notes = [note("12", "wl-run-a"), note("3", "wl-run-b")];
            shell.set_resume_list_notes(cells(notes.iter().map(String::as_str)));
            shell.set_resume_list_selected("wl-run-a".into());
            shell.set_resume_list_open(true);
        },
    ));
    states.push(State::new(
        Win::Empty,
        "device choice",
        "FFDeviceChoice",
        |p| {
            let notes = p.app.global::<Shell>().get_device_choice_notes();
            p.draws(notes.row_data(0).unwrap_or_default())
        },
        |w| {
            let found = |value: &str, detail: &str, automatic| FoundDevice {
                value: value.to_string(),
                detail: detail.to_string(),
                automatic,
            };
            let choice = DeviceChoice {
                column: Column::Rail,
                id: "port".to_string(),
                devices: vec![
                    found("/dev/ttyUSB0", "0403:6001 \u{b7} FT232R USB UART", true),
                    found("/dev/ttyUSB1", "", true),
                    found("/dev/ttyACM0", "2341:0043 \u{b7} Arduino Uno", false),
                ],
                selected: "/dev/ttyUSB0".to_string(),
            };
            let rows = choice.rows();
            let notes: Vec<String> = rows.iter().map(|row| say(w, row.2.clone())).collect();
            let shell = w.app.global::<Shell>();
            shell.set_device_choice_titles(cells(rows.iter().map(|row| row.0.as_str())));
            shell.set_device_choice_keys(cells(rows.iter().map(|row| row.1.as_str())));
            shell.set_device_choice_notes(cells(notes.iter().map(String::as_str)));
            shell.set_device_choice_selected(choice.selected.as_str().into());
            shell.set_device_choice_open(true);
        },
    ));
    for (id, title, context, title_words, open) in [
        (
            "test-close",
            "connection test close",
            "Connection test close dialog, title",
            "The connection test is running",
            (|shell: &Shell| shell.set_test_close_open(true)) as fn(&Shell),
        ),
        (
            "live-close",
            "capture tab close",
            "Capture tab close dialog, title",
            "A capture is running",
            |shell| shell.set_live_close_open(true),
        ),
        (
            "series-stop",
            "capture stop",
            "Capture stop dialog, title",
            "Stop the capture?",
            |shell| shell.set_series_stop_open(true),
        ),
    ] {
        states.push(State::new(
            Win::Empty,
            format!("{title} question"),
            match id {
                "test-close" => "AppWindow::test-close",
                "live-close" => "AppWindow::live-close",
                _ => "AppWindow::series-stop",
            },
            move |p| p.draws(p.catalog(context, title_words)),
            move |w| open(&w.app.global::<Shell>()),
        ));
    }
    states.push(State::new(
        Win::Empty,
        "frame-set warning, duplicates",
        "FFFrameSetWarning",
        |p| p.draws(p.app.global::<Shell>().get_frame_warning_body()),
        |w| {
            let names: Vec<String> = (1..=7).map(|n| format!("IMG_{n:04}.tif")).collect();
            frame_warning(w, duplicate_question_copy(&names));
        },
    ));
    states.push(State::new(
        Win::Empty,
        "grouping question, mixed kinds",
        "AppWindow::grouping-question",
        |p| p.draws(p.app.global::<Shell>().get_question_body()),
        |w| {
            let kinds = ["focus bracket", "burst", "focus bracket", "burst"];
            let body = focusforge_gui::overlay::grouping_body(&[3, 4, 5, 6], &kinds);
            let lines: Vec<String> = body.iter().map(|text| say(w, text.clone())).collect();
            let shell = w.app.global::<Shell>();
            shell.set_question_body(lines.join("\n").into());
            shell.set_question_project_count(4);
            shell.set_question_open(true);
        },
    ));

    // The questions about a folder change.
    for (row, id, type_name) in [
        (StorageFolder::Working, "working", "FFWorkingFolderChange"),
        (StorageFolder::Logs, "logs", "FFLogFolderChange"),
        (StorageFolder::Crashes, "crashes", "FFCrashFolderChange"),
        (StorageFolder::Settings, "settings", "FFSettingsMove"),
    ] {
        states.push(State::new(
            Win::Folders,
            format!("folder change {id}"),
            type_name,
            move |p| {
                let shell = p.app.global::<Shell>();
                shell.get_folder_change_row() == id && p.draws(shell.get_folder_change_body())
            },
            move |w| {
                open_folder_question(w, row, &scratch_folder(&format!("{id}-target")));
            },
        ));
    }
    states.push(State::new(
        Win::Folders,
        "folder change settings existing",
        "FFSettingsExisting",
        |p| {
            let shell = p.app.global::<Shell>();
            shell.get_folder_change_existing() && p.draws(shell.get_folder_change_body())
        },
        |w| {
            let held = scratch_folder("held");
            std::fs::create_dir_all(&held).expect("a folder holding settings");
            std::fs::write(held.join("settings.toml"), "").expect("a settings file");
            open_folder_question(w, StorageFolder::Settings, &held);
            w.app
                .global::<Shell>()
                .invoke_folder_change_kept("settings".into());
            std::fs::remove_dir_all(&held).expect("the folder goes again");
        },
    ));

    // Dialogs of the live stack.
    states.push(State::new(
        Win::Live,
        "driver confirm",
        "FFDriverConfirm",
        |p| p.draws(p.app.global::<Shell>().get_rig().driver_path),
        |w| {
            live_views(w);
            let shell = w.app.global::<Shell>();
            shell.set_live_stack_selected(true);
            shell.set_rig(focusforge_gui::RigView {
                driver_open: true,
                driver_path: "/opt/rig/driver".into(),
                ..shell.get_rig()
            });
        },
    ));
    states.push(State::new(
        Win::Live,
        "move warning",
        "AppWindow::move-warning",
        |p| {
            p.draws(p.catalog(
                "Rail move warning, title",
                "This rail does not know its ends",
            ))
        },
        |w| {
            live_views(w);
            let shell = w.app.global::<Shell>();
            shell.set_live_stack_selected(true);
            shell.set_jog_bar(focusforge_gui::JogBarView {
                warning_open: true,
                ..shell.get_jog_bar()
            });
        },
    ));
    states.push(State::new(
        Win::Live,
        "rig profile delete",
        "AppWindow::rig-delete-confirm",
        |p| p.draws(p.catalog("Rig profile delete dialog, body", "This cannot be undone.")),
        |w| {
            live_views(w);
            let shell = w.app.global::<Shell>();
            shell.set_live_stack_selected(true);
            shell.set_rig_editor(focusforge_gui::RigEditorView {
                name: "Lab rail".into(),
                delete_asked: true,
                ..shell.get_rig_editor()
            });
        },
    ));

    // The overlays.
    let function_search = |name: &'static str, query: &'static str| {
        State::new(
            Win::Editor,
            name,
            "FFFunctionSearch",
            move |p| {
                if query.is_empty() {
                    let brush = Text::new(FunctionId::BRUSH.entry().label);
                    p.draws(render(p.app, &brush))
                } else {
                    p.draws(p.app.global::<Shell>().get_function_search_empty_text())
                }
            },
            move |w| {
                let words: Vec<_> = FunctionId::ALL
                    .iter()
                    .map(|id| (*id, say(w, Text::new(id.entry().label))))
                    .collect();
                let mut controller = w.controller.lock().unwrap();
                controller.set_function_bar_capacity(1);
                controller.set_function_search_words(words);
                controller.open_function_search();
                controller.function_search_edited(query);
                bridge::push_editor_toolbar(&w.app, &controller);
            },
        )
    };
    states.push(function_search("function search", ""));
    states.push(function_search(
        "function search, no match",
        "wl-no-such-function",
    ));

    states.push(State::new(
        Win::Stacks,
        "projects overlay",
        "FFProjectsOverlay",
        |p| p.draws("wl-stack") && p.found("FFRecentRow"),
        |w| {
            let cards = [
                card(w, "open", "wl-stack", |c| {
                    c.opened = true;
                    c.current = true;
                    c.unsaved = true;
                    c.badge_text = "focus bracket".into();
                    c.time_span = "2026-12-14".into();
                }),
                card(w, "failed", "wl-bad-folder", |c| {
                    c.headline = say(w, Text::new(TextKey::CardStackingFailed)).into();
                    c.stage = say(w, Text::new(TextKey::CardFailedAligning)).into();
                    c.reason = "no readable frames".into();
                    c.action_label = say(w, Text::new(TextKey::CardRunAgain)).into();
                }),
                card(w, "cancelled", "wl-stopped", |c| {
                    c.headline = say(w, Text::new(TextKey::CardCancelled)).into();
                    c.stage = say(w, Text::new(TextKey::CardStoppedFusing)).into();
                    c.action_label = say(w, Text::new(TextKey::CardRunAgain)).into();
                }),
                card(w, "sources-missing", "wl-moved", |c| {
                    c.headline = say(w, Text::new(TextKey::CardSourcesMissing)).into();
                    c.reason =
                        say(w, focusforge_gui::overlay::sources_missing_sentence(3, 12)).into();
                }),
            ];
            gallery(w, cards, true);
        },
    ));
    // The stages of a stopped or failed card that no state above draws.
    let stages = [
        [
            ("cancelled", TextKey::CardStoppedDeveloping),
            ("cancelled", TextKey::CardStoppedPreparing),
            ("cancelled", TextKey::CardStoppedAligning),
        ],
        [
            ("cancelled", TextKey::CardStoppedFinishing),
            ("failed", TextKey::CardFailedSettingUp),
            ("failed", TextKey::CardFailedFusing),
        ],
        [
            ("failed", TextKey::CardFailedDeveloping),
            ("failed", TextKey::CardFailedPreparing),
            ("failed", TextKey::CardFailedWriting),
        ],
    ];
    for (n, cards) in stages.into_iter().enumerate() {
        states.push(State::new(
            Win::Stacks,
            format!("projects overlay, card stages {}", n + 1),
            "FFProjectsOverlay",
            move |p| {
                cards
                    .iter()
                    .all(|(_, key)| p.draws(render(p.app, &Text::new(*key))))
            },
            move |w| {
                let cards = cards.map(|(kind, key)| {
                    card(w, kind, "wl-stage", |c| {
                        c.headline = say(w, Text::new(TextKey::CardStackingFailed)).into();
                        c.stage = say(w, Text::new(key)).into();
                    })
                });
                gallery(w, cards, false);
            },
        ));
    }
    states.push(State::new(
        Win::Stacks,
        "projects overlay, a fusing card",
        "FFProjectsOverlay",
        |p| p.draws("wl-fusing"),
        |w| {
            let cards = [
                card(w, "open", "wl-fusing", |c| {
                    c.opened = true;
                    c.fusing = true;
                    c.fusing_fraction = 0.4;
                    c.badge_unsure = true;
                    c.badge_text = "focus bracket".into();
                }),
                card(w, "not-a-project", "wl-notes.txt", |c| {
                    c.headline = say(w, Text::new(TextKey::CardNotAProject)).into();
                    c.reason = "not a project file".into();
                }),
            ];
            gallery(w, cards, false);
        },
    ));
    states.push(State::new(
        Win::Stacks,
        "projects overlay, empty",
        "FFProjectsOverlay",
        |p| p.draws(p.app.global::<Shell>().get_gallery_note()),
        |w| gallery(w, [], false),
    ));

    // The analytics overlay.
    for (name, state, count) in [
        ("rows", "rows", 4),
        ("counting", "counting", 4),
        ("capture with a proposal", "capture", 4),
        ("waiting", "waiting", 0),
        ("no sweep", "no-sweep", 0),
        ("too few images", "rows", 1),
        ("failed", "failed", 0),
    ] {
        states.push(State::new(
            Win::Empty,
            format!("analytics {name}"),
            "FFAnalyticsOverlay",
            move |p| {
                let title = |context, words| p.draws(p.catalog(context, words));
                match (state, count) {
                    ("waiting", _) => {
                        title("Analytics overlay, empty-state title", "No stack loaded")
                    }
                    ("no-sweep", _) => {
                        title("Analytics overlay, empty-state title", "No sweep yet")
                    }
                    ("failed", _) => title("Analytics overlay, failure title", "Analysis failed"),
                    (_, 1) => title("Analytics overlay, empty-state title", "Not enough images"),
                    (_, _) => p.found("FFAnalyticsRow"),
                }
            },
            move |w| {
                let rows: Vec<focusforge_gui::AnalyticsRowView> = (1..=count)
                    .map(|n| focusforge_gui::AnalyticsRowView {
                        chip: slint::Color::from_rgb_u8(120, 120, 120),
                        name: format!("IMG_{n:04}.tif").into(),
                        mm_text: format!("{n}2.350 mm").into(),
                        fraction: 0.5,
                        count: 3,
                        value_state: "final".into(),
                        tinted: n % 2 == 0,
                    })
                    .collect();
                let segments: Vec<focusforge_gui::OverlapSegmentView> = (1..count)
                    .map(|_| focusforge_gui::OverlapSegmentView {
                        scale: 0.5,
                        has_data: true,
                        percent: "62%".into(),
                        ..Default::default()
                    })
                    .collect();
                let shell = w.app.global::<Shell>();
                shell.set_analytics_state(state.into());
                shell.set_analytics_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
                if state == "rows" || state == "counting" {
                    shell.set_analytics_segments(slint::ModelRc::new(slint::VecModel::from(
                        segments,
                    )));
                }
                if state == "capture" {
                    let range = Text::new(TextKey::AnalyticsProposedRange)
                        .value("12.350")
                        .value("14.100");
                    shell.set_analytics_proposal(say(w, range).into());
                }
                if state == "failed" {
                    shell.set_analytics_error("the sharp-area count stopped".into());
                }
                shell.set_analytics_open(true);
            },
        ));
    }

    // The loading indicator, once past the 500 ms it waits.
    states.push(State::new(
        Win::Stacks,
        "loading indicator",
        "FFLoadingIndicator",
        |p| common::loading_indicator_opacity(p.app) > 0.0,
        |w| {
            w.app.global::<Shell>().set_load_active(true);
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::ZERO);
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(700));
        },
    ));
    states.extend(panel_states());
    states
}

/// The Live stack window with its views pushed and its tab selected.
fn live_tab(w: &common::Headless) {
    live_views(w);
    w.app.global::<Shell>().set_live_stack_selected(true);
}

fn lines<const N: usize>(
    w: &common::Headless,
    texts: [Text; N],
) -> slint::ModelRc<focusforge_gui::RunSummaryLine> {
    let rows: Vec<_> = texts
        .into_iter()
        .map(|text| focusforge_gui::RunSummaryLine {
            text: say(w, text).into(),
            muted: true,
        })
        .collect();
    slint::ModelRc::new(slint::VecModel::from(rows))
}

/// A gap row of a run card: `number` in its colour, then its rail interval.
fn gap_row(number: i32, from: &str, to: &str) -> focusforge_gui::RunSummaryGap {
    focusforge_gui::RunSummaryGap {
        tag: gap_tag(number, 5),
        range: format!("{from} \u{2013} {to} mm").into(),
        ..Default::default()
    }
}

/// A row of a run card's gap list that only speaks.
fn note_row(w: &common::Headless, text: Text) -> focusforge_gui::RunSummaryGap {
    focusforge_gui::RunSummaryGap {
        heading: say(w, text).into(),
        ..Default::default()
    }
}

fn gap_tag(number: i32, gaps: usize) -> focusforge_gui::GapTag {
    let [red, green, blue] = focusforge_gui::live_stack::gap_color(number as usize - 1, gaps);
    focusforge_gui::GapTag {
        number: number.to_string().into(),
        color: slint::Color::from_rgb_u8(red, green, blue),
    }
}

fn models<T: Clone + 'static>(rows: Vec<T>) -> slint::ModelRc<T> {
    slint::ModelRc::new(slint::VecModel::from(rows))
}

/// A state of the Live stack tab's run card: `card` builds it from the
/// window's words, and the heading, the title and the first row of each list
/// must be drawn.
fn run_card_state(
    name: &'static str,
    card: fn(&common::Headless) -> focusforge_gui::LiveRunCard,
) -> State {
    State::new(
        Win::Live,
        name,
        "FFRunSummary",
        |p| {
            let card = p.app.global::<Shell>().get_live_run_card();
            p.draws(card.heading)
                && (card.title.is_empty() || p.draws(card.title))
                && card.positions.row_data(0).is_none_or(|row| p.draws(row))
                && card.gaps.row_data(0).is_none_or(|row| {
                    p.draws(if row.heading.is_empty() {
                        row.range
                    } else {
                        row.heading
                    })
                })
        },
        move |w| {
            live_tab(w);
            let shell = w.app.global::<Shell>();
            shell.set_dock_tab("images".into());
            shell.set_live_next_run_shown(false);
            shell.set_live_run_card(card(w));
        },
    )
}

/// The panel states: the run card and the shot list.
fn panel_states() -> Vec<State> {
    use focusforge_gui::LiveRunCard;

    let mut states = Vec::new();
    states.push(run_card_state("run card, gaps with a note", |w| {
        let gaps = vec![
            gap_row(1, "12.350", "12.410"),
            gap_row(2, "13.100", "13.180"),
            note_row(w, Text::new(TextKey::LiveGapTooNarrow).value("2")),
            gap_row(3, "14.020", "14.090"),
            gap_row(4, "15.300", "15.360"),
            gap_row(5, "16.700", "16.790"),
        ];
        LiveRunCard {
            heading: say(w, Text::new(TextKey::LiveLastRun)).into(),
            status_icon: "flag".into(),
            title: say(w, Text::new(TextKey::LiveGapsFound)).into(),
            lines: lines(w, [Text::new(TextKey::LiveNothingReshot)]),
            gaps: models(gaps),
            gap_lines_shown: 5,
            closing_lines: lines(w, [Text::new(TextKey::LiveGapTooNarrow).value("2")]),
            ..Default::default()
        }
    }));
    states.push(run_card_state("run card, positions of a plan", |w| {
        let outcomes = [
            (TextKey::LiveStackGapsReported, 0),
            (TextKey::LiveStackGapsRemain, 0),
            (TextKey::LiveStackGapsMissing, 12),
            (TextKey::LiveStackNoGaps, 0),
            (TextKey::LiveStackGapsClosed, 0),
            (TextKey::LiveStackAllFrames, 0),
            (TextKey::LiveStackFramesMissing, 12),
            (TextKey::LiveStackCompleted, 0),
        ];
        let count = outcomes.len();
        let positions: Vec<slint::SharedString> = outcomes
            .into_iter()
            .enumerate()
            .map(|(index, (key, missing))| {
                let line = Text::new(key)
                    .value((index + 1).to_string())
                    .value(count.to_string())
                    .count(missing);
                say(w, line).into()
            })
            .collect();
        let heading = Text::new(TextKey::LiveStackHeading).value("3");
        let gaps = vec![
            note_row(w, heading),
            gap_row(1, "12.350", "12.410"),
            gap_row(2, "13.100", "13.180"),
            note_row(w, Text::new(TextKey::LiveGapTooNarrow).value("2")),
        ];
        LiveRunCard {
            heading: say(w, Text::new(TextKey::LiveLastRun)).into(),
            status_icon: "flag".into(),
            positions: models(positions),
            gaps: models(gaps),
            gap_lines_shown: 4,
            ..Default::default()
        }
    }));
    fn reshoot_pass() -> Text {
        let found = Text::new(TextKey::LivePassGapsMissing)
            .text(Text::new(TextKey::LivePassGaps).count(4))
            .count(12);
        Text::new(TextKey::LivePassReshot)
            .value("3")
            .text(found)
            .value("12.35, 13.1, 14.02")
    }
    states.push(run_card_state("run card, re-shoot", |w| {
        let title = reshoot_pass();
        LiveRunCard {
            heading: say(w, Text::new(TextKey::Reshoot)).into(),
            status_icon: "flag".into(),
            title: say(w, title).into(),
            quiet_title: true,
            ..Default::default()
        }
    }));
    states.push(run_card_state(
        "run card, finished with gaps and missing frames",
        |w| {
            let after = Text::new(TextKey::LiveAfterPasses).count(3);
            let title = Text::new(TextKey::LiveGapsRemainMissing)
                .text(after)
                .count(12);
            let pass = reshoot_pass();
            let missing = Text::new(TextKey::LiveStillMissing).value("12.35, 13.1, 14.02");
            LiveRunCard {
                heading: say(w, Text::new(TextKey::LiveLastRun)).into(),
                status_icon: "flag".into(),
                title: say(w, title).into(),
                closing_lines: lines(
                    w,
                    [
                        Text::new(TextKey::LiveShotsDone).count(40),
                        pass,
                        Text::new(TextKey::LiveGapTooNarrow).value("2"),
                        missing,
                    ],
                ),
                ..Default::default()
            }
        },
    ));
    states.push(run_card_state("run card, turntable position", |w| {
        let title = Text::new(TextKey::LiveStackAt)
            .value("3")
            .value("12")
            .value("-120")
            .value("\u{b0}");
        LiveRunCard {
            heading: say(w, Text::new(TextKey::Turntable)).into(),
            title: say(w, title).into(),
            ..Default::default()
        }
    }));
    states.push(run_card_state("run card, stopped run", |w| {
        let title = Text::new(TextKey::LiveFramesKept).value("12").count(40);
        LiveRunCard {
            heading: say(w, Text::new(TextKey::LiveLastRun)).into(),
            title: say(w, title).into(),
            lines: lines(w, [Text::new(TextKey::LiveResumeNote)]),
            ..Default::default()
        }
    }));
    states.push(State::new(
        Win::Live,
        "shot list with a note and a warning",
        "FFDock",
        |p| {
            let shell = p.app.global::<Shell>();
            let first = shell.get_live_frames().row_data(0).unwrap_or_default();
            p.draws(shell.get_live_frames_count())
                && p.draws(shell.get_live_frames_note())
                && p.draws(first.name)
        },
        |w| {
            live_tab(w);
            let shell = w.app.global::<Shell>();
            shell.set_dock_tab("images".into());
            let shot =
                |index: i32, name: String, warning: Option<Text>| focusforge_gui::ImageRowView {
                    kind: "frame".into(),
                    index,
                    top: index as f32 * 40.0,
                    height: 40.0,
                    name: name.clone().into(),
                    full_name: name.into(),
                    time_text: format!("{}.350 mm", 12 + index).into(),
                    warning: warning.map_or_else(Default::default, |text| say(w, text).into()),
                    chip: slint::Color::from_rgb_u8(90, 160, 220),
                    ..Default::default()
                };
            let rows = vec![
                shot(0, "IMG_0001.tif".into(), None),
                shot(
                    1,
                    say(w, Text::new(TextKey::LiveShotName).value("2")),
                    Some(Text::new(TextKey::LiveNoFrameArrived).value("the camera did not answer")),
                ),
                shot(
                    2,
                    "IMG_0003.tif".into(),
                    Some(Text::new(TextKey::LiveNotAligned)),
                ),
            ];
            let flags = vec![
                models(vec![gap_tag(1, 2)]),
                models(vec![gap_tag(1, 2), gap_tag(2, 2)]),
                models(Vec::new()),
            ];
            shell.set_live_frames_content_height(rows.len() as f32 * 40.0);
            shell.set_live_frames(models(rows));
            shell.set_live_frame_flags(models(flags));
            let count = Text::new(TextKey::StepOf).value("3").value("12");
            shell.set_live_frames_count(say(w, count).into());
            let pass = Text::new(TextKey::LivePass).value("2");
            shell.set_live_frames_note(say(w, pass).into());
        },
    ));
    states.extend(toolbar_states());
    states.extend(live_settings_states());
    states.extend(menu_states());
    states
}

/// A folder row of the Storage tab as the window shows it.
fn folder_field(status: String, tone: &str, pending: bool) -> focusforge_gui::FolderFieldState {
    focusforge_gui::FolderFieldState {
        text: "/data/wl-folder".into(),
        status: status.into(),
        status_tone: tone.into(),
        pending,
        reset: 0,
    }
}

/// A row of the Input map tab with its key caps and the line under it.
fn shortcut_row(
    w: &common::Headless,
    label: TextKey,
    message: Text,
) -> focusforge_gui::ShortcutRow {
    let caps = [say(w, Text::new(TextKey::CapCtrl)), "K".to_string()];
    focusforge_gui::ShortcutRow {
        label: say(w, Text::new(label)).into(),
        chords: models(vec![focusforge_gui::ShortcutChord {
            caps: models(caps.map(Into::into).to_vec()),
        }]),
        previous: models(Vec::new()),
        binding: 0,
        state: "refused".into(),
        message: say(w, message).into(),
    }
}

/// One device field of the rig editor with the line under it.
fn device_field(
    w: &common::Headless,
    id: &str,
    note: TextKey,
    failed: bool,
    search_enabled: bool,
) -> focusforge_gui::RigFieldView {
    focusforge_gui::RigFieldView {
        id: id.into(),
        label: id.into(),
        control: "field".into(),
        has_auto: true,
        note: say(w, Text::new(note)).into(),
        note_failed: failed,
        search: true,
        search_enabled,
        ..Default::default()
    }
}

/// The rig editor with one rail column holding the device fields `notes`
/// name; each note must be drawn.
fn device_lines_state(name: &'static str, notes: [(TextKey, bool, bool); 3]) -> State {
    State::new(
        Win::Live,
        name,
        "AppWindow::rig-overlay",
        move |p| {
            notes
                .iter()
                .all(|(key, ..)| p.draws(render(p.app, &Text::new(*key))))
        },
        move |w| {
            live_tab(w);
            let fields: Vec<_> = notes
                .iter()
                .enumerate()
                .map(|(index, (key, failed, enabled))| {
                    device_field(w, &format!("device-{index}"), *key, *failed, *enabled)
                })
                .collect();
            let rail = focusforge_gui::RigColumnView {
                name: "backend".into(),
                title: say(w, Text::new(TextKey::Rail)).into(),
                number: "1".into(),
                badge: "filled".into(),
                enabled: true,
                kind: "grbl".into(),
                kind_label: "GRBL".into(),
                fields: models(fields),
                ..Default::default()
            };
            w.app
                .global::<Shell>()
                .set_rig_editor(focusforge_gui::RigEditorView {
                    open: true,
                    title: say(w, Text::new(TextKey::RigEditProfile)).into(),
                    name: "Lab rail".into(),
                    can_save: true,
                    columns: models(vec![rail]),
                    ..Default::default()
                });
        },
    )
}

/// A pull-down, popover, status line or toast opened by a `Shell` setter or
/// the controller's toggle, each drawing the words it is made of.
fn menu_states() -> Vec<State> {
    use focusforge_gui::{JogBarView, RigProfileRow, RigView};

    let mut states = vec![State::new(
        Win::Stacks,
        "sort menu",
        "",
        |p| {
            let options = p.options();
            ["Name", "Capture time"]
                .iter()
                .all(|name| options.contains(&p.catalog("Images sort menu, choice", name)))
        },
        |w| {
            w.controller.lock().unwrap().toggle_images_sort_menu();
            w.pump();
        },
    )];

    let profiles = || {
        let row = |name: &str, dot: &str, chosen| RigProfileRow {
            name: name.into(),
            dot: dot.into(),
            chosen,
        };
        models(vec![
            row("Lab rail", "connected", true),
            row("Studio rail", "idle", false),
        ])
    };
    states.push(State::new(
        Win::Live,
        "rig popover, no rig chosen",
        "",
        |p| {
            p.draws(p.catalog("Rig menu, heading", "No rig chosen"))
                && p.draws(p.catalog("Rig menu, hint", "Pick a profile, then Connect."))
                && p.draws(p.catalog("Rig menu, empty note", "No saved profiles yet"))
        },
        |w| {
            live_tab(w);
            let shell = w.app.global::<Shell>();
            shell.set_rig(RigView {
                menu_open: true,
                ..Default::default()
            });
        },
    ));
    states.push(State::new(
        Win::Live,
        "rig popover, failed rig",
        "",
        |p| {
            let rig = p.app.global::<Shell>().get_rig();
            p.draws(rig.error_message)
                && p.draws(p.catalog("Rig menu, section heading", "Profiles"))
        },
        move |w| {
            live_tab(w);
            rig_view(w, false);
            let shell = w.app.global::<Shell>();
            shell.set_rig(RigView {
                menu_open: true,
                profiles: profiles(),
                test_enabled: true,
                can_create: true,
                ..shell.get_rig()
            });
        },
    ));
    states.push(State::new(
        Win::Live,
        "rig popover, connected rig",
        "",
        |p| p.draws(p.catalog("Rig menu, connection state", "Connected")),
        move |w| {
            live_tab(w);
            rig_view(w, true);
            let shell = w.app.global::<Shell>();
            shell.set_rig(RigView {
                menu_open: true,
                profiles: profiles(),
                locked: true,
                test_enabled: true,
                can_create: true,
                ..shell.get_rig()
            });
        },
    ));

    for (name, menu_open) in [("go-to jog bar", false), ("go-to jog bar menu", true)] {
        states.push(State::new(
            Win::Live,
            name,
            "",
            move |p| {
                let go_to = p.catalog("Jog bar, mode", "Go to");
                if menu_open {
                    let options = p.options();
                    options.contains(&go_to) && options.contains(&p.catalog("Jog bar, mode", "Set"))
                } else {
                    p.draws(go_to)
                }
            },
            move |w| {
                live_tab(w);
                let shell = w.app.global::<Shell>();
                let coarse = Text::new(TextKey::JogCoarse).value("500");
                let fine = Text::new(TextKey::JogFine).value("50");
                shell.set_jog_bar(JogBarView {
                    idle: true,
                    goto_mode: true,
                    goto_available: true,
                    start_enabled: true,
                    end_enabled: true,
                    menu_open,
                    coarse_label: say(w, coarse).into(),
                    fine_label: say(w, fine).into(),
                    ..shell.get_jog_bar()
                });
            },
        ));
    }

    states.push(
        State::new(
            Win::Empty,
            "storage failures",
            "AppWindow::settings-modal",
            |p| {
                let storage = p.app.global::<Shell>().get_storage();
                [
                    &storage.working,
                    &storage.logs,
                    &storage.crashes,
                    &storage.settings,
                ]
                .iter()
                .all(|row| p.draws(row.status.clone()))
                    && p.draws(storage.status)
            },
            |w| {
                settings(w, "storage");
                let failure = |key| folder_field(say(w, Text::new(key)), "failure", false);
                w.app
                    .global::<Shell>()
                    .set_storage(focusforge_gui::StorageState {
                        working: failure(TextKey::WorkingFolderInsideCurrent),
                        logs: failure(TextKey::LogFolderUnavailable),
                        crashes: failure(TextKey::CrashFolderUnavailable),
                        settings: failure(TextKey::SettingsNotFound),
                        clear_enabled: false,
                        status: say(w, Text::new(TextKey::StorageRefused)).into(),
                        status_tone: "warning".into(),
                    });
            },
        )
        .scrolled("AppWindow::settings-modal"),
    );
    states.push(
        State::new(
            Win::Empty,
            "storage waiting for the next start",
            "AppWindow::settings-modal",
            |p| {
                let storage = p.app.global::<Shell>().get_storage();
                [
                    &storage.working,
                    &storage.logs,
                    &storage.crashes,
                    &storage.settings,
                ]
                .iter()
                .all(|row| p.draws(row.status.clone()))
                    && p.draws(storage.status)
            },
            |w| {
                settings(w, "storage");
                let pending = |key| folder_field(say(w, Text::new(key)), "warning", true);
                w.app
                    .global::<Shell>()
                    .set_storage(focusforge_gui::StorageState {
                        working: pending(TextKey::WorkingFolderPendingDelete),
                        logs: pending(TextKey::LogFolderPendingKeep),
                        crashes: pending(TextKey::CrashFolderPendingDelete),
                        settings: pending(TextKey::SettingsPendingMove),
                        clear_enabled: true,
                        status: say(w, Text::new(TextKey::CacheCleared)).into(),
                        status_tone: "success".into(),
                    });
            },
        )
        .scrolled("AppWindow::settings-modal"),
    );

    states.push(State::new(
        Win::Empty,
        "diagnostics loading",
        "FFDiagnosticsPanel",
        |p| p.draws(p.app.global::<Shell>().get_diagnostics_note()),
        |w| {
            settings(w, "diagnostics");
            let shell = w.app.global::<Shell>();
            shell.set_diagnostics_loading(true);
            shell.set_diagnostics_rows(Default::default());
            shell.set_diagnostics_note(say(w, Text::new(TextKey::ManifestCollecting)).into());
        },
    ));
    for (name, status, message, label) in [
        (
            "failed",
            "failed",
            Some(TextKey::SupportFileNotSaved),
            TextKey::SupportFileCreate,
        ),
        (
            "replacing a file",
            "existing-file",
            Some(TextKey::SupportFileReplaces),
            TextKey::Replace,
        ),
        (
            "saved",
            "written",
            Some(TextKey::SupportFileSaved),
            TextKey::SupportFileCreate,
        ),
        ("writing", "writing", None, TextKey::SupportFileWriting),
    ] {
        states.push(State::new(
            Win::Empty,
            format!("diagnostics {name}"),
            "FFDiagnosticsPanel",
            |p| {
                let shell = p.app.global::<Shell>();
                let message = shell.get_diagnostics_message();
                p.draws(shell.get_diagnostics_primary_label())
                    && (message.is_empty() || p.draws(message))
                    && p.draws(
                        shell
                            .get_diagnostics_rows()
                            .row_data(0)
                            .unwrap_or_default()
                            .value,
                    )
            },
            move |w| {
                settings(w, "diagnostics");
                let shell = w.app.global::<Shell>();
                let size = Text::new(TextKey::ManifestPrivateData).value("1.5 MiB");
                shell.set_diagnostics_rows(models(vec![focusforge_gui::FFManifestRow {
                    name: "adapter.json".into(),
                    value: say(w, size).into(),
                    not_redacted: true,
                }]));
                shell.set_diagnostics_status(status.into());
                shell.set_diagnostics_busy(status == "writing");
                shell.set_diagnostics_message(
                    message
                        .map_or_else(String::new, |key| say(w, Text::new(key)))
                        .into(),
                );
                shell.set_diagnostics_primary_label(say(w, Text::new(label)).into());
            },
        ));
    }

    states.push(
        State::new(
            Win::Empty,
            "shortcut conflict",
            "FFInputMapTab",
            |p| {
                let areas = p.app.global::<Shell>().get_shortcut_areas();
                let rows = areas.row_data(0).map(|area| area.rows).expect("one area");
                (0..rows.row_count()).all(|index| p.draws(rows.row_data(index).unwrap().message))
            },
            |w| {
                settings(w, "input-map");
                let holder = say(w, Text::new(TextKey::ShortcutOpenProject));
                let chord = format!("{} + K", say(w, Text::new(TextKey::CapCtrl)));
                let taken = Text::new(TextKey::ShortcutTaken).value(chord).value(holder);
                let rows = vec![
                    shortcut_row(w, TextKey::ShortcutNewProject, taken),
                    shortcut_row(
                        w,
                        TextKey::ShortcutCloseProject,
                        Text::new(TextKey::ShortcutSpaceRefused),
                    ),
                    shortcut_row(
                        w,
                        TextKey::ShortcutClosePanel,
                        Text::new(TextKey::ShortcutKeyRefused),
                    ),
                ];
                let area = focusforge_gui::ShortcutArea {
                    heading: say(w, Text::new(TextKey::ShortcutAreaGeneral)).into(),
                    rows: models(rows),
                };
                let shell = w.app.global::<Shell>();
                shell.set_shortcut_areas(models(vec![area]));
            },
        )
        .scrolled("AppWindow::settings-modal"),
    );
    states.push(
        State::new(
            Win::Empty,
            "refused memory limit",
            "FFPerformanceTab",
            |p| p.draws(p.app.global::<Shell>().get_performance().host_cap.limit),
            |w| {
                settings(w, "performance");
                let shell = w.app.global::<Shell>();
                let limit = Text::new(TextKey::MemoryMaxPossible).value("16.0 GiB");
                let cap = |cap: focusforge_gui::PerformanceCap| focusforge_gui::PerformanceCap {
                    text: "999".into(),
                    invalid: true,
                    limit: say(w, limit.clone()).into(),
                    ..cap
                };
                let state = shell.get_performance();
                shell.set_performance(focusforge_gui::PerformanceState {
                    host_cap: cap(state.host_cap.clone()),
                    vram_cap: cap(state.vram_cap.clone()),
                    ..state
                });
            },
        )
        .scrolled("AppWindow::settings-modal"),
    );

    states.push(State::new(
        Win::Empty,
        "update toast",
        "",
        |p| {
            let shell = p.app.global::<Shell>();
            p.draws(shell.get_toast_title())
                && p.draws(p.catalog("Notification toast, link", "Open download page"))
        },
        |w| {
            let title = Text::new(TextKey::UpdateAvailable).value("999.0.0");
            let shell = w.app.global::<Shell>();
            shell.set_toast_id(1);
            shell.set_toast_kind("info".into());
            shell.set_toast_title(say(w, title).into());
            shell.set_toast_action("download".into());
            shell.set_toast_open(true);
        },
    ));

    states.push(device_lines_state(
        "rig editor device lines",
        [
            (TextKey::SearchNoDevice, false, true),
            (TextKey::DeviceLocked, false, false),
            (TextKey::DeviceWait, false, false),
        ],
    ));
    states.push(device_lines_state(
        "rig editor device failures",
        [
            (TextKey::SearchFailed, true, true),
            (TextKey::SearchNoBluetooth, true, true),
            (TextKey::SearchSeveralRails, false, true),
        ],
    ));
    states.push(device_lines_state(
        "rig editor device searches",
        [
            (TextKey::SearchStopped, false, true),
            (TextKey::SearchNoRailSwitchOn, false, true),
            (TextKey::SearchNoRailPlugIn, false, true),
        ],
    ));
    states
}

/// The toolbars, the bottom bar and the stage card in their run states.
fn toolbar_states() -> Vec<State> {
    let mut states = Vec::new();
    for (state, id) in [
        ("running", "pause-button"),
        ("queued", "cancel-button"),
        ("cancelling", "cancelling-button"),
        ("failed", "retry-button"),
    ] {
        states.push(State::new(
            Win::Stacks,
            format!("toolbar {state}"),
            "AppWindow::toolbar",
            move |p| p.found(&format!("FFToolbar::{id}")),
            move |w| w.app.global::<Shell>().set_toolbar_run_state(state.into()),
        ));
    }
    for (state, id, reason) in [
        ("running", "capture-pause-button", None),
        ("paused", "capture-resume-button", None),
        ("stopping", "capture-stopping-button", None),
        (
            "resumable",
            "capture-resume-button",
            Some(TextKey::StartConnectRig),
        ),
        ("idle", "start-capture-button", Some(TextKey::StartSetRange)),
    ] {
        states.push(State::new(
            Win::Live,
            format!("capture toolbar {state}"),
            "AppWindow::toolbar",
            move |p| {
                // Resume's reason, when it has one, takes the line before Start's.
                let shell = p.app.global::<Shell>();
                let reason = Some(shell.get_capture_resume_reason())
                    .filter(|resume| !resume.is_empty())
                    .unwrap_or_else(|| shell.get_start_capture_reason());
                p.found(&format!("FFToolbar::{id}")) && (reason.is_empty() || p.draws(reason))
            },
            move |w| {
                live_tab(w);
                let shell = w.app.global::<Shell>();
                shell.set_toolbar_run_state(state.into());
                let reason = reason.map_or_else(String::new, |key| say(w, Text::new(key)));
                shell.set_capture_resume_reason(reason.clone().into());
                shell.set_start_capture_reason(reason.into());
            },
        ));
    }
    states.push(State::new(
        Win::Live,
        "capture toolbar idle, start refused",
        "AppWindow::toolbar",
        |p| p.draws(p.app.global::<Shell>().get_capture_error()),
        |w| {
            live_tab(w);
            let shell = w.app.global::<Shell>();
            shell.set_toolbar_run_state("idle".into());
            let error = Text::new(TextKey::StartDeviceNotResponding);
            shell.set_capture_error(say(w, error).into());
        },
    ));
    for (name, key) in [
        ("preparing", TextKey::StageCardPreparing),
        ("alignment reused", TextKey::StageCardAligned),
    ] {
        states.push(State::new(
            Win::Stacks,
            format!("stage card {name}"),
            "",
            |p| p.draws(p.app.global::<Shell>().get_stage_card_title()),
            move |w| {
                let shell = w.app.global::<Shell>();
                shell.set_project_loaded(true);
                shell.set_stage_card_title(say(w, Text::new(key)).into());
            },
        ));
    }
    states.push(State::new(
        Win::Live,
        "bottom bar, re-shoot pass",
        "AppWindow::bottom-bar",
        |p| {
            let shell = p.app.global::<Shell>();
            p.draws(shell.get_step_text())
        },
        |w| {
            live_tab(w);
            let shell = w.app.global::<Shell>();
            let step = Text::new(TextKey::LiveReshootShot)
                .value("2")
                .value("3")
                .value("12");
            shell.set_stage_word(say(w, Text::new(TextKey::LiveChecking)).into());
            shell.set_step_text(say(w, step).into());
            shell.set_bar_fraction(0.25);
            shell.set_bar_tone("running".into());
        },
    ));
    states
}

/// A state of the Live stack tab's settings: `edit` changes what the tab
/// pushed, and every text `shows` names must be drawn.
fn live_settings_state(
    name: &'static str,
    shows: fn(&focusforge_gui::LiveSettings) -> Vec<slint::SharedString>,
    edit: fn(&common::Headless, &mut focusforge_gui::LiveSettings),
) -> State {
    State::new(
        Win::Live,
        name,
        "FFLiveSettingsPanel",
        move |p| {
            let settings = p.app.global::<Shell>().get_live_settings();
            let words = shows(&settings);
            !words.is_empty() && words.into_iter().all(|text| p.draws(text))
        },
        move |w| {
            live_tab(w);
            let shell = w.app.global::<Shell>();
            shell.set_dock_tab("settings".into());
            let mut settings = shell.get_live_settings();
            edit(w, &mut settings);
            shell.set_live_settings(settings);
            // The card's rows slide in.
            common::settle_slide();
        },
    )
    .scrolled("FFDock")
}

fn range_field(text: &str) -> focusforge_gui::LiveRangeField {
    focusforge_gui::LiveRangeField {
        text: text.into(),
        invalid: false,
    }
}

/// The Find range card on a rig that can sweep, in `state`.
fn find_range(state: &str) -> focusforge_gui::LiveFindRange {
    focusforge_gui::LiveFindRange {
        available: true,
        open: true,
        state: state.into(),
        from: range_field("0"),
        to: range_field("12.5"),
        step: range_field("0.5"),
        search_enabled: state == "idle",
        ..Default::default()
    }
}

fn live_settings_states() -> Vec<State> {
    use focusforge_capture::second_axis::SECOND_AXIS_PARAMS;

    vec![
        live_settings_state(
            "find range searching",
            |s| vec![s.find_range.swept.clone()],
            |w, s| {
                let text = Text::new(TextKey::SweepSearching).value("5").value("12");
                s.find_range = focusforge_gui::LiveFindRange {
                    swept: say(w, text).into(),
                    fraction: 5.0 / 12.0,
                    ..find_range("running")
                };
            },
        ),
        live_settings_state(
            "find range proposed",
            |s| {
                let find = &s.find_range;
                vec![
                    find.swept.clone(),
                    find.subject.clone(),
                    find.proposal.clone(),
                ]
            },
            |w, s| {
                let swept = Text::new(TextKey::SweepSearching).value("12").value("12");
                let subject = Text::new(TextKey::SweepSubjectPositions).count(7);
                s.find_range = focusforge_gui::LiveFindRange {
                    swept: say(w, swept).into(),
                    fraction: 1.0,
                    subject: say(w, subject).into(),
                    proposal: "12.350 \u{2192} 14.100 mm".into(),
                    ..find_range("proposed")
                };
            },
        ),
        live_settings_state(
            "find range refused, subject past the span",
            |s| vec![s.find_range.swept.clone(), s.find_range.error.clone()],
            |w, s| {
                let swept = Text::new(TextKey::SweepSearching).value("12").value("12");
                let error = Text::new(TextKey::SweepSubjectPastSpan).value("12.350");
                s.find_range = focusforge_gui::LiveFindRange {
                    swept: say(w, swept).into(),
                    fraction: 1.0,
                    error: say(w, error).into(),
                    ..find_range("refused")
                };
            },
        ),
        live_settings_state(
            "find range refused, no subject",
            |s| vec![s.find_range.error.clone()],
            |w, s| {
                s.find_range = focusforge_gui::LiveFindRange {
                    error: say(w, Text::new(TextKey::SweepNoSubject)).into(),
                    ..find_range("refused")
                };
            },
        ),
        live_settings_state(
            "find range greyed",
            |s| vec![s.find_range.refusal.clone()],
            |w, s| {
                s.find_range = focusforge_gui::LiveFindRange {
                    available: false,
                    open: false,
                    refusal: say(w, Text::new(TextKey::FindNeedsFrames)).into(),
                    ..Default::default()
                };
            },
        ),
        live_settings_state(
            "turntable with an error",
            |s| {
                let table = &s.turntable;
                vec![
                    table.caption.clone(),
                    table.error.clone(),
                    table.count.label.clone(),
                ]
            },
            |w, s| {
                let unit = "\u{b0}";
                let travel = Text::new(TextKey::TravelSpan)
                    .value("\u{2212}360")
                    .value("360")
                    .value(unit);
                let error = Text::new(TextKey::TurntableOutOfTravel)
                    .value("400")
                    .value(unit)
                    .value("\u{2212}360")
                    .value("360");
                let texts = w.app.global::<focusforge_gui::ParamTexts>();
                let field = |index: usize, text: &str, invalid| {
                    let desc = &SECOND_AXIS_PARAMS[index];
                    focusforge_gui::LiveTurntableField {
                        id: desc.id.as_str().into(),
                        label: texts.invoke_label(
                            focusforge_gui::param_texts::CAPTURE_SECOND_AXIS.into(),
                            desc.id.as_str().into(),
                            desc.label.as_str().into(),
                        ),
                        text: text.into(),
                        invalid,
                    }
                };
                s.turntable = focusforge_gui::LiveTurntable {
                    shown: true,
                    caption: say(w, travel).into(),
                    unit: unit.into(),
                    start: field(0, "0", false),
                    step: field(1, "120", true),
                    count: field(2, "4", true),
                    stacks_at: "0, 120, 240, 360".into(),
                    error: say(w, error).into(),
                };
            },
        ),
        State::new(
            Win::Live,
            "timing error",
            "FFLiveSettingsPanel",
            |p| {
                let rows = p.app.global::<Shell>().get_live_settings().timing;
                let error = rows
                    .iter()
                    .map(|row| row.error)
                    .find(|error| !error.is_empty());
                error.is_some_and(|error| p.draws(error))
            },
            |w| {
                let id = "settle_s";
                w.controller.lock().unwrap().live_edit_timing(id, "-1");
                live_tab(w);
                w.app.global::<Shell>().set_dock_tab("settings".into());
                // The controller keeps a valid entry for the states after.
                w.controller.lock().unwrap().live_edit_timing(id, "1");
            },
        )
        .scrolled("FFDock"),
        live_settings_state(
            "output folder note",
            |s| vec![s.output_folder_note.clone()],
            |w, s| {
                s.output_folder = "/home/wl/captures/session".into();
                s.output_folder_note = say(w, Text::new(TextKey::CreatedAtStart)).into();
            },
        ),
    ]
}

/// A gallery card of `kind` for the project `name`; `edit` sets the rest.
fn card(
    w: &common::Headless,
    kind: &str,
    name: &str,
    edit: impl FnOnce(&mut focusforge_gui::ProjectCardView),
) -> focusforge_gui::ProjectCardView {
    let meta = [
        Text::new(TextKey::CardFrames).count(12),
        Text::new(TextKey::CardCheckpoints).count(2),
    ];
    let mut card = focusforge_gui::ProjectCardView {
        kind: kind.into(),
        project_name: name.into(),
        meta_text: render_line(&w.app, &meta).into(),
        ..Default::default()
    };
    edit(&mut card);
    card
}

/// The projects overlay over `cards` laid out two to a row, with Recent rows
/// of today, yesterday and an older day when `recent`, the notes under them.
fn gallery<const N: usize>(
    w: &common::Headless,
    mut cards: [focusforge_gui::ProjectCardView; N],
    recent: bool,
) {
    use focusforge_gui::overlay::{CARD_GAP, CARD_HEIGHT, CARD_WIDTH};

    let (shell, rows) = (w.app.global::<Shell>(), N.div_ceil(2) as f32);
    for (i, card) in cards.iter_mut().enumerate() {
        card.x = (i % 2) as f32 * (CARD_WIDTH + CARD_GAP);
        card.y = (i / 2) as f32 * (CARD_HEIGHT + CARD_GAP);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a clock past 1970")
        .as_secs() as i64;
    let recent_rows: Vec<focusforge_gui::RecentRowView> = if recent {
        [("wl-today", 0), ("wl-yesterday", 1), ("wl-older", 9)]
            .into_iter()
            .map(|(name, days)| focusforge_gui::RecentRowView {
                name: name.into(),
                folder: "/home/wl".into(),
                date_text: say(
                    w,
                    focusforge_gui::recent::format_date(now - days * 86_400, now),
                )
                .into(),
            })
            .collect()
    } else {
        Vec::new()
    };
    shell.set_project_loaded(true);
    shell.set_gallery_heading(say(w, w.controller.lock().unwrap().gallery_heading()).into());
    shell.set_gallery_count_text(w.controller.lock().unwrap().gallery_count_text().into());
    shell.set_gallery_note(say(w, Text::new(TextKey::GalleryNotOpened).count(3)).into());
    shell.set_gallery_notice(
        say(
            w,
            Text::new(TextKey::SplitHowToMerge)
                .value("wl-folder")
                .count(2),
        )
        .into(),
    );
    shell.set_gallery_content_height(rows * CARD_HEIGHT + (rows - 1.0).max(0.0) * CARD_GAP);
    shell.set_project_cards(slint::ModelRc::new(slint::VecModel::from(Vec::from(cards))));
    shell.set_recent_rows(slint::ModelRc::new(slint::VecModel::from(recent_rows)));
    shell.set_projects_overlay_open(true);
}

/// A folder of this test's own under the system's temporary folder.
fn scratch_folder(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "wl-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ))
}

fn walk_states(code: &'static str, states: Vec<State>) -> Walk {
    common::init_window_backend();
    window_language::apply(Some(code));
    let dirs = temp_dirs(code);
    let mut walk = Walk::new(code);
    let mut window: Option<(Win, common::Headless)> = None;
    for state in states {
        if window.as_ref().is_none_or(|(win, _)| *win != state.window) {
            drop(window.take());
            window = Some((state.window, build(state.window, code, &dirs)));
        }
        let (_, open) = window.as_ref().expect("a window for the state");
        walk.state(open, &state);
    }
    walk
}

fn walk_texts_fit(code: &'static str, states: Vec<State>) {
    walk_states(code, states).finish();
}

/// The dialogs and overlays of [`more_states`] and the comparison window.
fn walk_more(code: &'static str) {
    let mut walk = walk_states(code, more_states());
    walk.comparison_window();
    walk.finish();
}

// tier: mantis-64; layer: GUI view
#[test]
fn texts_fit_in_english() {
    walk_texts_fit("en", states());
}

// tier: mantis-64; layer: GUI view
#[test]
fn texts_fit_in_german() {
    walk_texts_fit("de", states());
}

// tier: mantis-64; layer: GUI view
#[test]
fn texts_fit_in_french() {
    walk_texts_fit("fr", states());
}

// tier: mantis-64; layer: GUI view
#[test]
fn texts_fit_in_spanish() {
    walk_texts_fit("es", states());
}

// tier: mantis-64; layer: GUI view
#[test]
fn texts_fit_in_italian() {
    walk_texts_fit("it", states());
}

// tier: mantis-64; layer: GUI view
#[test]
fn texts_fit_in_the_pseudo_language() {
    walk_texts_fit("qps", states());
}

// tier: mantis-64; layer: GUI view
#[test]
fn dialogs_and_overlays_fit_in_german() {
    walk_more("de");
}

// tier: mantis-64; layer: GUI view
#[test]
fn dialogs_and_overlays_fit_in_french() {
    walk_more("fr");
}

// tier: mantis-64; layer: GUI view
#[test]
fn dialogs_and_overlays_fit_in_spanish() {
    walk_more("es");
}

// tier: mantis-64; layer: GUI view
#[test]
fn dialogs_and_overlays_fit_in_italian() {
    walk_more("it");
}

// tier: mantis-64; layer: GUI view
#[test]
fn dialogs_and_overlays_fit_in_english() {
    walk_more("en");
}

// tier: mantis-64; layer: GUI view
#[test]
fn dialogs_and_overlays_fit_in_the_pseudo_language() {
    walk_more("qps");
}

// tier: synthetic; layer: GUI view
#[test]
fn tests_force_english() {
    let headless = common::headless(AppController::new());

    let note = common::label(&headless.app, "FFDock::no-project-note");
    assert_eq!(note, "No project open.");
}

/// Every key's English for sample values: `(key, values, count, expected)`.
/// Counted keys appear once per plural branch.
fn english_table() -> Vec<(TextKey, &'static [&'static str], usize, &'static str)> {
    use TextKey::*;
    vec![
        (Plain, &["Mantis"], 0, "Mantis"),
        (SourceSave, &[], 0, "Save"),
        (SourceImport, &[], 0, "Import"),
        (SourceStartup, &[], 0, "Startup"),
        (CrashReports, &[], 1, "1 crash report"),
        (CrashReports, &[], 3, "3 crash reports"),
        (SetupFailed, &[], 0, "Setup failed"),
        (AlignmentFailed, &[], 0, "Alignment failed"),
        (FusionFailed, &[], 0, "Fusion failed"),
        (FusingFailed, &[], 0, "Fusing failed"),
        (DevelopingFailed, &[], 0, "Developing failed"),
        (PreparingFailed, &[], 0, "Preparing failed"),
        (WritingFailed, &[], 0, "Writing failed"),
        (SaveFailed, &[], 0, "Save failed"),
        (
            FrameUnreadable,
            &["02.tif"],
            0,
            "02.tif can't be read. It may be damaged or changed.",
        ),
        (RunNotStarted, &[], 0, "The run could not start."),
        (
            StoppedWhileAlignment,
            &[],
            0,
            "The run stopped during alignment.",
        ),
        (StoppedWhileFusing, &[], 0, "The run stopped while fusing."),
        (
            StoppedWhileDeveloping,
            &[],
            0,
            "The run stopped while developing.",
        ),
        (
            StoppedWhilePreparing,
            &[],
            0,
            "The run stopped while preparing.",
        ),
        (
            StoppedWhileWriting,
            &[],
            0,
            "The run stopped while writing.",
        ),
        (
            WorkingFolderDiskFull,
            &[],
            0,
            "The disk that holds the working folder is full.",
        ),
        (FramesNotAligned, &[], 1, "1 frame not aligned"),
        (FramesNotAligned, &[], 4, "4 frames not aligned"),
        (NoImagesToAdd, &[], 0, "No TIFF, JPEG or RAW images to add"),
        (
            CannotMixRawJpeg,
            &[],
            0,
            "Cannot mix camera RAW and JPEG in one stack",
        ),
        (
            CannotMixRawTiff,
            &[],
            0,
            "Cannot mix camera RAW and TIFF in one stack",
        ),
        (
            CannotMixJpegTiff,
            &[],
            0,
            "Cannot mix JPEG and TIFF in one stack",
        ),
        (
            CannotMixRawJpegTiff,
            &[],
            0,
            "Cannot mix camera RAW, JPEG and TIFF in one stack",
        ),
        (SwitchToStacking, &[], 0, "Switch to Stacking to add images"),
        (
            AddingWaitsForRun,
            &[],
            0,
            "Adding images waits for the run to finish",
        ),
        (
            StillCheckingImages,
            &[],
            0,
            "Still checking the last images added",
        ),
        (
            PreviewFrameNotAligned,
            &[],
            0,
            "A frame could not be aligned",
        ),
        (
            PreviewShowsUnaligned,
            &[],
            0,
            "The preview shows it unaligned. The final stack aligns it again.",
        ),
        (PreviewSlower, &[], 0, "Preview is slower now"),
        (
            GraphicsCardStopped,
            &[],
            0,
            "The graphics card stopped responding or ran out of memory. The capture goes on.",
        ),
        (PreviewNotUpdated, &[], 0, "Preview not updated"),
        (
            GraphicsOutOfMemory,
            &[],
            0,
            "The graphics card ran out of memory. The image shown may be out of date; your edits are kept.",
        ),
        (LowDiskSpace, &[], 0, "Low disk space"),
        (
            LowDiskSpaceDetail,
            &["/scratch", "1.5", "4.0"],
            0,
            "/scratch has 1.5 GB free, 4.0 GB needed. Switching frames will be slower.",
        ),
        (MemoryLimitTooSmall, &[], 0, "Memory limit too small"),
        (
            MemoryLimitAdvice,
            &["2 GB"],
            0,
            "The memory limit (2 GB) is too small for this project. Raise it in Settings \u{203a} \
             Performance.",
        ),
        (FramesNotReopened, &[], 0, "Frames not reopened"),
        (
            FramesNotReopenedCause,
            &["no such file"],
            0,
            "The frames couldn't be reopened: no such file.",
        ),
        (FramesNotUsed, &[], 0, "Some frames were not used"),
        (Rejected, &["a.cr3: late"], 0, "a.cr3: late."),
        (
            RejectedMany,
            &["a.cr3: late", "3"],
            0,
            "a.cr3: late. 3 files so far.",
        ),
        (
            RejectedOlder,
            &["a.cr3: late"],
            1,
            "a.cr3: late. 1 older file is ignored.",
        ),
        (
            RejectedOlder,
            &["a.cr3: late"],
            2,
            "a.cr3: late. 2 older files are ignored.",
        ),
        (
            RejectedManyOlder,
            &["a.cr3: late", "3"],
            1,
            "a.cr3: late. 1 older file is ignored. 3 files so far.",
        ),
        (
            RejectedManyOlder,
            &["a.cr3: late", "3"],
            2,
            "a.cr3: late. 2 older files are ignored. 3 files so far.",
        ),
        (
            RejectedNoTime,
            &["a.cr3"],
            0,
            "a.cr3: no capture time in the file.",
        ),
        (
            RejectedNoTimeMany,
            &["a.cr3", "3"],
            0,
            "a.cr3: no capture time in the file. 3 files so far.",
        ),
        (
            RejectedNoTimeOlder,
            &["a.cr3"],
            1,
            "a.cr3: no capture time in the file. 1 older file is ignored.",
        ),
        (
            RejectedNoTimeOlder,
            &["a.cr3"],
            2,
            "a.cr3: no capture time in the file. 2 older files are ignored.",
        ),
        (
            RejectedNoTimeManyOlder,
            &["a.cr3", "3"],
            1,
            "a.cr3: no capture time in the file. 1 older file is ignored. 3 files so far.",
        ),
        (
            RejectedNoTimeManyOlder,
            &["a.cr3", "3"],
            2,
            "a.cr3: no capture time in the file. 2 older files are ignored. 3 files so far.",
        ),
        (CaptureFailed, &[], 0, "Capture failed"),
        (CaptureFinished, &[], 0, "Capture finished"),
        (OpenedAsProjects, &[], 1, "Opened as 1 project"),
        (OpenedAsProjects, &[], 2, "Opened as 2 projects"),
        (
            SplitHowToMerge,
            &["shoot"],
            1,
            "shoot holds 1 stack, each opened as its own project. Drag a card onto another to \
             merge them.",
        ),
        (
            SplitHowToMerge,
            &["shoot"],
            2,
            "shoot holds 2 stacks, each opened as its own project. Drag a card onto another to \
             merge them.",
        ),
        (ImagesSkipped, &[], 0, "Some images were skipped"),
        (
            SubfoldersSkipped,
            &["notes"],
            1,
            "1 subfolder skipped: notes",
        ),
        (
            SubfoldersSkipped,
            &["a, b"],
            2,
            "2 subfolders skipped: a, b",
        ),
        (BrightnessNotMatched, &[], 0, "Brightness not fully matched"),
        (
            BrightnessFrame,
            &["02.tif"],
            0,
            "02.tif could not be brought to the same brightness as the other frames.",
        ),
        (ProcessingNotice, &[], 0, "Processing notice"),
        (
            CouldNotSave,
            &["a.ffp", "disk full"],
            0,
            "Couldn't save a.ffp: disk full",
        ),
        (
            UpdateAvailable,
            &["9.1.0"],
            0,
            "FocusForge 9.1.0 is available",
        ),
        (CrashReportsUnavailable, &[], 0, "Crash reports unavailable"),
        (
            CrashReportsUnreadable,
            &[],
            0,
            "Earlier crash reports can't be read.",
        ),
        (LastSessionCrashed, &[], 0, "Last session crashed"),
        (
            StoppedUnexpectedly,
            &[],
            0,
            "FocusForge stopped unexpectedly last time.",
        ),
        (RefusedNoFrames, &[], 0, "No frames here"),
        (RefusedFolder, &[], 0, "This folder cannot be read"),
        (RefusedProject, &[], 0, "This project cannot be opened"),
        (RefusedNotOneStack, &[], 0, "These images are not one stack"),
        (RefusedFrames, &[], 0, "These frames cannot be read"),
        (
            NoReadableFrames,
            &[],
            0,
            "No TIFF, JPEG or RAW images in this folder.",
        ),
        (
            NotAStackOrProject,
            &[],
            0,
            "Not a stack folder or a FocusForge project.",
        ),
        (
            SeveralFolders,
            &[],
            0,
            "These files are in different folders. A stack's frames share one folder.",
        ),
        (
            MixedRawJpeg,
            &[],
            0,
            "These files mix camera RAW and JPEG. A stack is one kind of file.",
        ),
        (
            MixedRawTiff,
            &[],
            0,
            "These files mix camera RAW and TIFF. A stack is one kind of file.",
        ),
        (
            MixedJpegTiff,
            &[],
            0,
            "These files mix JPEG and TIFF. A stack is one kind of file.",
        ),
        (
            MixedRawJpegTiff,
            &[],
            0,
            "These files mix camera RAW, JPEG and TIFF. A stack is one kind of file.",
        ),
        (
            ProjectNotAProject,
            &[],
            0,
            "This file is not a FocusForge project.",
        ),
        (ProjectIncomplete, &[], 0, "The project file is incomplete."),
        (
            ProjectIo,
            &["no such file"],
            0,
            "The project file can't be read: no such file",
        ),
        (ProjectDamaged, &[], 0, "The project file is damaged."),
        (
            FrameBigTiff,
            &["02.tif"],
            0,
            "02.tif is a BigTIFF file, which FocusForge cannot read. Save the frames as standard \
             TIFF and open them again.",
        ),
        (
            FrameLayout,
            &["02.tif"],
            0,
            "02.tif uses a TIFF layout FocusForge cannot read. Save the frames as standard 8- or \
             16-bit TIFF and open them again.",
        ),
        (
            FrameNotTiff,
            &["02.tif"],
            0,
            "02.tif is not a TIFF file, though its name says so.",
        ),
        (
            FrameIo,
            &["02.tif", "no such file"],
            0,
            "02.tif could not be read: no such file.",
        ),
        (FrameDamaged, &["02.tif"], 0, "02.tif is damaged."),
        (
            ShortcutsNotToml,
            &["settings", "bad key"],
            0,
            "settings: could not parse as TOML: bad key",
        ),
        (
            ShortcutsUnreadable,
            &["settings", "no such file"],
            0,
            "settings: could not be read: no such file",
        ),
        (
            ShortcutsUnknownTrigger,
            &["settings", "3", "\"x\""],
            0,
            "settings:3: unknown trigger \"x\"",
        ),
        (
            ShortcutsUnknownAction,
            &["settings", "3", "\"x\""],
            0,
            "settings:3: unknown action \"x\"",
        ),
        (
            ShortcutsDuplicate,
            &["settings", "9", "\"x\"", "2"],
            0,
            "settings:9: trigger \"x\" duplicates the one already read at line 2",
        ),
        (
            ShortcutsNotSaved,
            &["settings", "disk full"],
            0,
            "settings: could not be saved: disk full",
        ),
        (DefaultShortcuts, &[], 0, "Default shortcuts."),
        (ShortcutsChanged, &[], 1, "1 shortcut changed."),
        (ShortcutsChanged, &[], 3, "3 shortcuts changed."),
        (
            PaneCheckpointSourcesUnavailable,
            &[],
            0,
            "Cannot show this checkpoint \u{2014} these frames are missing or changed:",
        ),
        (
            PaneCheckpointUnavailable,
            &[],
            0,
            "Cannot show this checkpoint.",
        ),
        (PaneFrameUnavailable, &[], 0, "Cannot show this frame:"),
        (PaneCheckpointNamed, &[], 0, "Cannot show this checkpoint:"),
        (
            ExportNotSaved,
            &["out.tif", "permission denied"],
            0,
            "Can't save out.tif: permission denied",
        ),
        (
            ExportTooLarge,
            &["JPEG", "65,535", "70,000", "40,000"],
            0,
            "JPEG can't be bigger than 65,535 pixels on a side. This image is 70,000 \u{d7} 40,000.",
        ),
        (
            ExportExtraChannels,
            &[],
            0,
            "PNG and JPEG can't save this image's extra channels. Use TIFF.",
        ),
        (
            ExportDngNeedsRaw,
            &[],
            0,
            "DNG needs a project stacked from camera RAW files; this one was stacked from TIFF \
             or JPEG images.",
        ),
        (
            ExportDngColour,
            &[],
            0,
            "DNG can't hold this image's colour.",
        ),
        (
            ExportSettingsInvalid,
            &["quality is 0"],
            0,
            "Some export settings aren't valid: quality is 0.",
        ),
        (ExportFailed, &[], 0, "Can't export this image."),
        (
            DivergenceOne,
            &["02.tif"],
            0,
            "02.tif could not be aligned and was fused as it is.",
        ),
        (
            DivergenceSeveral,
            &["01.tif, 02.tif", "03.tif"],
            0,
            "01.tif, 02.tif and 03.tif could not be aligned and were fused as they are.",
        ),
        (
            DivergenceMany,
            &["01.tif, 02.tif"],
            1,
            "01.tif, 02.tif and 1 more could not be aligned and were fused as they are.",
        ),
        (
            DivergenceMany,
            &["01.tif, 02.tif"],
            3,
            "01.tif, 02.tif and 3 more could not be aligned and were fused as they are.",
        ),
        (CapCtrl, &[], 0, "Ctrl"),
        (CapShift, &[], 0, "Shift"),
        (CapAlt, &[], 0, "Alt"),
        (CapSpace, &[], 0, "Space"),
        (CapEsc, &[], 0, "Esc"),
        (CapWheel, &[], 0, "Wheel"),
        (CapClick, &[], 0, "Click"),
        (CapDrag, &[], 0, "Drag"),
        (CapMiddleClick, &[], 0, "Middle Click"),
        (CapMiddleDrag, &[], 0, "Middle Drag"),
        (CapRightClick, &[], 0, "Right Click"),
        (CapRightDrag, &[], 0, "Right Drag"),
        (CapOtherClick, &[], 0, "Other Click"),
        (CapOtherDrag, &[], 0, "Other Drag"),
        (FunctionBrush, &[], 0, "Brush"),
        (FunctionPipette, &[], 0, "Pipette"),
        (FunctionHeadingRetouch, &[], 0, "Retouch"),
        (
            FunctionPipetteHowTo,
            &[],
            0,
            "Use the shortcut above on the result to pick the frame that spot came from.",
        ),
        (FunctionNeedsStack, &[], 0, "Fuse the stack first"),
        (
            FunctionSearchNoMatch,
            &["xyz"],
            0,
            "No tools match \u{201c}xyz\u{201d}",
        ),
        (FunctionSearchPinned, &["3"], 1, "1 of 3 pinned"),
        (FunctionSearchPinned, &["3"], 2, "2 of 3 pinned"),
        (OverlayDepth, &[], 0, "Depth"),
        (OverlayFocusPeaking, &[], 0, "Focus Peaking"),
        (ActionZoomAtCursor, &[], 0, "Zoom"),
        (ActionStepSourceFrame, &[], 0, "Step through frames"),
        (ActionPanHorizontal, &[], 0, "Pan sideways"),
        (ActionPan, &[], 0, "Pan"),
        (ActionBrushSize, &[], 0, "Brush size"),
        (ActionBrushSoftness, &[], 0, "Brush softness"),
        (ActionUndo, &[], 0, "Undo"),
        (ActionRedo, &[], 0, "Redo"),
        (ActionPickSourceUnderPointer, &[], 0, "Show source frame"),
        (ActionPaint, &[], 0, "Paint"),
        (ActionBrushModeNormal, &[], 0, "Brush: Normal"),
        (ActionBrushModeLighten, &[], 0, "Brush: Lighten"),
        (ActionBrushModeDarken, &[], 0, "Brush: Darken"),
        (ActionBrushModeDetail, &[], 0, "Brush: Detail"),
        (ActionToggleBrushPreview, &[], 0, "Brush preview"),
        (ActionOpenFunctionSearch, &[], 0, "Search tools"),
        (ActionJogBack, &[], 0, "Jog back"),
        (ActionJogForward, &[], 0, "Jog forward"),
        (ActionJogBackFine, &[], 0, "Jog back (fine)"),
        (ActionJogForwardFine, &[], 0, "Jog forward (fine)"),
        (ActionStopMotion, &[], 0, "Stop motion"),
        (ActionToggleOverlay, &[], 0, "Overlay"),
        (ActionCycleOverlayMode, &[], 0, "Overlay mode"),
        (ShortcutAreaGeneral, &[], 0, "General"),
        (ShortcutAreaStacking, &[], 0, "Stacking"),
        (ShortcutAreaEditor, &[], 0, "Editor"),
        (ShortcutAreaLive, &[], 0, "Live"),
        (ShortcutNewProject, &[], 0, "New project"),
        (ShortcutOpenProject, &[], 0, "Open project"),
        (SaveProject, &[], 0, "Save project"),
        (ShortcutCloseProject, &[], 0, "Close project"),
        (ShortcutClosePanel, &[], 0, "Close panel"),
        (
            ShortcutSpaceRefused,
            &[],
            0,
            "Space can't be used as a shortcut.",
        ),
        (
            ShortcutKeyRefused,
            &[],
            0,
            "That key can't be used as a shortcut.",
        ),
        (
            ShortcutTaken,
            &["Ctrl + K", "Search tools"],
            0,
            "Ctrl + K is used by Search tools.",
        ),
        (
            ShortcutNoSettingsFolder,
            &[],
            0,
            "The shortcut could not be saved: there is no settings folder.",
        ),
        (SaveStateFirst, &[], 0, "Save this state first?"),
        (SaveEditsFirst, &[], 0, "Save your edits first?"),
        (QuitWithoutSavingTitle, &[], 0, "Quit without saving?"),
        (ClosingProject, &["Mantis"], 0, "Closing Mantis"),
        (FusingProject, &["Mantis"], 0, "Fusing Mantis"),
        (
            RestoringCheckpoint,
            &["Depth map", "14:05"],
            0,
            "Restoring Depth map \u{b7} 14:05",
        ),
        (QuittingApp, &[], 0, "Quitting FocusForge"),
        (UnsavedStrokes, &[], 1, "1 unsaved brush stroke"),
        (UnsavedStrokes, &[], 2, "2 unsaved brush strokes"),
        (UnsavedCheckpoints, &[], 1, "1 unsaved checkpoint"),
        (UnsavedCheckpoints, &[], 2, "2 unsaved checkpoints"),
        (CheckpointsToDelete, &[], 1, "1 checkpoint to delete"),
        (CheckpointsToDelete, &[], 2, "2 checkpoints to delete"),
        (
            StrokesWillBeLost,
            &[],
            1,
            "1 unsaved brush stroke will be lost",
        ),
        (
            StrokesWillBeLost,
            &[],
            3,
            "3 unsaved brush strokes will be lost",
        ),
        (
            StrokesNotSaved,
            &[],
            1,
            "1 brush stroke since the last checkpoint is not saved",
        ),
        (
            StrokesNotSaved,
            &[],
            3,
            "3 brush strokes since the last checkpoint are not saved",
        ),
        (ProjectsUnsaved, &[], 1, "1 project has unsaved work"),
        (ProjectsUnsaved, &[], 3, "3 projects have unsaved work"),
        (SaveAndClose, &[], 0, "Save and close"),
        (CloseAnyway, &[], 0, "Close anyway"),
        (SaveAndFuse, &[], 0, "Save and fuse"),
        (FuseAnyway, &[], 0, "Fuse anyway"),
        (SaveFirstThenRestore, &[], 0, "Save first, then restore"),
        (DiscardAndRestore, &[], 0, "Discard and restore"),
        (SaveAllAndQuit, &[], 0, "Save all and quit"),
        (QuitWithoutSaving, &[], 0, "Quit without saving"),
        (AddFramesTitle, &[], 0, "Add frames and fuse again?"),
        (ReorderTitle, &[], 0, "Reorder and fuse again?"),
        (SortByNameTitle, &[], 0, "Sort by name and fuse again?"),
        (
            SortByTimeTitle,
            &[],
            0,
            "Sort by capture time and fuse again?",
        ),
        (RemoveTitle, &[], 0, "Remove and fuse again?"),
        (AddConfirm, &[], 0, "Add and fuse again"),
        (MoveConfirm, &[], 0, "Move and fuse again"),
        (SortConfirm, &[], 0, "Sort and fuse again"),
        (RemoveConfirm, &[], 0, "Remove and fuse again"),
        (
            CheckpointsStay,
            &[],
            1,
            "The stack is fused again from the start. Your 1 checkpoint stays.",
        ),
        (
            CheckpointsStay,
            &[],
            2,
            "The stack is fused again from the start. Your 2 checkpoints stay.",
        ),
        (ReplaceImagesTitle, &[], 1, "Replace 1 existing image?"),
        (ReplaceImagesTitle, &[], 5, "Replace 5 existing images?"),
        (
            NamesAndMore,
            &["00.tif, 01.tif"],
            1,
            "00.tif, 01.tif and 1 more",
        ),
        (
            NamesAndMore,
            &["00.tif, 01.tif"],
            2,
            "00.tif, 01.tif and 2 more",
        ),
        (NewImagesAdded, &[], 0, "New images are added either way."),
        (Replace, &[], 0, "Replace"),
        (KeepExisting, &[], 0, "Keep existing"),
        (ExcludeInstead, &[], 0, "Exclude instead"),
        (NewProjectInstead, &[], 0, "New project instead"),
        (MergeRefusedTitle, &[], 0, "Cannot merge these projects"),
        (MergeOnlyOpen, &[], 0, "Only open projects can be merged"),
        (
            MergeWaitsForSave,
            &[],
            0,
            "Merging waits for the save to finish",
        ),
        (
            MergeAlreadyModified,
            &["mantis"],
            0,
            "\"mantis\" was already modified. Only fresh stacks can be merged.",
        ),
        (MergeTitle, &[], 0, "Merge these projects?"),
        (MergeSide, &["mantis"], 1, "\"mantis\" (1 frame)"),
        (MergeSide, &["mantis"], 9, "\"mantis\" (9 frames)"),
        (
            MergeSideSpan,
            &["mantis", "14:32 \u{2013} 14:40"],
            1,
            "\"mantis\" (1 frame, 14:32 \u{2013} 14:40)",
        ),
        (
            MergeSideSpan,
            &["mantis", "14:32 \u{2013} 14:40"],
            9,
            "\"mantis\" (9 frames, 14:32 \u{2013} 14:40)",
        ),
        (MergeBody, &["a", "b"], 0, "Merge a into b?"),
        (
            ProjectCouldNotOpen,
            &["demo.ffp"],
            0,
            "demo.ffp couldn't be opened.",
        ),
        (
            NotProjectFramesTitle,
            &[],
            0,
            "These are not the project's frames",
        ),
        (
            LocateChanged,
            &["3"],
            1,
            "1 of 3 images here are not this project's frames",
        ),
        (
            LocateChanged,
            &["9"],
            2,
            "2 of 9 images here are not this project's frames",
        ),
        (
            LocateMissing,
            &["3"],
            1,
            "1 of 3 frames are not in this folder",
        ),
        (
            LocateMissing,
            &["9"],
            2,
            "2 of 9 frames are not in this folder",
        ),
        (FrameMissingTitle, &[], 0, "Frame missing"),
        (
            FrameMissingBody,
            &["01.tif"],
            0,
            "01.tif is missing. Put it back to fuse again.",
        ),
        (CantStartFusing, &[], 0, "Can't start fusing"),
        (
            PreviewsUseMemory,
            &[],
            0,
            "The image previews use all free memory. Close or change them, then try again.",
        ),
        (RefusalCancel, &[], 0, "Cancel"),
        (RefusalChooseFolder, &[], 0, "Choose another folder\u{2026}"),
        (FindFrames, &[], 0, "Find frames\u{2026}"),
        (RefusalClose, &[], 0, "Close"),
        (RefusalOk, &[], 0, "OK"),
        (
            SourcesMissingBody,
            &["3"],
            1,
            "1 of 3 frames are missing.\n\nResults still show. Retouching and fusing again need \
             the frames.",
        ),
        (
            SourcesMissingBody,
            &["9"],
            3,
            "3 of 9 frames are missing.\n\nResults still show. Retouching and fusing again need \
             the frames.",
        ),
        (
            MismatchBody,
            &[],
            1,
            "These are not the 1 frames this project was made from. Opening anyway can make the \
             brush paint from the wrong frames.",
        ),
        (
            MismatchBody,
            &[],
            3,
            "These are not the 3 frames this project was made from. Opening anyway can make the \
             brush paint from the wrong frames.",
        ),
        (StacksNone, &[], 0, "This folder holds no stacks."),
        (
            StacksEqual,
            &["2"],
            1,
            "This folder holds 2 stacks of 1 frame each.",
        ),
        (
            StacksEqual,
            &["2"],
            3,
            "This folder holds 2 stacks of 3 frames each.",
        ),
        (
            StacksUnequal,
            &["3", "3, 4", "5"],
            0,
            "This folder holds 3 stacks (3, 4 and 5 frames).",
        ),
        (PhaseDeveloping, &[], 0, "Developing"),
        (PhasePreparing, &[], 0, "Preparing"),
        (PhaseAligning, &[], 0, "Aligning"),
        (PhaseFusing, &[], 0, "Fusing"),
        (PhaseFinishing, &[], 0, "Finishing"),
        (RunPaused, &[], 0, "Paused"),
        (RunCancelling, &[], 0, "Cancelling"),
        (RunFailed, &[], 0, "Failed"),
        (RunFusedAt, &["14:05"], 0, "fused 14:05"),
        (RunQueued, &["1"], 0, "Queued (1)"),
        (RunQueued, &["3"], 0, "Queued (3)"),
        (StepOf, &["42", "61"], 0, "42 of 61"),
        (StepReused, &[], 0, "reused"),
        (StepPercent, &["40"], 0, "40%"),
        (LineDeveloping, &[], 0, "developing"),
        (LineDevelopingStep, &["3", "8"], 0, "developing, 3 of 8"),
        (LinePreparing, &[], 0, "preparing"),
        (LinePreparingStep, &["3", "8"], 0, "preparing, 3 of 8"),
        (LineAligningStep, &["3", "8"], 0, "aligning, 3 of 8"),
        (LineAligningReused, &[], 0, "aligning, reused"),
        (LineFusing, &[], 0, "fusing"),
        (LineFusingPercent, &["40"], 0, "fusing, 40%"),
        (LineFinishing, &[], 0, "finishing"),
        (CardStoppedDeveloping, &[], 0, "Stopped while developing"),
        (CardStoppedPreparing, &[], 0, "Stopped while preparing"),
        (CardStoppedAligning, &[], 0, "Stopped while aligning"),
        (CardStoppedFusing, &[], 0, "Stopped while fusing"),
        (CardStoppedFinishing, &[], 0, "Stopped while finishing"),
        (CardFailedSettingUp, &[], 0, "Failed while setting up"),
        (CardFailedAligning, &[], 0, "Failed while aligning"),
        (CardFailedFusing, &[], 0, "Failed while fusing"),
        (CardFailedDeveloping, &[], 0, "Failed while developing"),
        (CardFailedPreparing, &[], 0, "Failed while preparing"),
        (CardFailedWriting, &[], 0, "Failed while writing"),
        (CardStackingFailed, &[], 0, "Stacking failed"),
        (CardCancelled, &[], 0, "Cancelled"),
        (CardSourcesMissing, &[], 0, "Frames missing"),
        (CardFramesMissing, &["3"], 1, "1 of 3 frames are missing."),
        (CardFramesMissing, &["9"], 3, "3 of 9 frames are missing."),
        (CardNotAProject, &[], 0, "Not a project"),
        (CardRunAgain, &[], 0, "Run again"),
        (CardNothingSaved, &[], 0, "Nothing was saved."),
        (CardNoStackImages, &[], 0, "No stack images in this folder."),
        (GalleryOpenProjects, &[], 0, "Open projects"),
        (GalleryProjects, &[], 0, "Projects"),
        (GalleryNotOpened, &[], 1, "1 did not open"),
        (GalleryNotOpened, &[], 2, "2 did not open"),
        (CardFrames, &[], 1, "1 frame"),
        (CardFrames, &[], 3, "3 frames"),
        (CardNoCheckpoint, &[], 0, "no checkpoint yet"),
        (CardCheckpoints, &[], 1, "1 checkpoint"),
        (CardCheckpoints, &[], 2, "2 checkpoints"),
        (DayToday, &[], 0, "Today"),
        (DayYesterday, &[], 0, "Yesterday"),
        (RetouchOn, &["Details"], 0, "Retouch on Details"),
        (
            CheckpointInUse,
            &[],
            1,
            "1 brush stroke paints from this checkpoint. It is hidden, not deleted, so it keeps working.",
        ),
        (
            CheckpointInUse,
            &[],
            3,
            "3 brush strokes paint from this checkpoint. It is hidden, not deleted, so they keep working.",
        ),
        (ExportUnsavedResult, &[], 0, "Unsaved result"),
        (
            ExportRetouchOn,
            &["Details", "14:05:09"],
            0,
            "Retouch checkpoint on Details \u{b7} 14:05:09",
        ),
        (
            ExportUnsavedEdits,
            &["Details", "14:05:09"],
            0,
            "Unsaved edits on Details \u{b7} 14:05:09",
        ),
        (UpdateChecking, &[], 0, "Checking for updates\u{2026}"),
        (UpdateUpToDate, &[], 0, "FocusForge is up to date."),
        (UpdateNewer, &["9.1.0"], 0, "FocusForge 9.1.0 is available."),
        (
            UpdateNewer,
            &["{0} \u{dc}"],
            0,
            "FocusForge {0} \u{dc} is available.",
        ),
        (
            UpdateNewerSkipped,
            &["9.1.0"],
            0,
            "FocusForge 9.1.0 is available (skipped).",
        ),
        (
            UpdateCheckFailed,
            &["bad {} {0} \u{dc}"],
            0,
            "Couldn't check for updates: bad {} {0} \u{dc}",
        ),
        (
            SettingsFolderNotCreated,
            &["settings.toml", "/config", "permission denied"],
            0,
            "Couldn't save settings.toml: its folder /config can't be created: permission denied",
        ),
        (
            SettingsUnreadable,
            &["settings.toml", "permission denied"],
            0,
            "Couldn't save settings.toml: it can't be read: permission denied",
        ),
        (
            SettingsNotToml,
            &["settings.toml", "bad key"],
            0,
            "Couldn't save settings.toml: not valid TOML: bad key",
        ),
        (StorageRefused, &[], 0, "Not while fusing."),
        (CacheCleared, &[], 0, "Cache cleared."),
        (
            CacheNotCleared,
            &["permission denied"],
            0,
            "Couldn't clear the cache: permission denied.",
        ),
        (
            WorkingFolderUnavailable,
            &[],
            0,
            "Working folder not available",
        ),
        (
            WorkingFolderUnavailableDetail,
            &["/mnt/usb/work", "/home/me/scratch"],
            0,
            "FocusForge could not use /mnt/usb/work and works in /home/me/scratch for now. No files were deleted.",
        ),
        (OldFilesNotDeleted, &[], 0, "Old files not fully deleted"),
        (
            OldFilesNotDeletedDetail,
            &["/mnt/old/work"],
            0,
            "Some files in /mnt/old/work could not be deleted. You can delete them yourself.",
        ),
        (
            WorkingFolderNotAbsolute,
            &[],
            0,
            "Type the full path of a folder.",
        ),
        (
            WorkingFolderNotWritable,
            &[],
            0,
            "FocusForge cannot write to this folder.",
        ),
        (
            WorkingFolderInsideCurrent,
            &[],
            0,
            "This folder is inside the current working folder. Pick one outside it.",
        ),
        (
            WorkingFolderPendingKeep,
            &[],
            0,
            "Used from the next start. The current folder's files stay.",
        ),
        (
            WorkingFolderPendingDelete,
            &[],
            0,
            "Used from the next start. The current folder's files are deleted then.",
        ),
        (
            WorkingFolderChangeBody,
            &[],
            0,
            "FocusForge uses the new folder from the next start. Until then, everything stays where it is. The new folder starts with an empty cache, so fusing a stack again takes longer once. Choose what happens to the files in the current folder: they stay, or they are deleted at the next start once the new folder works (only files FocusForge made are deleted).",
        ),
        (
            WorkingFolderHoldsFiles,
            &[],
            0,
            "This folder already holds FocusForge working files. They will be used.",
        ),
        (
            WorkingFolderFreeSpace,
            &["40.0", "1.2"],
            0,
            "Free space: 40.0 GB here, 1.2 GB in the current folder.",
        ),
        (LogFolderUnavailable, &[], 0, "Log folder not available"),
        (
            LogFolderUnavailableDetail,
            &["/mnt/usb/logs", "/home/me/logs"],
            0,
            "FocusForge could not use /mnt/usb/logs and writes logs to /home/me/logs for now. No logs were deleted.",
        ),
        (
            LogFolderUnavailableNowhere,
            &["/mnt/usb/logs"],
            0,
            "FocusForge could not use /mnt/usb/logs and writes no logs for now. No logs were deleted.",
        ),
        (
            CrashFolderUnavailable,
            &[],
            0,
            "Crash report folder not available",
        ),
        (
            CrashFolderUnavailableDetail,
            &["/mnt/usb/crashes", "/home/me/crashes"],
            0,
            "FocusForge could not use /mnt/usb/crashes and saves crash reports to /home/me/crashes for now. No reports were deleted.",
        ),
        (
            CrashFolderUnavailableNowhere,
            &["/mnt/usb/crashes"],
            0,
            "FocusForge could not use /mnt/usb/crashes and saves no crash reports for now. No reports were deleted.",
        ),
        (SettingsNotMoved, &[], 0, "Settings not moved"),
        (
            SettingsNotMovedDetail,
            &["/mnt/usb/settings", "/home/me/.config/focusforge"],
            0,
            "FocusForge could not move your settings to /mnt/usb/settings. They stay in /home/me/.config/focusforge.",
        ),
        (SettingsNotFound, &[], 0, "Settings not found"),
        (
            SettingsNotFoundDetail,
            &["/mnt/usb/settings"],
            0,
            "/mnt/usb/settings is not available. FocusForge started with default settings and saves no changes until it is back.",
        ),
        (
            LogFolderPendingKeep,
            &[],
            0,
            "Used from the next start. Old logs stay.",
        ),
        (
            LogFolderPendingDelete,
            &[],
            0,
            "Used from the next start. Old logs are deleted then.",
        ),
        (
            CrashFolderPendingKeep,
            &[],
            0,
            "Used from the next start. Old reports stay.",
        ),
        (
            CrashFolderPendingDelete,
            &[],
            0,
            "Used from the next start. Old reports are deleted then.",
        ),
        (
            SettingsPendingMove,
            &[],
            0,
            "Your settings move here at the next start.",
        ),
        (
            SettingsPendingUse,
            &[],
            0,
            "The settings in this folder are used from the next start.",
        ),
        (
            LogFolderChangeBody,
            &[],
            0,
            "New logs go to this folder from the next start. Support files include only the logs in the folder in use. Choose what happens to the old logs: they stay, or they are deleted at the next start once the new folder works.",
        ),
        (
            CrashFolderChangeBody,
            &[],
            0,
            "New crash reports go to this folder from the next start. FocusForge offers to send only the reports in the folder in use. Choose what happens to the old reports: they stay, or they are deleted at the next start (reports you have not sent are lost).",
        ),
        (
            SettingsMoveBody,
            &[],
            0,
            "Your preferences, shortcuts, recent projects and rig profiles move to this folder at the next start. FocusForge remembers where they are.",
        ),
        (
            SettingsExistingBody,
            &[],
            0,
            "Use the settings that are in this folder (your current ones are replaced at the next start) or keep your current settings (the ones in this folder are overwritten at the next start).",
        ),
        (
            CrashFolderUnsent,
            &[],
            1,
            "1 report has not been sent yet. To send it first, cancel and open Diagnostics.",
        ),
        (
            CrashFolderUnsent,
            &[],
            3,
            "3 reports have not been sent yet. To send them first, cancel and open Diagnostics.",
        ),
        (ManifestCollecting, &[], 0, "Collecting\u{2026}"),
        (ManifestNothing, &[], 0, "Nothing to include."),
        (
            ManifestPrivateData,
            &["1.5 MiB"],
            0,
            "1.5 MiB \u{b7} private data",
        ),
        (SupportFileCreate, &[], 0, "Create support file"),
        (SupportFileReplaces, &[], 0, "Replaces the existing file."),
        (SupportFileWriting, &[], 0, "Writing\u{2026}"),
        (SupportFileSaved, &[], 0, "Saved."),
        (
            SupportFileNotSaved,
            &[],
            0,
            "Couldn't save the support file.",
        ),
        (BackendGpu, &[], 0, "Graphics card"),
        (
            BackendGpuAdapter,
            &["Radeon RX 7600"],
            0,
            "Graphics card (Radeon RX 7600)",
        ),
        (
            BackendGpuAdapter,
            &["{0} \u{dc}"],
            0,
            "Graphics card ({0} \u{dc})",
        ),
        (BackendCpu, &[], 0, "Processor"),
        (BackendCpuOff, &[], 0, "Processor (graphics card off)"),
        (
            BackendCpuLost,
            &[],
            0,
            "Processor (graphics card stopped responding)",
        ),
        (
            BackendCpuAlgorithm,
            &["Focus map"],
            0,
            "Processor (Focus map runs on it only)",
        ),
        (
            BackendCpuFaster,
            &[],
            0,
            "Processor (faster than the graphics card here)",
        ),
        (
            BackendCpuNoGpu,
            &[],
            0,
            "Processor (no graphics card found)",
        ),
        (VramNotProbed, &[], 0, "Not known yet"),
        (VramUnavailable, &[], 0, "Unavailable"),
        (
            MemoryMaxPossible,
            &["48.0 GiB"],
            0,
            "Max 48.0 GiB possible.",
        ),
        (VramAfterRestart, &[], 0, "Applies after restart."),
        (ExportFormatSettings, &["TIFF"], 0, "TIFF settings"),
        (
            ExportDngNote,
            &[],
            0,
            "16-bit, uncompressed, camera colour.",
        ),
        (CalculatorDepthOfField, &[], 0, "Depth of field"),
        (CalculatorStep, &[], 0, "Step"),
        (Frames, &[], 0, "Frames"),
        (RigEditorFrames, &[], 0, "Frames"),
        (CalculatorDuration, &[], 0, "Duration"),
        (
            AnalyticsProposedRange,
            &["5.150", "1.250"],
            0,
            "Proposed range 5.150 \u{2013} 1.250 mm",
        ),
        (
            AnalyticsPair,
            &["1", "2", "a.tif", "b.tif"],
            0,
            "Images 1 and 2 \u{b7} a.tif, b.tif",
        ),
        (AnalyticsImage, &["3", "a.tif"], 0, "Image 3 \u{b7} a.tif"),
        (
            AnalyticsImage,
            &["3", "{0} \u{dc}.tif"],
            0,
            "Image 3 \u{b7} {0} \u{dc}.tif",
        ),
        (
            AnalyticsNoSharpAreas,
            &[],
            0,
            "No sharp areas in either image",
        ),
        (
            AnalyticsTooFew,
            &["100 %"],
            0,
            "100 % \u{2013} too few sharp areas to be sure",
        ),
        (
            AnalyticsGap,
            &["0 %"],
            0,
            "0 % \u{2013} likely a gap in focus here",
        ),
        (
            AnalyticsOverlap,
            &["86 %"],
            0,
            "86 % of their sharp areas overlap",
        ),
        (DialogChooseFolder, &[], 0, "Choose a folder"),
        (DialogOpenProject, &[], 0, "Open a FocusForge project"),
        (DialogExportImage, &[], 0, "Export image"),
        (DialogAddFrames, &[], 0, "Add frames"),
        (DialogOpenImages, &[], 0, "Open images"),
        (FilterProject, &[], 0, "FocusForge project"),
        (FilterFormatImage, &["PNG"], 0, "PNG image"),
        (FilterAllImages, &[], 0, "All supported images"),
        (FilterTiff, &[], 0, "TIFF images"),
        (FilterJpeg, &[], 0, "JPEG images"),
        (FilterRaw, &[], 0, "Camera RAW"),
        (BarTitleFrame, &[], 0, "FocusForge \u{2014} Frame"),
        (BarTitleComposite, &[], 0, "FocusForge \u{2014} Composite"),
        (LoadingCaption, &[], 0, "Loading\u{2026}"),
        (SavingCaption, &[], 0, "Saving\u{2026}"),
        (PaneComposite, &[], 0, "Composite"),
        (StageCardPreparing, &[], 0, "Preparing frames"),
        (StageCardAligned, &[], 0, "Already aligned"),
        (OpticsObjectiveValue, &[], 0, "NA"),
        (PaneAligned, &["a.tif"], 0, "Aligned \u{b7} a.tif"),
        (RigNone, &[], 0, "No rig"),
        (RigNotConnected, &[], 0, "Not connected"),
        (RigConnecting, &[], 0, "Connecting\u{2026}"),
        (
            RigConnected,
            &["simulator"],
            0,
            "Connected \u{b7} simulator",
        ),
        (RigConnect, &[], 0, "Connect"),
        (StepConnect, &[], 0, "Connect"),
        (RigDisconnect, &[], 0, "Disconnect"),
        (CauseNotInVersion, &[], 0, "Not in this version"),
        (CauseDeviceNotFound, &[], 0, "Device not found"),
        (CauseDeviceNotResponding, &[], 0, "Device not responding"),
        (CauseRailDidNotMove, &[], 0, "Rail did not move"),
        (CauseTriggerFailed, &[], 0, "Trigger failed"),
        (CauseNoFrameArrived, &[], 0, "No frame arrived"),
        (CauseNotSupported, &[], 0, "Not supported by this rig"),
        (CauseDriverError, &[], 0, "Driver error"),
        (CauseStopped, &[], 0, "Stopped"),
        (CauseCouldNotConnect, &[], 0, "Could not connect"),
        (CauseDriverNotConfirmed, &[], 0, "Driver not confirmed"),
        (
            StartNotInVersion,
            &[],
            0,
            "Rig not connected: not in this version",
        ),
        (
            StartDeviceNotFound,
            &[],
            0,
            "Rig not connected: device not found",
        ),
        (
            StartDeviceNotResponding,
            &[],
            0,
            "Rig not connected: device not responding",
        ),
        (
            StartRailDidNotMove,
            &[],
            0,
            "Rig not connected: rail did not move",
        ),
        (
            StartTriggerFailed,
            &[],
            0,
            "Rig not connected: trigger failed",
        ),
        (
            StartNoFrameArrived,
            &[],
            0,
            "Rig not connected: no frame arrived",
        ),
        (
            StartNotSupported,
            &[],
            0,
            "Rig not connected: not supported by this rig",
        ),
        (StartDriverError, &[], 0, "Rig not connected: driver error"),
        (StartStopped, &[], 0, "Rig not connected: stopped"),
        (
            StartCouldNotConnect,
            &[],
            0,
            "Rig not connected: could not connect",
        ),
        (
            StartDriverNotConfirmed,
            &[],
            0,
            "Rig not connected: driver not confirmed",
        ),
        (StartCloseCalculator, &[], 0, "Close Step calculator"),
        (StartChooseRig, &[], 0, "Choose a rig"),
        (StartConnectRig, &[], 0, "Connect the rig"),
        (StartSetRange, &[], 0, "Set the range"),
        (StartWaitFindRange, &[], 0, "Wait for Find range to finish"),
        (StartWaitRail, &[], 0, "Wait for the rail to stop"),
        (StartOutsideTravel, &[], 0, "Range is outside the travel"),
        (StartWaitFuse, &[], 0, "Wait for Fuse stack to finish"),
        (OutputFolderUnset, &[], 0, "Set an output folder"),
        (
            OutputFolderRelative,
            &[],
            0,
            "Give the output folder a full path",
        ),
        (
            OutputFolderThroughFile,
            &[],
            0,
            "This path runs through a file",
        ),
        (ImagesFramePosition, &["3"], 0, "Frame 3"),
        (ImagesResultsHeading, &[], 0, "Results"),
        (ImagesStrokes, &[], 1, "1 stroke"),
        (ImagesStrokes, &[], 12, "12 strokes"),
        (ImagesExcluded, &[], 1, "1 excluded"),
        (ImagesExcluded, &[], 2, "2 excluded"),
        (BadgeBase, &[], 0, "Base"),
        (BadgeFusion, &[], 0, "Fusion"),
        (BadgeUnsaved, &[], 0, "Unsaved"),
        (PaneCheckpoint, &[], 0, "Checkpoint"),
        (Frame, &[], 0, "Frame"),
        (StepFrame, &[], 0, "Frame"),
        (
            ImagesHidden,
            &["different crop"],
            1,
            "1 hidden: different crop",
        ),
        (
            ImagesHidden,
            &["different crop"],
            2,
            "2 hidden: different crop",
        ),
        (HiddenFrames, &[], 0, "different frames"),
        (HiddenAlignment, &[], 0, "different alignment"),
        (HiddenCrop, &[], 0, "different crop"),
        (HiddenSize, &[], 0, "different size"),
        (HiddenFramesCounted, &[], 1, "1 different frames"),
        (HiddenFramesCounted, &[], 2, "2 different frames"),
        (HiddenAlignmentCounted, &[], 2, "2 different alignment"),
        (HiddenCropCounted, &[], 2, "2 different crop"),
        (HiddenSizeCounted, &[], 2, "2 different size"),
        (StepRailInfo, &[], 0, "Rail info"),
        (StepMove, &[], 0, "Move"),
        (StepPositionCheck, &[], 0, "Position check"),
        (Trigger, &[], 0, "Trigger"),
        (StepReturn, &[], 0, "Return"),
        (
            RailMissed,
            &["0.5", "1"],
            0,
            "Rail at 0.5 mm, expected 1 mm",
        ),
        (StepSkipped, &["no camera"], 0, "Skipped: no camera"),
        (
            StepSkippedNoFrames,
            &[],
            0,
            "Skipped: this rig does not send frames",
        ),
        (FrameArrived, &[], 0, "Frame arrived"),
        (
            FrameArrivedTimeNotSaved,
            &["disk full"],
            0,
            "Frame arrived; camera time not saved: disk full",
        ),
        (TestPassed, &[], 0, "Passed"),
        (
            TestPassedFrameUnchecked,
            &[],
            0,
            "Passed, frame not checked",
        ),
        (TestStopped, &[], 0, "Test stopped"),
        (FailedAtConnect, &[], 0, "Failed at Connect"),
        (FailedAtRailInfo, &[], 0, "Failed at Rail info"),
        (FailedAtMove, &[], 0, "Failed at Move"),
        (FailedAtPositionCheck, &[], 0, "Failed at Position check"),
        (FailedAtTrigger, &[], 0, "Failed at Trigger"),
        (FailedAtFrame, &[], 0, "Failed at Frame"),
        (FailedAtReturn, &[], 0, "Failed at Return"),
        (FailedAt, &["calibrate"], 0, "Failed at calibrate"),
        (TestTriggerCannotFire, &[], 0, "Trigger cannot fire"),
        (TestBackendNotAvailable, &[], 0, "Backend not available"),
        (TestAxisDidNotMove, &[], 0, "Axis did not move"),
        (TestCapabilityMissing, &[], 0, "Capability missing"),
        (TestDriverProtocolError, &[], 0, "Driver protocol error"),
        (
            SearchSeveralRails,
            &[],
            0,
            "Several rails found. Turn Auto off to pick one.",
        ),
        (SearchStopped, &[], 0, "Search stopped."),
        (SearchNoRailSwitchOn, &[], 0, "No rail found. Switch it on."),
        (SearchNoRailPlugIn, &[], 0, "No rail found. Plug it in."),
        (SearchNoBluetooth, &[], 0, "No Bluetooth on this computer."),
        (SearchFailed, &[], 0, "Search failed."),
        (SearchNoDevice, &[], 0, "No device found"),
        (DeviceLocked, &[], 0, "Disconnect to search."),
        (DeviceWait, &[], 0, "Wait, then search."),
        (DeviceAutomatic, &[], 0, "Automatic"),
        (
            DeviceAutomaticValue,
            &["/dev/ttyUSB0"],
            0,
            "/dev/ttyUSB0 (automatic)",
        ),
        (DeviceChoiceAutomatic, &[], 0, "automatic"),
        (
            DeviceChoiceAutomaticDetail,
            &["FT232R"],
            0,
            "FT232R \u{b7} automatic",
        ),
        (RigOwnPart, &[], 0, "From the rail"),
        (RigKindProcess, &[], 0, "External driver"),
        (RigKindFolder, &[], 0, "Camera upload folder"),
        (Rail, &[], 0, "Rail"),
        (ProfileNameMissing, &[], 0, "Profile name is missing"),
        (RailMissing, &[], 0, "Rail is missing"),
        (ValueMissing, &["Port"], 0, "Port is missing"),
        (RigHeadingMovement, &[], 0, "Movement"),
        (RigHeadingCamera, &[], 0, "Camera"),
        (RigHeadingTrigger, &["WeMacro"], 0, "WeMacro trigger"),
        (RigHeadingProcessTrigger, &[], 0, "External driver trigger"),
        (ProfileNameUsed, &[], 0, "Name already used"),
        (
            ProfileNameInvalid,
            &["a b"],
            0,
            "\"a b\" is not a profile name; use letters, digits, '-' and '_'",
        ),
        (
            NoProfileFolder,
            &[],
            0,
            "No folder for profiles on this computer",
        ),
        (CaptureRunning, &[], 0, "A capture is running."),
        (
            SaveRefusedName,
            &[],
            0,
            "Capture running. Save under the same name.",
        ),
        (
            SaveRefusedChanges,
            &[],
            0,
            "Capture running. Changes apply after it.",
        ),
        (RigChooseRail, &[], 0, "Choose a rail"),
        (RigSameAsTrigger, &[], 0, "Same settings as the Trigger."),
        (
            RigTriggerHint,
            &[],
            0,
            "Trigger can be set once the rail is complete.",
        ),
        (
            RigFramesHint,
            &[],
            0,
            "Frames can be set once the trigger is complete.",
        ),
        (RigNewProfile, &[], 0, "New profile"),
        (RigEditProfile, &[], 0, "Edit profile"),
        (
            FindNeedsFrames,
            &[],
            0,
            "Find range needs a rig that sends frames.",
        ),
        (
            ResumeFolderHoldsRun,
            &[],
            0,
            "This folder holds an earlier run. Resume it or pick another folder.",
        ),
        (ResumeNothing, &[], 0, "Nothing to resume here."),
        (
            ResumePlanDiffers,
            &[],
            0,
            "This run was planned differently and cannot be resumed.",
        ),
        (LiveStackTitle, &[], 0, "Live stack"),
        (LiveReady, &[], 0, "Ready"),
        (LiveNotReady, &[], 0, "Not ready"),
        (LiveCapturing, &[], 0, "Capturing"),
        (LiveChecking, &[], 0, "Checking"),
        (LiveShot, &["3", "18"], 0, "Shot 3 of 18"),
        (
            LiveReshootShot,
            &["2", "3", "18"],
            0,
            "Re-shoot pass 2: shot 3 of 18",
        ),
        (
            LivePositionShot,
            &["2", "3", "4", "18"],
            0,
            "Position 2 of 3 \u{b7} shot 4 of 18",
        ),
        (
            LivePositionReshootShot,
            &["2", "3", "1", "4", "18"],
            0,
            "Position 2 of 3 \u{b7} re-shoot pass 1: shot 4 of 18",
        ),
        (LiveFrame, &["3", "18"], 0, "Frame 3 of 18"),
        (
            LivePositionFrame,
            &["2", "3", "4", "18"],
            0,
            "Position 2 of 3 \u{b7} frame 4 of 18",
        ),
        (Reshoot, &[], 0, "Re-shoot"),
        (Turntable, &[], 0, "Turntable"),
        (LiveLastRun, &[], 0, "Last run"),
        (
            LiveStackAt,
            &["2", "3", "90", "\u{b0}"],
            0,
            "Stack 2 of 3: 90 \u{b0}",
        ),
        (LiveFramesKept, &["0"], 1, "0 of 1 frames kept"),
        (LiveFramesKept, &["7"], 18, "7 of 18 frames kept"),
        (
            LiveResumeNote,
            &[],
            0,
            "Resume shoots only what is missing.",
        ),
        (LiveNothingReshot, &[], 0, "Re-shoot was off."),
        (LiveShotsDone, &[], 1, "1 shots done"),
        (LiveShotsDone, &[], 2, "2 shots done"),
        (LiveGapsFound, &[], 0, "Focus gaps found"),
        (LiveGapsRemain, &[], 0, "Focus gaps remain"),
        (
            LiveGapTooNarrow,
            &["2"],
            0,
            "Gap 2 is too narrow to re-shoot",
        ),
        (LivePassGaps, &[], 1, "1 gap flagged"),
        (LivePassGaps, &[], 2, "2 gaps flagged"),
        (LivePassMissing, &[], 1, "1 shot without a frame"),
        (LivePassMissing, &[], 2, "2 shots without a frame"),
        (
            LivePassGapsMissing,
            &["2 gaps flagged"],
            1,
            "2 gaps flagged, 1 shot without a frame",
        ),
        (
            LivePassGapsMissing,
            &["2 gaps flagged"],
            2,
            "2 gaps flagged, 2 shots without a frame",
        ),
        (
            LivePassReshot,
            &["2", "1 gap flagged", "12.35, 13.1"],
            0,
            "Re-shoot pass 2: 1 gap flagged, re-shot at 12.35, 13.1 mm",
        ),
        (
            LivePassNothingToShoot,
            &["2", "1 gap flagged"],
            0,
            "Re-shoot pass 2: 1 gap flagged, nothing to shoot",
        ),
        (LiveNoGaps, &[], 0, "No focus gaps"),
        (LiveAllFrames, &[], 0, "Every position has a frame"),
        (LiveGapsClosed, &[], 0, "Focus gaps closed"),
        (
            LiveGapsRemainAfter,
            &[],
            1,
            "Focus gaps remain after 1 re-shoot pass",
        ),
        (
            LiveGapsRemainAfter,
            &[],
            2,
            "Focus gaps remain after 2 re-shoot passes",
        ),
        (LiveAfterPasses, &[], 1, "after 1 re-shoot pass"),
        (LiveAfterPasses, &[], 2, "after 2 re-shoot passes"),
        (
            LivePositionsMissing,
            &["after 2 re-shoot passes"],
            1,
            "1 position still without a frame after 2 re-shoot passes",
        ),
        (
            LivePositionsMissing,
            &["after 2 re-shoot passes"],
            2,
            "2 positions still without a frame after 2 re-shoot passes",
        ),
        (
            LiveGapsRemainMissing,
            &["after 2 re-shoot passes"],
            1,
            "Focus gaps remain and 1 position still without a frame after 2 re-shoot passes",
        ),
        (
            LiveGapsRemainMissing,
            &["after 2 re-shoot passes"],
            2,
            "Focus gaps remain and 2 positions still without a frame after 2 re-shoot passes",
        ),
        (
            LiveStillMissing,
            &["12.35, 13.1"],
            0,
            "Still without a frame: 12.35, 13.1 mm",
        ),
        (
            ResumeListRun,
            &["12", "wl-run"],
            1,
            "12 of 1 shots \u{b7} wl-run",
        ),
        (
            ResumeListRun,
            &["12", "wl-run"],
            40,
            "12 of 40 shots \u{b7} wl-run",
        ),
        (LiveStackHeading, &["2"], 0, "Stack 2"),
        (
            LiveStackCompleted,
            &["2", "3"],
            0,
            "Stack 2 of 3: completed",
        ),
        (
            LiveStackGapsReported,
            &["2", "3"],
            0,
            "Stack 2 of 3: gaps reported",
        ),
        (
            LiveStackGapsRemain,
            &["2", "3"],
            0,
            "Stack 2 of 3: gaps remain",
        ),
        (
            LiveStackGapsMissing,
            &["2", "3"],
            1,
            "Stack 2 of 3: gaps, 1 missing",
        ),
        (
            LiveStackGapsMissing,
            &["2", "3"],
            2,
            "Stack 2 of 3: gaps, 2 missing",
        ),
        (
            LiveStackNoGaps,
            &["2", "3"],
            0,
            "Stack 2 of 3: no focus gaps",
        ),
        (
            LiveStackGapsClosed,
            &["2", "3"],
            0,
            "Stack 2 of 3: gaps closed",
        ),
        (
            LiveStackAllFrames,
            &["2", "3"],
            0,
            "Stack 2 of 3: all frames",
        ),
        (
            LiveStackFramesMissing,
            &["2", "3"],
            1,
            "Stack 2 of 3: 1 frame missing",
        ),
        (
            LiveStackFramesMissing,
            &["2", "3"],
            2,
            "Stack 2 of 3: 2 frames missing",
        ),
        (LiveShotName, &["4"], 0, "shot 4"),
        (LiveNotAligned, &[], 0, "Not aligned in the preview"),
        (
            LiveNoFrameArrived,
            &["timed out"],
            0,
            "No frame arrived: timed out",
        ),
        (LivePass, &["1"], 0, "Pass 1"),
        (LiveGapSpan, &["1.000", "2.000"], 0, "1.000 to 2.000 mm"),
        (LiveGapFrames, &["2", "3"], 0, "frames 2 to 3"),
        (LiveGapFrameRange, &["2", "3"], 0, "frames 2 \u{2013} 3"),
        (SweepMeasuring, &["3", "18"], 0, "Measuring 3 of 18"),
        (SweepSearching, &["3", "18"], 0, "Searching 3 of 18"),
        (SweepSubjectPositions, &[], 1, "subject in 1 position"),
        (SweepSubjectPositions, &[], 2, "subject in 2 positions"),
        (
            SweepNoSubject,
            &[],
            0,
            "No subject found between From and To.",
        ),
        (
            SweepSubjectPastSpan,
            &["12"],
            0,
            "Subject goes past 12 mm. Widen From and To.",
        ),
        (TravelUnknown, &[], 0, "Travel unknown"),
        (
            TravelSpan,
            &["0", "360", "\u{b0}"],
            0,
            "Travel 0 to 360 \u{b0}",
        ),
        (
            TurntableOutOfTravel,
            &["400", "\u{b0}", "0", "360"],
            0,
            "400 \u{b0} is outside the turntable's travel (0 to 360)",
        ),
        (
            TurntableStepBelowMinimum,
            &["5", "\u{b0}"],
            0,
            "Step is below the turntable's minimum of 5 \u{b0}",
        ),
        (
            TurntableZeroStep,
            &[],
            0,
            "Step can't be 0 for several stacks",
        ),
        (
            TravelJogBack,
            &["\u{2212}1", "0", "100"],
            0,
            "Jog back: target \u{2212}1 mm is outside the travel 0 to 100 mm",
        ),
        (
            TravelJogForward,
            &["101", "0", "100"],
            0,
            "Jog forward: target 101 mm is outside the travel 0 to 100 mm",
        ),
        (
            TravelGoToStart,
            &["\u{2212}10.100", "0", "100"],
            0,
            "Go to start: target \u{2212}10.100 mm is outside the travel 0 to 100 mm",
        ),
        (
            TravelGoToEnd,
            &["101", "0", "100"],
            0,
            "Go to end: target 101 mm is outside the travel 0 to 100 mm",
        ),
        (JogStopping, &[], 0, "Stopping\u{2026}"),
        (JogMovingBack, &["50"], 0, "Moving back 50 \u{b5}m"),
        (JogMovingForward, &["50"], 0, "Moving forward 50 \u{b5}m"),
        (JogMovingToStart, &[], 0, "Moving to Start"),
        (JogMovingToEnd, &[], 0, "Moving to End"),
        (JogCoarse, &["500"], 0, "Coarse 500 \u{b5}m"),
        (JogFine, &["50"], 0, "Fine 50 \u{b5}m"),
        (
            JogStepRaised,
            &["2.5"],
            0,
            "Step raised to the rail's minimum, 2.5 \u{b5}m",
        ),
        (
            JogLeavesTravel,
            &["0", "100"],
            0,
            "That move would leave the travel (0 to 100 mm)",
        ),
        (PlanStartEmpty, &[], 0, "Start is empty"),
        (PlanStartInvalid, &[], 0, "Start is not valid"),
        (PlanEndEmpty, &[], 0, "End is empty"),
        (PlanEndInvalid, &[], 0, "End is not valid"),
        (PlanStepEmpty, &[], 0, "Step is empty"),
        (PlanStepInvalid, &[], 0, "Step is not valid"),
        (PlanOutsideTravel, &[], 0, "Outside the travel"),
        (SummaryRange, &[], 0, "Range"),
        (SummaryPasses, &[], 1, "1 pass"),
        (SummaryPasses, &[], 2, "2 passes"),
        (ProvenanceCounted, &[], 0, "Counted"),
        (
            NoPreview,
            &[],
            0,
            "No preview: this rig does not send frames.",
        ),
        (RailTravelUnknown, &[], 0, "Rail travel unknown"),
        (CreatedAtStart, &[], 0, "Created at start"),
        (JogSearchingSwept, &["3", "6"], 0, "Searching, swept 3 of 6"),
        (SettingsPrepare, &[], 0, "Prepare"),
        (SettingsAlign, &[], 0, "Align"),
        (SettingsFuse, &[], 0, "Fuse"),
        (SettingsFinish, &[], 0, "Finish"),
        (SettingsMethod, &[], 0, "Method"),
        (AllowedRange, &["1", "7"], 0, "Allowed range 1 to 7"),
        (
            ViolationOutOfRange,
            &["16", "1", "7"],
            0,
            "value 16 is outside the allowed range [1, 7]",
        ),
        (
            ViolationUnknownVariant,
            &["\"medium\"", "soft, hard"],
            0,
            "unknown variant \"medium\", allowed: soft, hard",
        ),
        (
            ViolationTypeMismatch,
            &["float", "bool"],
            0,
            "expected float, found bool",
        ),
        (
            ViolationUnknownKey,
            &["\"levles\"", "levels, mode"],
            0,
            "unknown parameter \"levles\", declared parameters: levels, mode",
        ),
        (ViolationNotFinite, &["NaN"], 0, "value NaN is not finite"),
        (NotANumber, &[], 0, "Not a number"),
        (NotTrueOrFalse, &[], 0, "Not true or false"),
        (
            CannotSetAutomatically,
            &["value NaN is not finite"],
            0,
            "Can't set automatically: value NaN is not finite",
        ),
        (FieldRefused, &["Port", "busy"], 0, "Port: busy"),
        (
            ExportSaved,
            &["Details", "14:05:09"],
            0,
            "Details \u{b7} 14:05:09",
        ),
        (
            PaneMethodTime,
            &["Details", "14:05:09"],
            0,
            "Details 14:05:09",
        ),
    ]
}

fn sample(key: TextKey, values: &[&str], count: usize) -> Text {
    values
        .iter()
        .fold(Text::new(key), |text, value| text.value(*value))
        .count(count)
}

/// A window in English, or in the language the thread selects afterwards.
fn text_window() -> AppWindow {
    common::init_window_backend();
    AppWindow::new().unwrap()
}

// tier: synthetic; layer: GUI view
#[test]
fn every_key_reads_its_english_words() {
    let app = text_window();
    let table = english_table();
    for key in TextKey::ALL {
        assert!(table.iter().any(|row| row.0 == *key), "{key:?} has no row");
    }
    let wrong: Vec<_> = table
        .into_iter()
        .filter_map(|(key, values, count, expected)| {
            let shown = render(&app, &sample(key, values, count));
            (shown != expected).then(|| format!("{key:?} n={count}: {shown:?} != {expected:?}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// tier: synthetic; layer: GUI view
#[test]
fn every_file_dialog_reads_its_english_words() {
    let app = text_window();
    let at = || PathBuf::from("/p/a");
    let project = vec!["FocusForge project"];
    let frames = vec![
        "All supported images",
        "TIFF images",
        "JPEG images",
        "Camera RAW",
    ];
    let mut cases = vec![
        (DialogRequest::Entry, "Choose a folder", vec![]),
        (DialogRequest::FolderAt(at()), "Choose a folder", vec![]),
        (
            DialogRequest::Project,
            "Open a FocusForge project",
            project.clone(),
        ),
        (DialogRequest::Frames, "Add frames", frames.clone()),
        (DialogRequest::Images, "Open images", frames),
        (DialogRequest::SaveProject(at()), "Save project", project),
    ];
    for (format, filter) in [
        (ExportFormat::Tiff, "TIFF image"),
        (ExportFormat::Png, "PNG image"),
        (ExportFormat::Jpeg, "JPEG image"),
        (ExportFormat::Dng, "DNG image"),
    ] {
        let request = DialogRequest::SaveImage(at(), format);
        cases.push((request, "Export image", vec![filter]));
    }
    for (request, title, filters) in &cases {
        let words = render_dialog(&app, request);
        assert_eq!(words.title, *title, "{request:?}");
        assert_eq!(words.filters, *filters, "{request:?}");
    }
    window_language::apply(Some("qps"));
    for (request, title, filters) in &cases {
        let words = render_dialog(&app, request);
        assert_ne!(words.title, *title, "{request:?}");
        assert_eq!(words.filters.len(), filters.len(), "{request:?}");
        for (shown, english) in words.filters.iter().zip(filters) {
            assert_ne!(shown, english, "{request:?}");
        }
        if let DialogRequest::SaveImage(_, format) = request {
            let name = format.id().to_uppercase();
            assert!(words.filters[0].contains(&name), "{:?}", words.filters);
        }
    }
}

// tier: mantis-64; layer: GUI view
#[test]
fn window_chrome_words_follow_the_language() {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    let controller = Arc::new(Mutex::new(common::controller_with_frames(
        "chrome_words",
        2,
    )));
    let _installed = bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        Rc::new(RefCell::new(None)),
    );
    let shell = app.global::<Shell>();
    // The loading caption, the Composite pane's label and both bar titles.
    let shown = || {
        bridge::push_busy(&app, &controller.lock().unwrap());
        bridge::push_stage_view(&app, &controller.lock().unwrap());
        let mut words = vec![shell.get_load_caption(), shell.get_composite_label()];
        for frame in [true, false] {
            if frame {
                shell.invoke_frame_undock_requested();
            } else {
                shell.invoke_composite_undock_requested();
            }
            let window = bridge::comparison_window().expect("the detached window opens");
            words.push(window.get_bar_title());
            bridge::dock_comparison_for_inspection();
        }
        words
    };
    let english = [
        "Loading\u{2026}",
        "Composite",
        "FocusForge \u{2014} Frame",
        "FocusForge \u{2014} Composite",
    ];
    assert_eq!(shown(), english);

    window_language::apply(Some("qps"));
    let untranslated: Vec<_> = shown()
        .into_iter()
        .zip(english)
        .filter(|(shown, english)| shown.is_empty() || shown == english)
        .collect();
    assert!(untranslated.is_empty(), "{untranslated:?}");
}

// tier: mantis-64; layer: GUI view
#[test]
fn stage_card_title_follows_the_language_in_both_windows() {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    let mut controller = common::controller_with_frames("stage_card_words", 2);
    let hold = Arc::new(focusforge_gui::job::AlignHold::default());
    controller.hold_alignment_for_test(Arc::clone(&hold));
    assert!(controller.start_fuse());
    let controller = Arc::new(Mutex::new(controller));
    let _installed = bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        Rc::new(RefCell::new(None)),
    );
    // The card in the docked pane, then in the detached Composite window.
    let shown = || {
        bridge::push_stage_view(&app, &controller.lock().unwrap());
        let docked = app.global::<Shell>().get_stage_card_title();
        app.global::<Shell>().invoke_composite_undock_requested();
        bridge::push_stage_view(&app, &controller.lock().unwrap());
        let window = bridge::comparison_window().expect("the detached window opens");
        let detached = window.get_stage_card_title();
        bridge::dock_comparison_for_inspection();
        [docked, detached]
    };
    assert_eq!(shown(), ["Preparing frames", "Preparing frames"]);

    window_language::apply(Some("qps"));
    let words = shown();
    for title in &words {
        assert!(
            !title.is_empty() && title != "Preparing frames",
            "{words:?}"
        );
    }
    assert_eq!(words[0], words[1]);
    hold.open();
}

// tier: mantis-64; layer: GUI view
#[test]
fn panel_words_follow_the_language() {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    let mut controller = common::controller_with_frames("panel_words", 2);
    // A stored depth past what a 64 px stack supports, and an entry that is no
    // number.
    controller.set_param_value("fuse", "levels", ParamValue::Int(16));
    controller.set_param_text("prepare", "equalize-max-gain", "abc");
    let controller = Arc::new(Mutex::new(controller));
    let _installed = bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        Rc::new(RefCell::new(None)),
    );
    // The four section headings, the two Method labels, then the error lines.
    let shown = || {
        bridge::push_settings_panel(&app, &controller.lock().unwrap());
        let rows: Vec<_> = app.global::<Shell>().get_settings_rows().iter().collect();
        let of = |kind: &'static str| rows.iter().filter(move |row| row.kind == kind);
        let words: Vec<String> = of("heading")
            .chain(of("picker"))
            .map(|row| row.label.to_string())
            .chain(of("error").map(|row| row.value_text.to_string()))
            .collect();
        words
    };
    let english = shown();
    assert_eq!(
        english[..7],
        [
            "Prepare",
            "Align",
            "Fuse",
            "Finish",
            "Method",
            "Method",
            "Not a number"
        ]
    );
    let range = english[7]
        .strip_prefix("Allowed range 1 to ")
        .unwrap_or_else(|| panic!("{english:?}"));
    assert_eq!(english.len(), 8);

    window_language::apply(Some("qps"));
    let pseudo = shown();
    assert_eq!(pseudo.len(), english.len());
    assert!(
        pseudo
            .iter()
            .zip(&english)
            .all(|(shown, was)| !shown.is_empty() && shown != was),
        "{pseudo:?}"
    );
    assert!(
        pseudo[7].contains('1') && pseudo[7].contains(range),
        "{pseudo:?}"
    );
}

// tier: synthetic; layer: GUI view
#[test]
fn every_key_routes_through_the_catalog_with_its_values_intact() {
    let app = text_window();
    let keyed = || {
        english_table()
            .into_iter()
            .filter(|row| row.0 != TextKey::Plain)
    };
    let english: Vec<String> = keyed()
        .map(|(key, values, count, _)| render(&app, &sample(key, values, count)))
        .collect();
    window_language::apply(Some("qps"));
    for ((key, values, count, _), english) in keyed().zip(english) {
        let pseudo = render(&app, &sample(key, values, count));
        assert!(!pseudo.is_empty(), "{key:?}");
        assert_ne!(pseudo, english, "{key:?} is not translated");
        for value in values.iter().filter(|value| english.contains(**value)) {
            assert!(pseudo.contains(value), "{key:?} {value:?}: {pseudo:?}");
        }
    }
}

// tier: synthetic; layer: GUI view
#[test]
fn a_value_holding_placeholder_syntax_is_shown_literally() {
    let app = text_window();
    let file = "{0} {n} \u{dc}bersicht.tif";
    let cause = "bad {} {1} {{";
    let save = Text::new(TextKey::CouldNotSave).value(file).value(cause);
    let skipped = Text::new(TextKey::SubfoldersSkipped).value(file).count(2);
    let frame = "{0} \u{dc}bersicht.tif";
    let big_tiff = Text::new(TextKey::FrameBigTiff).value(frame);
    let trigger = "\"{1}-drag\"";
    let title = "{0} {n} \u{dc}bersicht";
    let closing = Text::new(TextKey::ClosingProject).value(title);
    assert_eq!(render(&app, &closing), format!("Closing {title}"));
    let algorithm = "{0} {n} \u{dc}bersicht";
    let retouch_row = Text::new(TextKey::RetouchOn).value(algorithm);
    let export_line = |key| Text::new(key).value(algorithm).value("14:05:09");
    let retouch_export = export_line(TextKey::ExportRetouchOn);
    let live_export = export_line(TextKey::ExportUnsavedEdits);
    assert_eq!(
        render(&app, &retouch_row),
        format!("Retouch on {algorithm}")
    );
    assert_eq!(
        render(&app, &retouch_export),
        format!("Retouch checkpoint on {algorithm} \u{b7} 14:05:09")
    );
    assert_eq!(
        render(&app, &live_export),
        format!("Unsaved edits on {algorithm} \u{b7} 14:05:09")
    );
    let unknown = Text::new(TextKey::ShortcutsUnknownTrigger)
        .value("settings")
        .value("3")
        .value(trigger);
    assert_eq!(
        render(&app, &big_tiff),
        format!(
            "{frame} is a BigTIFF file, which FocusForge cannot read. Save the frames as \
             standard TIFF and open them again."
        )
    );
    assert_eq!(
        render(&app, &unknown),
        format!("settings:3: unknown trigger {trigger}")
    );
    assert_eq!(
        render(&app, &save),
        format!("Couldn't save {file}: {cause}")
    );
    assert_eq!(
        render(&app, &skipped),
        format!("2 subfolders skipped: {file}")
    );
    assert_eq!(render(&app, &Text::plain(file)), file);
    let rig = "Schrittmotor {0} {n} \u{dc}bersicht";
    let connected = Text::new(TextKey::RigConnected).value(rig);
    assert_eq!(render(&app, &connected), format!("Connected \u{b7} {rig}"));
    assert_eq!(render(&app, &Text::plain(rig)), rig);
    let export = Text::new(TextKey::ExportNotSaved).value(file).value(cause);
    assert_eq!(render(&app, &export), format!("Can't save {file}: {cause}"));
    // The rig editor's values: a kind name, a device, its detail, a field
    // label and a profile error.
    let kind = Text::new(TextKey::RigHeadingTrigger).value(rig);
    let device = Text::new(TextKey::DeviceAutomaticValue).value(rig);
    let detail = Text::new(TextKey::DeviceChoiceAutomaticDetail).value(rig);
    let missing = Text::new(TextKey::ValueMissing).value(rig);
    let refused = Text::plain(format!("{rig}: not a profile"));
    assert_eq!(render(&app, &kind), format!("{rig} trigger"));
    assert_eq!(render(&app, &device), format!("{rig} (automatic)"));
    assert_eq!(render(&app, &detail), format!("{rig} \u{b7} automatic"));
    assert_eq!(render(&app, &missing), format!("{rig} is missing"));
    let motor = "Schrittmotor {0} {n} \u{dc}bersicht";
    let mut run = TestRun::default();
    run.steps = vec![
        Step {
            name: "move",
            status: StepStatus::Failed {
                outcome: Outcome::AxisDidNotMove,
                detail: motor.to_string(),
            },
        },
        Step {
            name: "fire",
            status: StepStatus::NotChecked(motor.to_string()),
        },
    ];
    let rows = run.rows();
    let (failed, skipped_step) = (&rows[1].detail, &rows[3].detail);
    assert_eq!(render(&app, failed), motor);
    assert_eq!(render(&app, skipped_step), format!("Skipped: {motor}"));
    // A backend move error and a sweep error, as the jog bar and the search
    // card hand them on.
    let failure = |kind| CaptureError::new(kind, motor);
    let move_error = JogError::Axis(failure(ErrorKind::RefusedMove)).to_string();
    let sweep_error = failure(ErrorKind::NotConnected).to_string();
    let (jog, sweep) = (Text::plain(&move_error), Text::plain(&sweep_error));
    assert_eq!(render(&app, &jog), move_error);
    assert_eq!(render(&app, &sweep), sweep_error);
    // A shot's missed-frame detail and a capture-crate line of the run card.
    let shot_detail = "Schrittmotor {0} {n} \u{dc}bersicht";
    let no_frame = Text::new(TextKey::LiveNoFrameArrived).value(shot_detail);
    let card_line = Text::plain(shot_detail);
    assert_eq!(
        render(&app, &no_frame),
        format!("No frame arrived: {shot_detail}")
    );
    assert_eq!(render(&app, &card_line), shot_detail);
    // Looked-up fallbacks and a nested text.
    let looked_up = "{0} {n} \u{dc}bersicht";
    let field = Text::new(TextKey::ValueMissing).param("no/schema", "no-id", looked_up);
    let method = Text::new(TextKey::RetouchOn).method("no-such-method", looked_up);
    let braces = "{{ {0} \u{dc}bersicht";
    let auto = Text::new(TextKey::CouldNotSave)
        .value("x")
        .text(Text::plain(braces));
    assert_eq!(render(&app, &field), format!("{looked_up} is missing"));
    assert_eq!(render(&app, &method), format!("Retouch on {looked_up}"));
    assert_eq!(render(&app, &auto), format!("Couldn't save x: {braces}"));

    window_language::apply(Some("qps"));
    assert_eq!(render(&app, &card_line), shot_detail);
    let pseudo = render(&app, &no_frame);
    assert_eq!(pseudo.matches(shot_detail).count(), 1, "{pseudo:?}");
    for (text, values) in [
        (&save, &[file, cause][..]),
        (&skipped, &[file][..]),
        (&big_tiff, &[frame][..]),
        (&unknown, &[trigger][..]),
        (&export, &[file, cause][..]),
        (&closing, &[title][..]),
        (&retouch_row, &[algorithm][..]),
        (&retouch_export, &[algorithm, "14:05:09"][..]),
        (&live_export, &[algorithm, "14:05:09"][..]),
        (&connected, &[rig][..]),
        (&Text::plain(rig), &[rig][..]),
        (failed, &[motor][..]),
        (skipped_step, &[motor][..]),
        (&kind, &[rig][..]),
        (&device, &[rig][..]),
        (&detail, &[rig][..]),
        (&missing, &[rig][..]),
        (&refused, &[rig][..]),
        (&jog, &[motor][..]),
        (&sweep, &[motor][..]),
        (&field, &[looked_up][..]),
        (&method, &[looked_up][..]),
        (&auto, &[braces][..]),
    ] {
        let shown = render(&app, text);
        for value in values {
            assert_eq!(shown.matches(value).count(), 1, "{value:?} in {shown:?}");
        }
    }
    assert_eq!(render(&app, &Text::plain(file)), file);
    assert_title_shown_once(&app, title);
    window_language::apply(Some("en"));
    assert_title_shown_once(&app, title);
}

// tier: synthetic; layer: GUI view
#[test]
fn a_looked_up_value_follows_the_language() {
    let app = text_window();
    let label = Text::new(TextKey::ValueMissing).param("project/finish", "auto-crop", "Auto-crop");
    let method = Text::new(TextKey::RetouchOn).method("weighted-average", "Soft transitions");
    let nested = Text::new(TextKey::CouldNotSave)
        .value("a.tif")
        .text(Text::new(TextKey::SetupFailed));
    let shown = || [&label, &method, &nested].map(|text| render(&app, text));
    let english = [
        "Auto-crop is missing",
        "Retouch on Soft transitions",
        "Couldn't save a.tif: Setup failed",
    ];
    assert_eq!(shown(), english);

    window_language::apply(Some("qps"));
    let [label, method, nested] = shown();
    assert!(!label.contains("Auto-crop"), "{label:?}");
    assert!(!method.contains("Soft transitions"), "{method:?}");
    assert!(!nested.contains("Setup failed"), "{nested:?}");
    assert!(nested.contains("a.tif"), "{nested:?}");
}

/// A project title worded into a merge side that the merge body takes as its
/// value, and one as the file name of a refused open.
fn assert_title_shown_once(app: &AppWindow, title: &str) {
    let side = Text::new(TextKey::MergeSide).value(title).count(2);
    let body = Text::new(TextKey::MergeBody)
        .value(render(app, &side))
        .value("other");
    let refused = Text::new(TextKey::ProjectCouldNotOpen).value(title);
    for text in [&body, &refused] {
        let shown = render(app, text);
        assert_eq!(shown.matches(title).count(), 1, "{title:?} in {shown:?}");
    }
}

// tier: synthetic; layer: GUI view
#[test]
fn a_question_body_joins_its_counted_phrases() {
    common::init_window_backend();
    let phrases = [
        (
            TextKey::UnsavedStrokes,
            ["1 unsaved brush stroke", "2 unsaved brush strokes"],
        ),
        (
            TextKey::UnsavedCheckpoints,
            ["1 unsaved checkpoint", "2 unsaved checkpoints"],
        ),
        (
            TextKey::CheckpointsToDelete,
            ["1 checkpoint to delete", "2 checkpoints to delete"],
        ),
    ];
    for count in [1, 2] {
        // Every non-empty choice of the three phrases.
        for chosen in 1..8 {
            let (body, words): (Vec<Text>, Vec<&str>) = phrases
                .iter()
                .enumerate()
                .filter(|(i, _)| chosen & (1 << i) != 0)
                .map(|(_, (key, words))| (Text::new(*key).count(count), words[count - 1]))
                .unzip();
            assert_eq!(english_phrases(&body), format!("{}.", words.join(", ")));
        }
    }
}

#[derive(Default)]
struct CatalogEntry {
    msgid: String,
    plural: String,
    /// `msgstr`, or `msgstr[n]` in order.
    translations: Vec<String>,
    references: String,
}

/// Every entry of `file` under the translations directory.
fn catalog_entries(file: &str) -> Vec<CatalogEntry> {
    let catalog = std::fs::read_to_string(common::ui_dir().join("../translations").join(file))
        .unwrap_or_else(|error| panic!("{file}: {error}"));
    catalog
        .split("\n\n")
        .map(|block| {
            let mut entry = CatalogEntry::default();
            let mut field: Option<&mut String> = None;
            for line in block.lines() {
                let quoted = if let Some(rest) = line.strip_prefix("#: ") {
                    entry.references = format!("{} {rest}", entry.references);
                    continue;
                } else if let Some(rest) = line.strip_prefix("msgid_plural ") {
                    field = Some(&mut entry.plural);
                    rest
                } else if let Some(rest) = line.strip_prefix("msgid ") {
                    field = Some(&mut entry.msgid);
                    rest
                } else if line.starts_with("msgstr") {
                    entry.translations.push(String::new());
                    field = entry.translations.last_mut();
                    line.split_once(' ').expect("a quoted translation").1
                } else if line.starts_with('"') {
                    line
                } else {
                    field = None;
                    continue;
                };
                if let Some(field) = field.as_deref_mut() {
                    let body = &quoted[1..quoted.len() - 1];
                    field.push_str(&body.replace("\\\"", "\"").replace("\\n", "\n"));
                }
            }
            entry
        })
        .collect()
}

// tier: mantis-64; layer: GUI view
#[test]
fn the_product_name_stays_unchanged_in_every_language() {
    let names = |text: &str| text.matches("FocusForge").count();
    for language in catalog_languages() {
        let mut translated = 0;
        for entry in catalog_entries(&format!("{language}/LC_MESSAGES/focusforge-ui.po")) {
            for (form, translation) in entry.translations.iter().enumerate() {
                let source = if form == 0 {
                    &entry.msgid
                } else {
                    &entry.plural
                };
                if names(source) == 0 || translation.is_empty() {
                    continue;
                }
                translated += 1;
                assert_eq!(
                    names(translation),
                    names(source),
                    "{language}: {source:?} reads {translation:?}"
                );
            }
        }
        assert!(
            language != "qps" || translated > 0,
            "the pseudo-language translates every entry"
        );
    }

    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    let controller = Arc::new(Mutex::new(common::controller_with_frames(
        "product_name",
        2,
    )));
    let _installed = bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        Rc::new(RefCell::new(None)),
    );
    let shell = app.global::<Shell>();
    window_language::apply(Some("qps"));
    for frame in [true, false] {
        if frame {
            shell.invoke_frame_undock_requested();
        } else {
            shell.invoke_composite_undock_requested();
        }
        let window = bridge::comparison_window().expect("the detached window opens");
        let title = window.get_bar_title();
        assert!(title.starts_with("FocusForge "), "{title:?}");
        bridge::dock_comparison_for_inspection();
    }
}

// tier: synthetic; layer: GUI view
#[test]
fn every_key_has_one_template_entry_and_its_own_words() {
    let app = text_window();
    let placeholders = ["{0}", "{1}", "{2}", "{3}", "{4}"];
    let entries: Vec<_> = catalog_entries("focusforge-ui.pot")
        .into_iter()
        .filter(|entry| entry.references.contains("crates/ui/ui/texts.slint"))
        .collect();
    let keys: Vec<_> = TextKey::ALL
        .iter()
        .filter(|key| **key != TextKey::Plain)
        .collect();
    let mut shown = std::collections::BTreeMap::<String, Vec<&TextKey>>::new();
    for key in &keys {
        let text = sample(**key, &placeholders, 2);
        let english = render(&app, &text);
        assert!(!english.is_empty(), "{key:?}");
        shown.entry(english).or_default().push(key);
    }
    // A word with two meanings is two keys with two entries, so each can be
    // translated on its own.
    let shared: Vec<_> = shown
        .iter()
        .filter(|(_, keys)| keys.len() > 1)
        .map(|(english, keys)| (english.as_str(), keys.len()))
        .collect();
    assert_eq!(
        shared,
        [("Connect", 2), ("Frame", 2), ("Frames", 2)],
        "words shown by more than one key"
    );
    for (english, keys) in &shown {
        let matching = entries
            .iter()
            .filter(|entry| {
                let source = if entry.plural.is_empty() {
                    &entry.msgid
                } else {
                    &entry.plural
                };
                source.replace("{n}", "2") == *english
            })
            .count();
        assert_eq!(matching, keys.len(), "{keys:?}: {english:?}");
    }
    assert_eq!(entries.len(), keys.len(), "an entry without a key");
}

/// Italian needs nouns where the rig editor and the connection test name
/// frames and the connection, and the verbs and counts of the places that
/// share the English word.
// tier: synthetic; layer: GUI view
#[test]
fn a_word_with_two_meanings_reads_its_own_entry() {
    let dirs = temp_dirs("two-meanings");
    let window = opened("it", "grbl rail", (1200, 760), &dirs);
    let column = window
        .app
        .global::<Shell>()
        .get_rig_editor()
        .columns
        .row_data(2)
        .expect("the frames column");
    assert_eq!(column.name, "frames");
    let read = |key| say(&window, Text::new(key));
    assert_eq!(
        [
            column.title.to_string(),
            read(TextKey::StepConnect),
            read(TextKey::StepFrame),
        ],
        ["Immagini", "Connessione", "Immagine"],
        "the rig editor's column and the test's steps"
    );
    assert_eq!(
        [
            read(TextKey::Frames),
            read(TextKey::RigConnect),
            read(TextKey::Frame),
        ],
        ["Scatti", "Connetti", "Scatto"],
        "the Images panel heading, the rig header button and the pane label"
    );
}

// tier: synthetic; layer: GUI view
#[test]
fn every_cap_word_has_a_template_entry_as_a_keyboard_key() {
    let template =
        std::fs::read_to_string(common::ui_dir().join("../translations/focusforge-ui.pot"))
            .expect("the template");
    let caps: Vec<_> = english_table()
        .into_iter()
        .filter(|(key, ..)| {
            let name = format!("{key:?}");
            name.starts_with("Cap") && !name.starts_with("Capture")
        })
        .collect();
    assert_eq!(caps.len(), 14);
    for (key, .., word) in caps {
        let entry = format!("\nmsgctxt \"keyboard key\"\nmsgid \"{word}\"\n");
        assert!(
            template.split("\n\n").any(|block| {
                block.contains(&entry) && block.contains("crates/ui/ui/texts.slint")
            }),
            "{key:?}: {word:?}"
        );
    }
}

// tier: synthetic; layer: GUI view
#[test]
fn language_row_texts_are_template_entries() {
    let translations = common::ui_dir().join("../translations");
    let template =
        std::fs::read_to_string(translations.join("focusforge-ui.pot")).expect("the template");
    for (context, msgid) in [
        ("Appearance tab, section heading", "Language"),
        ("Appearance tab, row label", "Language"),
        ("Appearance tab, selector name", "Language"),
        ("Appearance tab, language option", "System language"),
        (
            "Appearance tab, language restart note",
            "Takes effect after a restart.",
        ),
    ] {
        let entry = format!("\nmsgctxt \"{context}\"\nmsgid \"{msgid}\"\n");
        assert!(
            template.split("\n\n").any(|block| {
                block.contains(&entry) && block.contains("settings_modal/appearance_tab.slint")
            }),
            "{context}: {msgid:?}"
        );
    }

    let kept =
        std::fs::read_to_string(translations.join("kept-literals.tsv")).expect("the kept literals");
    let entries = catalog_entries("focusforge-ui.pot");
    for name in ["English", "Deutsch", "Français", "Español", "Italiano"] {
        assert!(
            !entries.iter().any(|entry| entry.msgid == name),
            "{name} is offered for translation"
        );
        let row = format!("crates/ui/ui/shell/settings_modal/appearance_tab.slint\t{name}\t");
        assert!(kept.contains(&row), "{name} has no kept-literal row");
    }
}

/// The Images panel and the left pane label as the window shows them.
struct PanelWords {
    note: String,
    headings: Vec<String>,
    positions: Vec<String>,
    frame_names: Vec<String>,
    badges: Vec<String>,
    strokes: Vec<String>,
    methods: Vec<String>,
    pane: String,
}

fn panel_words(app: &AppWindow, controller: &Arc<Mutex<AppController>>) -> PanelWords {
    bridge::push_images_panel(app, &controller.lock().unwrap());
    bridge::repaint(app, controller, &common::empty_canvas());
    let shell = app.global::<Shell>();
    let rows: Vec<_> = shell.get_images_rows().iter().collect();
    let of = |kind: &'static str| rows.iter().filter(move |row| row.kind == kind);
    PanelWords {
        note: shell.get_images_header_note().into(),
        headings: of("heading").map(|row| row.name.to_string()).collect(),
        positions: of("frame")
            .map(|row| row.position_text.to_string())
            .collect(),
        frame_names: of("frame").map(|row| row.full_name.to_string()).collect(),
        badges: of("checkpoint")
            .flat_map(|row| row.badges.iter().map(|badge| badge.to_string()))
            .collect(),
        strokes: of("checkpoint")
            .map(|row| row.strokes.to_string())
            .filter(|strokes| !strokes.is_empty())
            .collect(),
        methods: of("checkpoint").map(|row| row.method.to_string()).collect(),
        pane: shell.get_frame_label().into(),
    }
}

// tier: mantis-64; layer: GUI view
#[test]
fn images_panel_and_pane_label_follow_the_window_language() {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    let mut controller = common::controller_with_frames("images_panel_words", 3);
    common::fuse(&mut controller);
    common::stop_editing(&mut controller);
    controller.toggle_frame_excluded(1);
    // Rows are published only inside the list's viewport.
    controller.set_images_viewport_height(10_000.0);
    let controller = Arc::new(Mutex::new(controller));

    let english = panel_words(&app, &controller);
    assert_eq!(english.note, "1 excluded");
    assert_eq!(english.positions, ["Frame 1", "Frame 2", "Frame 3"]);
    assert_eq!(english.pane, english.frame_names[0]);
    window_language::apply(Some("qps"));
    let pseudo = panel_words(&app, &controller);
    assert!(!pseudo.note.is_empty() && pseudo.note != english.note);
    for (number, (shown, was)) in pseudo.positions.iter().zip(&english.positions).enumerate() {
        assert!(shown != was, "{shown:?}");
        assert!(shown.contains(&(number + 1).to_string()), "{shown:?}");
    }
    assert_eq!(pseudo.frame_names, english.frame_names);
    assert_eq!(pseudo.pane, english.pane, "a file name is a value");

    window_language::apply(Some("en"));
    let (id, time) = {
        let mut controller = controller.lock().unwrap();
        common::open_session(&mut controller);
        common::retouch(&mut controller, &[20]);
        let rows = controller.images_panel().rows;
        let (index, row) = rows
            .iter()
            .enumerate()
            .find(|(_, row)| row.key.as_deref() == Some("held:1"))
            .expect("the saved retouch is listed");
        controller.select_image_row(index);
        (row.method.clone(), row.trailing_text.clone())
    };
    let english = panel_words(&app, &controller);
    assert_eq!(english.headings, ["Results", "Frames"]);
    assert_eq!(english.badges, ["Base", "Unsaved", "Fusion", "Unsaved"]);
    assert_eq!(english.strokes, ["\u{b7} 1 stroke"]);
    let method = focusforge_core::registry::find_stack(&id)
        .expect("a fuse records a registered method")
        .display_name();
    // Every Results row, the unsaved ones included, holds the same fuse.
    assert!(!english.methods.is_empty());
    assert!(
        english.methods.iter().all(|shown| shown == method),
        "{:?}",
        english.methods
    );
    assert_eq!(
        english.pane,
        format!("Checkpoint \u{b7} {method} {time} \u{b7} 1 stroke")
    );

    window_language::apply(Some("qps"));
    let pseudo = panel_words(&app, &controller);
    for (shown, was) in [
        (&pseudo.headings, &english.headings),
        (&pseudo.badges, &english.badges),
        (&pseudo.strokes, &english.strokes),
        (&pseudo.methods, &english.methods),
    ] {
        assert_eq!(shown.len(), was.len());
        assert!(
            shown
                .iter()
                .zip(was)
                .all(|(shown, was)| !shown.is_empty() && shown != was),
            "{shown:?}"
        );
    }
    assert!(!pseudo.pane.contains("Checkpoint") && !pseudo.pane.contains("stroke"));
    assert!(
        pseudo
            .pane
            .contains(&format!("{} {time}", pseudo.methods[0])),
        "{}",
        pseudo.pane
    );
}
