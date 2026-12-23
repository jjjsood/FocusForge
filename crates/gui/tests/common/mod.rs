// SPDX-License-Identifier: GPL-3.0-only

//! Path helpers shared by this crate's integration tests, resolving upward
//! from `CARGO_MANIFEST_DIR`, the idiom `crates/core/tests/common/mod.rs`
//! already established -- never a literal `../..` string.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use focusforge_core::io::{Rect, TiffSpec, TiffWriter};
use focusforge_core::params::{ParamKind, ParamValue};
use focusforge_core::tile::SampleFormat;
use focusforge_gui::function_registry::FunctionId;
use focusforge_gui::job::Op;
use focusforge_gui::settings_panel::slider_fraction;
use focusforge_gui::texts::{self, Text};
use focusforge_gui::{AppController, AppWindow, OpenAs, OpenOutcome, ShellEvent, ShellMode};
use i_slint_backend_testing::{ElementHandle, ElementQuery};
use slint::ComponentHandle;
use slint::platform::{PointerEventButton, WindowEvent};

#[cfg(feature = "capture-simulator")]
pub mod capture;

#[path = "../../../core/tests/common/reference_stack.rs"]
mod reference_stack;
#[allow(unused_imports)]
pub use reference_stack::reference_stack_dir;

/// Whether this build draws the key caps the Mac way.
pub const MAC: bool = cfg!(target_os = "macos");

/// The caps this platform draws for a chord written in the Linux and Windows
/// words, modifiers in `Ctrl`, `Shift`, `Alt`, `Space` order ahead of the key.
#[allow(dead_code)]
pub fn drawn_caps(words: &[&str]) -> Vec<String> {
    let mut words = words.to_vec();
    if MAC {
        // Stable: `Space` and the key keep their places behind the three.
        words.sort_by_key(|&word| match word {
            "Alt" => 0,
            "Shift" => 1,
            "Ctrl" => 2,
            _ => 3,
        });
    }
    words
        .into_iter()
        .map(|word| match word {
            "Alt" if MAC => "\u{2325}",
            "Shift" if MAC => "\u{21E7}",
            "Ctrl" if MAC => "\u{2318}",
            word => word,
        })
        .map(str::to_string)
        .collect()
}

/// [`drawn_caps`] written out as one chord.
#[allow(dead_code)]
pub fn drawn_chord(words: &[&str]) -> String {
    drawn_caps(words).join(if MAC { "" } else { " + " })
}

/// The `Ctrl` cap of a window that words it `word`: a Mac draws the Command
/// glyph in every language.
#[allow(dead_code)]
pub fn drawn_ctrl_cap(word: String) -> String {
    if MAC { "\u{2318}".into() } else { word }
}

/// `crates/gui/../..` -- the workspace root.
pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

/// `crates/ui/ui` -- the `.slint` source tree.
///
/// `#[allow(dead_code)]`: each integration test file compiles this shared
/// module into its own binary crate, and not every one of this crate's test
/// binaries calls every helper here (`icons.rs` does not need `ui_dir`).
#[allow(dead_code)]
pub fn ui_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../ui/ui")
}

/// `assets/fonts` at the workspace root.
#[allow(dead_code)]
pub fn fonts_dir() -> PathBuf {
    workspace_root().join("assets").join("fonts")
}

/// `assets/icons` at the workspace root.
#[allow(dead_code)]
pub fn icons_dir() -> PathBuf {
    workspace_root().join("assets").join("icons")
}

/// `crates/gui/src` -- this crate's own hand-written Rust, for source scans
/// (`controller_api_is_slint_free`, `checkpoint_panel_touches_no_storage`).
#[allow(dead_code)]
pub fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

/// Every `.slint` file under `dir`, recursively -- no external crate, this
/// crate's own `.slint` tree is small.
#[allow(dead_code)]
pub fn find_slint_files(dir: &Path) -> Vec<PathBuf> {
    find_files_with_extension(dir, "slint")
}

/// Every `.rs` file under `dir`, recursively.
#[allow(dead_code)]
pub fn find_rust_files(dir: &Path) -> Vec<PathBuf> {
    find_files_with_extension(dir, "rs")
}

/// `contents` with every line whose trimmed start is `//` dropped -- code
/// only, so a source-scanning test does not trip on what a comment merely
/// talks about.
#[allow(dead_code)]
pub fn strip_line_comments(contents: &str) -> String {
    contents
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Production Rust before this crate's conventional test-only module. Source
/// architecture scans enforce shipped code, not fixture identifiers.
#[allow(dead_code)]
pub fn production_rust_source(contents: &str) -> &str {
    ["", "pub(crate) "]
        .iter()
        .find_map(|visibility| {
            contents.split_once(&format!("\n#[cfg(test)]\n{visibility}mod tests {{"))
        })
        .map_or(contents, |(production, _)| production)
}

fn find_files_with_extension(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(find_files_with_extension(&path, ext));
        } else if path.extension().and_then(|e| e.to_str()) == Some(ext) {
            out.push(path);
        }
    }
    out
}

/// `fixtures/<set>/frames/<index>.tif` -- `set` names a fixture directory
/// under `fixtures/` (`"mantis-64"`, `"mantis-512"`), `index` the frame's own
/// two-digit position in it. Panics, naming the path, when that frame does
/// not exist.
#[allow(dead_code)]
pub fn fixture_frame(set: &str, index: usize) -> PathBuf {
    let path = workspace_root()
        .join("fixtures")
        .join(set)
        .join("frames")
        .join(format!("{index:02}.tif"));
    assert!(path.is_file(), "no fixture frame at {}", path.display());
    path
}

/// Copies `mantis-64` fixture frame `source_index` into `dest_dir` as `name`.
#[allow(dead_code)]
pub fn copy_frame(dest_dir: &Path, name: &str, source_index: usize) {
    copy_frame_from("mantis-64", dest_dir, name, source_index);
}

/// A `width` x `height` classic little-endian TIFF of 8-bit RGBA samples
/// (`ExtraSamples` = unassociated alpha): one uncompressed strip, chunky.
#[allow(dead_code)]
pub fn write_rgba8_frame(path: &Path, width: u32, height: u32) {
    const ENTRIES: u16 = 11;
    let bits_at = 8 + 2 + u32::from(ENTRIES) * 12 + 4;
    let strip_at = bits_at + 8;
    let strip_len = width * height * 4;
    let mut bytes = b"II*\0".to_vec();
    bytes.extend(8u32.to_le_bytes());
    bytes.extend(ENTRIES.to_le_bytes());
    // (tag, type, count, value): type 3 = SHORT, 4 = LONG.
    for (tag, kind, count, value) in [
        (256u16, 4u16, 1u32, width),
        (257, 4, 1, height),
        (258, 3, 4, bits_at),
        (259, 3, 1, 1),
        (262, 3, 1, 2),
        (273, 4, 1, strip_at),
        (277, 3, 1, 4),
        (278, 4, 1, height),
        (279, 4, 1, strip_len),
        (284, 3, 1, 1),
        (338, 3, 1, 2),
    ] {
        bytes.extend(tag.to_le_bytes());
        bytes.extend(kind.to_le_bytes());
        bytes.extend(count.to_le_bytes());
        bytes.extend(value.to_le_bytes());
    }
    bytes.extend(0u32.to_le_bytes());
    for _ in 0..4 {
        bytes.extend(8u16.to_le_bytes());
    }
    bytes.extend((0..strip_len).map(|i| (i % 251) as u8));
    std::fs::write(path, bytes).expect("the RGBA frame must write");
}

/// [`copy_frame`] from the fixture set `set`.
#[allow(dead_code)]
pub fn copy_frame_from(set: &str, dest_dir: &Path, name: &str, source_index: usize) {
    std::fs::create_dir_all(dest_dir).unwrap();
    std::fs::copy(fixture_frame(set, source_index), dest_dir.join(name))
        .expect("fixture frame must copy");
}

/// Runs the calling test again alone in a child process, for a test that
/// reads or sets process-global state: the timing accounting, the GPU backend,
/// the save folder. `test` is the full libtest name,
/// `<module>::<test>`. Returns true in the parent, which is done.
#[allow(dead_code)]
pub fn ran_in_child(test: &str) -> bool {
    const CHILD: &str = "FOCUSFORGE_GUI_ISOLATED_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let output =
        std::process::Command::new(std::env::current_exe().expect("the test binary has a path"))
            .args(["--exact", test, "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .expect("the isolated test starts");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "the isolated test passes: {}\n{stdout}{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    // A name that matches nothing passes with zero tests run.
    assert!(
        stdout.contains("1 passed;"),
        "`{test}` names exactly one test of this binary:\n{stdout}"
    );
    true
}

/// A fresh, empty renderer cell for `bridge::install`, with no project's
/// planes loaded yet.
#[allow(dead_code)]
pub fn empty_canvas() -> Rc<RefCell<focusforge_gui::bridge::Canvas>> {
    Rc::new(RefCell::new(focusforge_gui::bridge::Canvas::default()))
}

/// A fresh, empty directory under `CARGO_TARGET_TMPDIR`, named `name` --
/// removed first if an earlier run left one behind.
#[allow(dead_code)]
pub fn tree(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp tree must be creatable");
    dir
}

/// A controller with nothing open whose ledger, staging and held checkpoints
/// live under a fresh directory named for `name`.
#[allow(dead_code)]
pub fn scratch_controller(name: &str) -> AppController {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree(&format!("{name}_scratch")));
    controller
}

/// `controller_with_frames` plus a second unsaved project of two frames, so
/// the window has two tabs and the second one is active.
#[allow(dead_code)]
pub fn controller_with_two_stacks(name: &str) -> AppController {
    let mut controller = controller_with_frames(name, 3);
    let second = tree(&format!("{name}_second_frames"));
    for i in 0..2 {
        copy_frame(&second, &format!("s{i}.tif"), i + 1);
    }
    assert!(matches!(
        open_and_settle(&mut controller, &[second]),
        OpenOutcome::Opened(_)
    ));
    controller
}

/// The project tab at `index`, found by role and its `tab-<index>` label.
#[allow(dead_code)]
pub fn tab(
    app: &focusforge_gui::AppWindow,
    index: usize,
) -> i_slint_backend_testing::ElementHandle {
    use i_slint_backend_testing::{AccessibleRole, ElementQuery};
    let label = format!("tab-{index}");
    ElementQuery::from_root(app)
        .match_accessible_role(AccessibleRole::Tab)
        .find_all()
        .into_iter()
        .find(|t| t.accessible_label().as_deref() == Some(label.as_str()))
        .unwrap_or_else(|| panic!("no tab labelled {label:?}"))
}

/// Pushes the images panel again once the list has measured itself or moved,
/// which the bridge does on `ImagesScrolled` and a headless window never
/// runs.
#[allow(dead_code)]
pub fn republish_after_layout(
    app: &focusforge_gui::AppWindow,
    controller: &Arc<Mutex<AppController>>,
) {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    focusforge_gui::bridge::push_images_panel(app, &controller.lock().unwrap());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
}

/// Advances mock time by `Theme.motion-fast` (150 ms), so an overlay that
/// slides in on opening sits at its settled place: until then its content is
/// clipped and neither found by a query nor hit by a click.
#[allow(dead_code)]
pub fn settle_slide() {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(150));
    slint::platform::update_timers_and_animations();
}

/// The `index`-th image row of the images pane, counted from the top.
#[allow(dead_code)]
pub fn image_row(
    app: &focusforge_gui::AppWindow,
    index: usize,
) -> i_slint_backend_testing::ElementHandle {
    let mut rows: Vec<_> = i_slint_backend_testing::ElementQuery::from_root(app)
        .match_id("FFImageRow::area")
        .find_all()
        .into_iter()
        .filter(|r| r.size().width > 0.0)
        .collect();
    rows.sort_by(|a, b| {
        a.absolute_position()
            .y
            .partial_cmp(&b.absolute_position().y)
            .unwrap()
    });
    assert!(
        index < rows.len(),
        "no image row {index}, {} mounted",
        rows.len()
    );
    rows.remove(index)
}

/// The "+" box at the end of the tab strip.
#[allow(dead_code)]
pub fn plus_button(app: &focusforge_gui::AppWindow) -> i_slint_backend_testing::ElementHandle {
    i_slint_backend_testing::ElementQuery::from_root(app)
        .match_id("FFTabStrip::plus-button")
        .find_first()
        .expect("the tab strip has a plus button")
}

/// The loading indicator panel's drawn opacity, 0 while the panel is hidden.
///
/// The panel's opacity is animated, and a headless window keeps the last
/// value it read: read it once before the gate opens, then again after.
#[allow(dead_code)]
pub fn loading_indicator_opacity(app: &focusforge_gui::AppWindow) -> f32 {
    ElementHandle::find_by_element_id(app, "FFLoadingIndicator::panel")
        .next()
        .map_or(0.0, |panel| panel.computed_opacity())
}

/// Whether `outer`'s rectangle contains `inner`'s entirely, in window
/// coordinates.
#[allow(dead_code)]
pub fn covers(
    outer: &i_slint_backend_testing::ElementHandle,
    inner: &i_slint_backend_testing::ElementHandle,
) -> bool {
    const EPSILON: f32 = 0.01;
    let (outer_at, outer_size) = (outer.absolute_position(), outer.size());
    let (inner_at, inner_size) = (inner.absolute_position(), inner.size());
    outer_at.x <= inner_at.x + EPSILON
        && outer_at.y <= inner_at.y + EPSILON
        && inner_at.x + inner_size.width <= outer_at.x + outer_size.width + EPSILON
        && inner_at.y + inner_size.height <= outer_at.y + outer_size.height + EPSILON
}

/// A controller with one unsaved project open over `count` copied
/// `mantis-64` frames (`00.tif`, `01.tif`, ... in fixture order), its own
/// scratch root under `CARGO_TARGET_TMPDIR`, aligning with `dummy-align`,
/// which always converges.
#[allow(dead_code)]
pub fn controller_with_frames(name: &str, count: usize) -> AppController {
    let mut controller = controller_with_frames_from("mantis-64", name, count);
    controller.set_align_algorithm("dummy-align");
    controller
}

/// [`controller_with_frames`] over the fixture set `set`, on the default
/// aligner.
#[allow(dead_code)]
pub fn controller_with_frames_from(set: &str, name: &str, count: usize) -> AppController {
    let mut controller = AppController::new();
    open_frames_from(&mut controller, set, name, count);
    controller.set_scratch_root_for_test(tree(&format!("{name}_scratch")));
    controller
}

/// Writes `count` frames of 1024 x 1024 px under `root`, each a 2 x 2 tiling
/// of a fixture frame, so a run has more than one tile.
#[allow(dead_code)]
fn write_tiled_frames(root: &Path, count: usize) {
    use focusforge_core::io::TiffStack;
    const SIDE: u32 = 512;
    for i in 0..count {
        let source = TiffStack::open_files(&[fixture_frame("mantis-512", i)])
            .expect("the fixture frame opens");
        let tile = source
            .read_tile(0, Rect::new(0, 0, SIDE, SIDE))
            .expect("the fixture frame reads")
            .samples;
        let row = SIDE as usize * 3;
        let mut samples = Vec::with_capacity(4 * tile.len());
        for _ in 0..2 {
            for line in tile.chunks(row) {
                samples.extend_from_slice(line);
                samples.extend_from_slice(line);
            }
        }
        let mut writer = TiffWriter::create(
            &root.join(format!("{i:02}.tif")),
            TiffSpec {
                width: 2 * SIDE,
                height: 2 * SIDE,
                samples_per_pixel: 3,
                description: None,
            },
        )
        .expect("the tiled frame is created");
        writer
            .write_tile(Rect::new(0, 0, 2 * SIDE, 2 * SIDE), &samples)
            .expect("the tiled frame is written");
        writer.finish().expect("the tiled frame is finished");
    }
}

/// A controller over `count` tiled frames (four tiles each) on `dummy-align`,
/// with a memory cap that keeps one tile in flight so a poll or a cancel
/// catches the result half grown.
#[allow(dead_code)]
pub fn tiled_controller(name: &str, count: usize) -> AppController {
    let root = tree(&format!("{name}_frames"));
    write_tiled_frames(&root, count);
    let mut controller = AppController::new();
    assert!(matches!(
        open_and_settle(&mut controller, &[root]),
        OpenOutcome::Opened(_)
    ));
    controller.set_scratch_root_for_test(tree(&format!("{name}_scratch")));
    controller.set_align_algorithm("dummy-align");
    controller.set_host_memory_cap("64MiB");
    controller
}

/// Copies the first `count` frames of fixture set `set` into a fresh
/// `{name}_frames` directory and opens it as a new active tab on the default
/// aligner. Returns that directory.
#[allow(dead_code)]
pub fn open_frames_from(
    controller: &mut AppController,
    set: &str,
    name: &str,
    count: usize,
) -> PathBuf {
    let root = tree(&format!("{name}_frames"));
    for i in 0..count {
        copy_frame_from(set, &root, &format!("{i:02}.tif"), i);
    }
    assert!(matches!(
        open_and_settle(controller, std::slice::from_ref(&root)),
        OpenOutcome::Opened(_)
    ));
    root
}

/// [`open_frames_from`] over `mantis-64`, then `dummy-align`: an algorithm
/// that always converges keeps every run clean, so a test that is not about
/// alignment never parks on an unaligned frame.
#[allow(dead_code)]
pub fn open_mantis64_tab(controller: &mut AppController, name: &str, count: usize) -> PathBuf {
    let root = open_frames_from(controller, "mantis-64", name, count);
    controller.set_align_algorithm("dummy-align");
    root
}

/// [`open_mantis64_tab`] over two frames, then overwrites the
/// second with bytes the TIFF reader refuses, so a fuse of it fails inside the
/// pipeline.
#[allow(dead_code)]
pub fn open_unreadable_frames(controller: &mut AppController, name: &str) -> PathBuf {
    let root = open_mantis64_tab(controller, name, 2);
    std::fs::write(root.join("01.tif"), b"not a tiff").unwrap();
    root
}

/// [`open_frames_from`] over `set` into `{name}_{set}_frames`, then
/// `dummy-align`. The set is part of the directory so one `name` opens on two
/// sets.
#[allow(dead_code)]
pub fn open_fixture_tab(
    controller: &mut AppController,
    name: &str,
    set: &str,
    count: usize,
) -> PathBuf {
    let root = open_frames_from(controller, set, &format!("{name}_{set}"), count);
    controller.set_align_algorithm("dummy-align");
    root
}

/// An unsaved tab over three copied `mantis-64` frames with `fuses` in-memory
/// fused checkpoints, the newest one current. The fuse leaves the tab in the
/// editor.
#[allow(dead_code)]
pub fn fused_tab(name: &str, fuses: usize) -> AppController {
    let mut controller = controller_with_frames(name, 3);
    for _ in 0..fuses {
        assert!(controller.start_fuse());
        settle_all(&mut controller);
    }
    assert_eq!(controller.checkpoint_count(), Some(fuses));
    controller
}

/// A controller in editor mode over a tab with a finished stack.
#[allow(dead_code)]
pub fn editor_controller(name: &str) -> AppController {
    let mut controller = fused_tab(name, 1);
    assert!(controller.set_mode(ShellMode::Editor));
    controller
}

/// [`editor_controller`] with the function search turned on.
#[allow(dead_code)]
pub fn searchable_editor_controller(name: &str) -> AppController {
    let mut controller = editor_controller(name);
    controller.set_function_bar_capacity(1);
    controller
}

/// Names the functions for the search as the English window does, for a
/// controller no window is installed over.
#[allow(dead_code)]
pub fn install_english_function_names(controller: &mut AppController) {
    let names = FunctionId::ALL.map(|id| (id, texts::english(&Text::new(id.entry().label))));
    controller.set_function_search_words(names.to_vec());
}

/// A controller over three `mantis-64` frames, brightness equalization on
/// with target 0.5 and max gain 1.25 (so every frame clamps), `excluded`
/// frame left out, and one fuse started and settled.
#[allow(dead_code)]
pub fn every_frame_clamps(name: &str, excluded: Option<usize>) -> AppController {
    let mut controller = controller_with_frames(name, 3);
    controller.set_param_value("prepare", "equalize", ParamValue::Bool(true));
    controller.set_param_value("prepare", "equalize-target", ParamValue::Float(0.5));
    controller.set_param_value("prepare", "equalize-max-gain", ParamValue::Float(1.25));
    if let Some(index) = excluded {
        controller.toggle_frame_excluded(index);
    }
    assert!(controller.start_fuse());
    wait_for_settle(&mut controller, SETTLE);
    controller
}

/// Settles every run, the live one and each one promoted from the queue.
#[allow(dead_code)]
pub fn settle_all(controller: &mut AppController) {
    while wait_for_settle(controller, SETTLE).is_some() {}
}

/// Saves the active, never-saved tab to the path the save dialog proposes.
#[allow(dead_code)]
pub fn save_to_proposed(controller: &mut AppController) -> PathBuf {
    let mut target = None;
    assert!(save_and_settle(controller, |proposed| {
        target = Some(proposed.to_path_buf());
        target.clone()
    }));
    target.expect("a never-saved tab asks where to save")
}

/// Every event the controller emits from here on.
#[allow(dead_code)]
pub fn record_events(controller: &mut AppController) -> Arc<Mutex<Vec<ShellEvent>>> {
    let events: Arc<Mutex<Vec<ShellEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    controller.set_sink(Arc::new(move |event| {
        sink_events.lock().unwrap().push(event)
    }));
    events
}

/// Installs the headless testing backend on this thread once and shows the
/// English window.
#[allow(dead_code)]
pub fn init_window_backend() {
    focusforge_gui::window_language::init_test_window();
}

/// Upper bound on a hang for [`settle_all`] and [`every_frame_clamps`]: a debug
/// build on a loaded runner needs well over a minute to fuse the 512 px
/// fixture, and a settled run returns at once.
const SETTLE: Duration = Duration::from_secs(300);

/// Polls `settle_job` until it returns or no work is pending any more,
/// returning the materialized plane paths from the call that actually
/// settled it (if any). Tracks the worker/queue directly, not the active
/// tab's own view of them, so this still waits out a run on a tab other than
/// the one selected. The window's own timer does exactly this poll, just on
/// a Slint `Timer` instead of a plain loop.
#[allow(dead_code)]
pub fn wait_for_settle(
    controller: &mut focusforge_gui::AppController,
    timeout: Duration,
) -> Option<(PathBuf, PathBuf)> {
    let start = Instant::now();
    loop {
        if let Some(planes) = controller.settle_job() {
            settle_session(controller);
            return Some(planes);
        }
        if !controller.work_pending() {
            settle_session(controller);
            return None;
        }
        assert!(
            start.elapsed() < timeout,
            "job did not settle within {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Drives an installed window's own repeating job-poll timer
/// ([`focusforge_gui::job::POLL`]) until the run it is polling settles, by
/// alternating a mocked timer tick with a short real sleep. The fuse itself
/// runs on a real worker thread, so `mock_elapsed_time` alone never unblocks
/// it, and the timer tick locks `controller` itself, so the lock here is
/// taken and released between ticks rather than held across the call.
#[allow(dead_code)]
pub fn settle_via_job_timer(controller: &Arc<Mutex<AppController>>, timeout: Duration) {
    let start = Instant::now();
    loop {
        i_slint_backend_testing::mock_elapsed_time(focusforge_gui::job::POLL);
        if !controller.lock().unwrap().work_pending() {
            return;
        }
        assert!(
            start.elapsed() < timeout,
            "job did not settle within {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The built GUI, with `FOCUSFORGE_DATA_DIR` pointed at a fresh directory
/// under `CARGO_TARGET_TMPDIR`, named for `test_name` and this process --
/// mirrors `crates/cli/tests/common/mod.rs::cli_bin`, so a windowed test run
/// never touches the developer's own data directory.
#[allow(dead_code)]
pub fn gui_bin(test_name: &str) -> Command {
    let data_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("{test_name}-data-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_focusforge-gui"));
    cmd.env("FOCUSFORGE_DATA_DIR", &data_dir);
    cmd
}

/// `true` when this host can plausibly open a window -- a test that opens
/// the real binary's window skips with an explicit line rather than
/// reddening `cargo test --workspace` on a headless gate host.
#[allow(dead_code)]
pub fn has_display() -> bool {
    std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// Starts a load, blocks until its worker finishes, and settles it --
/// `AppController::open_paths` runs off-thread, so a test that needs the
/// outcome synchronously waits for it here.
#[allow(dead_code)]
pub fn open_and_settle(controller: &mut AppController, paths: &[PathBuf]) -> OpenOutcome {
    if let Some(handle) = controller.open_paths(paths) {
        handle.join().expect("the load worker did not panic");
    }
    controller
        .settle_open()
        .expect("a load was started, so one outcome is parked")
}

/// Starts the active tab's save, blocks until its worker finishes and
/// settles it -- `AppController::start_save_active_project` writes
/// off-thread, so a test that needs the outcome synchronously waits for it
/// here. A save that keeps a modified live as a checkpoint may start the
/// row's background render; it is waited out too, so no render outlives the
/// test. `true` when the save started and wrote.
#[allow(dead_code)]
pub fn save_and_settle(
    controller: &mut AppController,
    pick: impl FnOnce(&Path) -> Option<PathBuf>,
) -> bool {
    let wrote = controller.start_save_active_project(pick) && {
        controller.join_save();
        controller.settle_save() == Some(true)
    };
    while !controller.settle_checkpoint_render() {
        std::thread::sleep(Duration::from_millis(5));
    }
    wrote
}

/// Saves the active tab, which holds one fused run, fuses it again by
/// another method and saves once more: the file, the older fuse's id and
/// the head's. Opening verifies the head's Z-Map only; the older one is read
/// when its row is shown.
#[allow(dead_code)]
pub fn save_two_fuses(controller: &mut AppController) -> (PathBuf, String, String) {
    use focusforge_core::project::Project;

    let mut target = None;
    assert!(save_and_settle(controller, |proposed| {
        target = Some(proposed.to_path_buf());
        target.clone()
    }));
    let path = target.expect("a never-saved tab asks where to save");
    controller.set_fuse_algorithm("depth-map");
    assert!(controller.start_fuse());
    wait_for_settle(controller, Duration::from_secs(120));
    assert!(controller.save_active_project(|_| panic!("a saved tab never asks where")));

    let project = Project::open(&path).expect("the saved project opens");
    let head = project.checkpoint().clone();
    let older = head.parent.clone().expect("the second fuse has a parent");
    let older_blob = &project
        .history()
        .get(&older)
        .expect("the parent is saved")
        .zmap_blob;
    assert_ne!(
        *older_blob, head.zmap_blob,
        "the two methods map differently"
    );
    (path, older, head.id)
}

/// Rewrites the saved project at `path` with the entry of blob `hash`
/// replaced by bytes no codec decodes: the project still opens when `hash`
/// is not the head's Z-Map, and only a read of that blob fails.
#[allow(dead_code)]
pub fn corrupt_blob(path: &Path, hash: &str) {
    use focusforge_core::project::container::{ContainerWriter, Index};

    let target = format!("blobs/{hash}.zst");
    let index = Index::read(path).expect("the project's container reads");
    let rewritten = path.with_extension("rewritten");
    let mut writer = ContainerWriter::create(&rewritten).expect("the copy is created");
    for name in index.names() {
        let bytes = if name == target {
            b"not a zstd frame".to_vec()
        } else {
            index.read_entry(path, name).expect("the entry reads")
        };
        writer.put_bytes(name, &bytes).expect("the entry is copied");
    }
    writer.finish().expect("the copy is sealed");
    std::fs::rename(&rewritten, path).expect("the copy replaces the project");
}

/// Flips the first byte of `path` in place and moves its modification time a
/// minute ahead. A project recognises an unchanged source by size and
/// modification time alone, so an edit that keeps both goes unseen -- and a
/// fast rewrite on a filesystem with a coarse clock (Windows) can keep the
/// time.
#[allow(dead_code)]
pub fn rewrite_changed(path: &Path) {
    let mut bytes = std::fs::read(path).unwrap();
    bytes[0] ^= 0xFF;
    std::fs::write(path, &bytes).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
        .unwrap();
}

/// A copy of `fixtures/<set>` named `name` under `CARGO_TARGET_TMPDIR`.
#[allow(dead_code)]
pub fn fixture_copy(set: &str, name: &str) -> PathBuf {
    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }
    let dest = tree(name);
    copy_dir(&workspace_root().join("fixtures").join(set), &dest);
    dest
}

/// Answers the pending grouping question, blocks until its worker finishes,
/// and settles it -- `AppController::answer_question` runs off-thread too,
/// the same as [`open_and_settle`].
#[allow(dead_code)]
pub fn answer_and_settle(controller: &mut AppController, answer: OpenAs) -> OpenOutcome {
    if let Some(handle) = controller.answer_question(answer) {
        handle.join().expect("the load worker did not panic");
    }
    controller
        .settle_open()
        .expect("a load was started, so one outcome is parked")
}

/// Starts an additive import, blocks until its worker finishes, and settles
/// it -- `AppController::add_frames` runs off-thread too, the same as
/// [`open_and_settle`]. Propagates a refusal without joining or settling
/// anything, since [`AppController::add_frames`] never spawns a worker for
/// one.
#[allow(dead_code)]
pub fn add_and_settle(
    controller: &mut AppController,
    paths: &[PathBuf],
) -> Result<(), focusforge_gui::entry::ImportRefused> {
    if let Some(handle) = controller.add_frames(paths)? {
        handle.join().expect("the import worker did not panic");
    }
    controller.settle_import();
    Ok(())
}

/// Starts a `Find frames…` verification, blocks until its worker
/// finishes, and settles it -- `AppController::locate_frames` runs
/// off-thread too, the same as [`open_and_settle`]. A no-op with nothing to
/// verify against.
#[allow(dead_code)]
pub fn locate_and_settle(
    controller: &mut AppController,
    target: focusforge_gui::entry::LocateTarget,
    folder: PathBuf,
) {
    if let Some(handle) = controller.locate_frames(target, folder) {
        handle.join().expect("the locate worker did not panic");
    }
    controller.settle_locate();
}

/// A directory built with `tempfile`, which honours `TMPDIR` and so lives on
/// a filesystem where a mode change actually takes effect. Restores a
/// writable mode before its own `TempDir` removes it.
#[allow(dead_code)]
pub struct ReadOnlyDir {
    dir: tempfile::TempDir,
}

impl std::ops::Deref for ReadOnlyDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        self.dir.path()
    }
}

#[cfg(unix)]
impl Drop for ReadOnlyDir {
    fn drop(&mut self) {
        let _ = set_mode(self.dir.path(), 0o755);
    }
}

#[cfg(unix)]
fn set_mode(dir: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode))
}

/// Tries to create and remove a marker file in `dir`; `true` means the
/// directory is still writable, so a mode change meant to block that either
/// failed or has no effect on this filesystem.
#[cfg(unix)]
fn still_writable(dir: &Path) -> bool {
    let marker = dir.join(".readonly-probe");
    match std::fs::write(&marker, b"") {
        Ok(()) => {
            let _ = std::fs::remove_file(&marker);
            true
        }
        Err(_) => false,
    }
}

/// A fresh directory: `populate` fills it in while still writable, then
/// `mode` is applied and proven to actually block writes. When that proof
/// fails, undoes the mode change, prints a one-line skip notice to stderr,
/// and returns `None`.
#[allow(dead_code)]
#[cfg(unix)]
pub fn readonly_dir(label: &str, mode: u32, populate: impl FnOnce(&Path)) -> Option<ReadOnlyDir> {
    let dir = tempfile::Builder::new()
        .prefix(label)
        .tempdir()
        .expect("temp directory must be creatable");
    populate(dir.path());
    set_mode(dir.path(), mode).expect("mode must be settable");
    if still_writable(dir.path()) {
        let _ = set_mode(dir.path(), 0o755);
        eprintln!("skipping {label}: this filesystem does not enforce directory permissions");
        return None;
    }
    Some(ReadOnlyDir { dir })
}

/// Windows has no mode bits to block writes with, so every caller takes its
/// existing skip path.
#[allow(dead_code)]
#[cfg(not(unix))]
pub fn readonly_dir(label: &str, _mode: u32, _populate: impl FnOnce(&Path)) -> Option<ReadOnlyDir> {
    eprintln!("skipping {label}: directory permissions are not enforced by mode bits here");
    None
}

/// A `<root>/focusforge` data directory holding roughly `total_log_bytes`
/// across a live log and three rotated siblings, one JSON Lines record per
/// line, plus one crash report -- large enough that a synchronous manifest
/// scan over it costs measurable time.
#[allow(dead_code)]
pub fn seed_large_diagnostics_dir(root: &Path, total_log_bytes: usize) -> PathBuf {
    let data = root.join("focusforge");
    std::fs::create_dir_all(data.join("logs")).unwrap();
    std::fs::create_dir_all(data.join("crashes")).unwrap();
    let line = "{\"level\":\"INFO\",\"target\":\"focusforge_gui\",\"message\":\"tick\"}\n";
    let lines_per_file = (total_log_bytes / 4) / line.len();
    let content = line.repeat(lines_per_file);
    std::fs::write(data.join("logs/focusforge.jsonl"), &content).unwrap();
    for n in 1..=3 {
        std::fs::write(data.join(format!("logs/focusforge.{n}.jsonl")), &content).unwrap();
    }
    std::fs::write(
        data.join("crashes/20260918T010203Z-focusforge-gui-1.dmp"),
        b"MDMP",
    )
    .unwrap();
    data
}

/// Appends `op` to the active tab's edit session.
#[allow(dead_code)]
pub fn paint(controller: &mut AppController, op: Op) {
    controller
        .edit_session_mut()
        .expect("the tab has an edit session")
        .append(op)
        .expect("a stroke inside the map applies");
}

/// Polls `settle_checkpoint_render` until the checkpoint render has settled.
#[allow(dead_code)]
pub fn settle_render(controller: &mut AppController) {
    let start = Instant::now();
    while !controller.settle_checkpoint_render() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the checkpoint render did not settle"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Polls `settle_edit_session` until no editor session is being opened.
#[allow(dead_code)]
pub fn settle_session(controller: &mut AppController) {
    let start = Instant::now();
    while !controller.settle_edit_session() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the editor session did not settle"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Polls `settle_region_renders` until no stroke, undo or redo has a region render
/// in flight.
#[allow(dead_code)]
pub fn settle_region_renders(controller: &mut AppController) {
    let start = Instant::now();
    while !controller.settle_region_renders() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the region renders did not settle"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Polls `settle_thumbnails` until every picture decode has been applied.
#[allow(dead_code)]
pub fn settle_thumbnails(controller: &mut AppController) {
    let start = Instant::now();
    while !controller.settle_thumbnails() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the thumbnail decodes did not settle"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Polls until no result preview is being made.
#[allow(dead_code)]
pub fn settle_result_previews(controller: &mut AppController) {
    let start = Instant::now();
    while controller.result_preview_rendering().is_some() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the result previews never settled"
        );
        controller.poll_source_previews();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `set_mode(Editor)`, then waits out the render an op-bearing row needs and
/// the session's open.
#[allow(dead_code)]
pub fn enter_editor(controller: &mut AppController) {
    assert!(
        controller.set_mode(ShellMode::Editor),
        "the editor did not open"
    );
    let start = Instant::now();
    while controller.edit_session().is_none() {
        assert_eq!(
            controller.mode(),
            ShellMode::Editor,
            "the session failed to open"
        );
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the editor session did not open"
        );
        controller.settle_checkpoint_render();
        controller.settle_edit_session();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Moves one Brush flyout slider (`size`, `softness` or `opacity`) to
/// `value`, opening the flyout first and closing it again if it was closed.
/// Size is mapped over `1..=size_ceiling`, as the flyout draws it.
#[allow(dead_code)]
pub fn set_brush_through_flyout(c: &mut AppController, setting: &str, value: f64) {
    let id = FunctionId::BRUSH;
    let was_open = c
        .open_flyout()
        .is_some_and(|flyout| flyout.title == id.entry().label);
    if !was_open {
        c.toggle_function_flyout(id);
    }
    let ceiling = c.brush_toolbar_view().size_ceiling;
    let mut kind = id
        .entry()
        .settings()
        .into_iter()
        .find(|desc| desc.id == setting)
        .unwrap_or_else(|| panic!("the brush has no `{setting}` setting"))
        .kind;
    if let ParamKind::Float { max, .. } = &mut kind
        && setting == "size"
        && ceiling > 1
    {
        *max = f64::from(ceiling);
    }
    c.flyout_fraction_changed(setting, slider_fraction(value, &kind));
    if !was_open {
        c.close_function_flyout();
    }
}

/// The centre of `handle` in window coordinates.
#[allow(dead_code)]
pub fn element_center(handle: &i_slint_backend_testing::ElementHandle) -> slint::LogicalPosition {
    let pos = handle.absolute_position();
    let size = handle.size();
    slint::LogicalPosition::new(pos.x + size.width / 2.0, pos.y + size.height / 2.0)
}

/// Settles every run, fuses once and leaves the tab in whichever mode the
/// fuse chose.
#[allow(dead_code)]
pub fn fuse(controller: &mut AppController) {
    assert!(controller.start_fuse());
    settle_all(controller);
}

/// Enters the editor if needed and waits for the edit session.
#[allow(dead_code)]
pub fn open_session(controller: &mut AppController) {
    if controller.mode() != ShellMode::Editor {
        assert!(controller.set_mode(ShellMode::Editor));
    }
    let start = Instant::now();
    while controller.edit_session().is_none() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the editor session did not open"
        );
        controller.settle_checkpoint_render();
        controller.settle_edit_session();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Leaves the editor.
#[allow(dead_code)]
pub fn stop_editing(controller: &mut AppController) {
    if controller.mode() != ShellMode::Stacking {
        assert!(controller.set_mode(ShellMode::Stacking));
    }
}

/// A stroke at column `x` that changes the map there.
#[allow(dead_code)]
pub fn stroke_at(controller: &mut AppController, x: i32) {
    let session = controller
        .edit_session_mut()
        .expect("the tab has an edit session");
    let shown = session
        .stored_source(x as u32, 20)
        .expect("the column lies inside the map");
    session
        .append(Op::frame_stroke(
            u16::from(shown == 0),
            vec![focusforge_core::project::Point { x, y: 20 }],
            4.0,
            0.0,
        ))
        .expect("a dab inside the map applies");
}

/// One in-memory retouch checkpoint holding a stroke at each of `columns`.
#[allow(dead_code)]
pub fn retouch(controller: &mut AppController, columns: &[i32]) {
    for &x in columns {
        stroke_at(controller, x);
    }
    assert!(controller.save_checkpoint());
}

/// The ids of the checkpoint panel's rows, in its order.
#[allow(dead_code)]
pub fn panel_ids(controller: &AppController) -> Vec<String> {
    controller
        .checkpoints_panel()
        .entries
        .into_iter()
        .filter_map(|entry| entry.id)
        .collect()
}

/// The id of the checkpoint panel's selected row.
#[allow(dead_code)]
pub fn panel_selected(controller: &AppController) -> Option<String> {
    controller
        .checkpoints_panel()
        .entries
        .iter()
        .find(|entry| entry.selected)
        .and_then(|entry| entry.id.clone())
}

/// Clicks the checkpoint panel's row `id`.
#[allow(dead_code)]
pub fn select_panel_row(controller: &mut AppController, id: &str) {
    let index = controller
        .checkpoints_panel()
        .entries
        .iter()
        .position(|entry| entry.id.as_deref() == Some(id))
        .unwrap_or_else(|| panic!("no checkpoint row for {id}"));
    controller.select_checkpoint_row(index);
}

/// The image list's frame rows, without group headings, checkpoint rows or
/// the hidden line.
#[allow(dead_code)]
pub fn frame_rows(controller: &AppController) -> Vec<focusforge_gui::images::ImageRow> {
    controller
        .images_panel()
        .rows
        .into_iter()
        .filter(|row| row.frame.is_some())
        .collect()
}

// ---------------------------------------------------------------------
// A RAW project: an f32 document over three DNG frames.
// ---------------------------------------------------------------------

#[allow(dead_code)]
#[path = "../../../core/tests/common/raw_dng.rs"]
pub mod raw_dng;

#[allow(dead_code)]
pub const RAW_W: u32 = 37;
#[allow(dead_code)]
pub const RAW_H: u32 = 23;

/// The whole `RAW_W` x `RAW_H` plane.
#[allow(dead_code)]
pub const RAW_WHOLE: Rect = Rect::new(0, 0, RAW_W, RAW_H);

/// Three DNG frames of `RAW_W` x `RAW_H`, an f32 staged composite holding
/// samples above 65535, below 0 and inside, and a Z-Map over them.
#[allow(dead_code)]
pub struct RawFiles {
    pub dir: PathBuf,
    pub _frames: Vec<tempfile::NamedTempFile>,
    pub sources: Vec<PathBuf>,
    pub composite: PathBuf,
    pub zmap: PathBuf,
    pub stored: Vec<f32>,
}

#[allow(dead_code)]
pub fn raw_files(name: &str) -> RawFiles {
    raw_files_with_patch(name, None)
}

/// [`raw_files`] with the raw samples inside `patch` at the white level in
/// every frame, a saturated highlight.
#[allow(dead_code)]
pub fn raw_files_with_patch(name: &str, patch: Option<focusforge_core::io::Rect>) -> RawFiles {
    use focusforge_core::zmap::{ZMapInfo, ZMapWriter};

    let dir = tree(name);
    let frames: Vec<_> = (0..3u32)
        .map(|frame| {
            let samples = (0..RAW_W * RAW_H)
                .map(|i| {
                    let (x, y) = (i % RAW_W, i / RAW_W);
                    let checker = if (x / 2 + y / 2) % 2 == 0 { 0 } else { 380 };
                    let in_patch = patch.is_some_and(|p| {
                        (p.x..p.x + p.width).contains(&x) && (p.y..p.y + p.height).contains(&y)
                    });
                    if in_patch {
                        return 4_095;
                    }
                    (2_700 + frame * 40 + checker) as u16
                })
                .collect();
            let mut spec = raw_dng::DngSpec::new(12, 64, 4095, [0, 1, 1, 2], samples);
            spec.width = RAW_W;
            spec.height = RAW_H;
            spec.as_shot_neutral = Some([0.5, 1.0, 0.625]);
            raw_dng::write_dng(&spec, false)
        })
        .collect();
    let sources = frames.iter().map(|f| f.path().to_path_buf()).collect();
    let stored: Vec<f32> = (0..(RAW_W * RAW_H * 3) as usize)
        .map(|i| (i * 7919 % 120_000) as f32 * 0.9 - 20_000.0)
        .collect();
    let composite = dir.join("composite.tif");
    write_float_composite(&composite, &stored);
    let zmap = dir.join("zmap.tif");
    let mut map = ZMapWriter::create(&zmap, ZMapInfo::new(RAW_W, RAW_H, 3).unwrap()).unwrap();
    map.write_tile(RAW_WHOLE, &vec![0u16; (RAW_W * RAW_H) as usize])
        .unwrap();
    map.finish().unwrap();
    RawFiles {
        dir,
        _frames: frames,
        sources,
        composite,
        zmap,
        stored,
    }
}

/// An f32 three-sample `RAW_W` x `RAW_H` TIFF of `samples`.
#[allow(dead_code)]
pub fn write_float_composite(path: &Path, samples: &[f32]) {
    use focusforge_core::io::{TiffSpec, TiffWriter};

    let mut writer = TiffWriter::create_as(
        path,
        TiffSpec {
            width: RAW_W,
            height: RAW_H,
            samples_per_pixel: 3,
            description: Some("staged composite".to_string()),
        },
        SampleFormat::F32,
    )
    .unwrap();
    writer.write_tile(RAW_WHOLE, samples).unwrap();
    writer.finish().unwrap();
}

/// The pending state of `files`' composite under `ops`.
#[allow(dead_code)]
pub fn raw_pending(
    files: &RawFiles,
    ops: Vec<focusforge_core::project::Op>,
) -> focusforge_core::project::PendingState {
    focusforge_core::project::PendingState {
        held: Vec::new(),
        composite: files.composite.clone(),
        ops,
        sources: files.sources.clone(),
        registration: focusforge_core::align::Registration::default(),
        reference: 0,
        description: "staged composite".to_string(),
        raw_precision: Default::default(),
    }
}

/// A headless window over `controller`, installed through the bridge.
#[allow(dead_code)]
pub struct Headless {
    pub app: AppWindow,
    pub controller: Arc<Mutex<AppController>>,
    _installed: focusforge_gui::bridge::Installed,
}

/// The accessible label of the first element matching `id` -- a `Text`'s is
/// its `text`.
#[allow(dead_code)]
pub fn label(app: &AppWindow, id: &str) -> String {
    ElementQuery::from_root(app)
        .match_id(id)
        .find_first()
        .unwrap_or_else(|| panic!("no element matched id {id:?}"))
        .accessible_label()
        .unwrap_or_else(|| panic!("{id}: no accessible label"))
        .to_string()
}

#[allow(dead_code)]
pub fn headless(controller: AppController) -> Headless {
    headless_at(controller, slint::PhysicalSize::new(1440, 900))
}

/// [`headless`] with the window sized to `size` before the bridge installs,
/// as the running app is.
#[allow(dead_code)]
pub fn headless_at(controller: AppController, size: slint::PhysicalSize) -> Headless {
    init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(size);
    let controller = Arc::new(Mutex::new(controller));
    let installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        empty_canvas(),
        Rc::new(RefCell::new(None)),
    );
    // The bridge installs the real browser opener; a test must not open a page.
    controller.lock().unwrap().set_url_opener(Arc::new(|_| {}));
    Headless {
        app,
        controller,
        _installed: installed,
    }
}

#[allow(dead_code)]
impl Headless {
    /// Pushes the controller's state to the window, as the bridge does on the
    /// event loop this headless window does not run.
    pub fn pump(&self) {
        focusforge_gui::bridge::push_projects(&self.app, &self.controller);
        focusforge_gui::bridge::push_overlays(&self.app, &self.controller);
        let job = self.controller.lock().unwrap().job_view();
        focusforge_gui::bridge::push_job(&self.app, &job);
        slint::platform::update_timers_and_animations();
    }

    pub fn click(&self, handle: &ElementHandle) {
        self.click_unpushed(handle);
        self.pump();
    }

    /// A left click on `handle` that leaves every view push to the window's
    /// own callbacks.
    pub fn click_unpushed(&self, handle: &ElementHandle) {
        let (pos, size) = (handle.absolute_position(), handle.size());
        self.click_at(slint::LogicalPosition::new(
            pos.x + size.width / 2.0,
            pos.y + size.height / 2.0,
        ));
    }

    /// A left click at `position` in the window that leaves every view push
    /// to the window's own callbacks.
    pub fn click_at(&self, position: slint::LogicalPosition) {
        for event in [
            WindowEvent::PointerMoved { position },
            WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            },
            WindowEvent::PointerReleased {
                position,
                button: PointerEventButton::Left,
            },
        ] {
            self.app.window().dispatch_event(event);
            slint::platform::update_timers_and_animations();
        }
    }

    /// Every accessible label of an element with a non-zero size.
    pub fn labels(&self) -> Vec<String> {
        ElementQuery::from_root(&self.app)
            .match_descendants()
            .find_all()
            .iter()
            .filter(|e| e.size().width > 0.0 && e.size().height > 0.0)
            .filter_map(|e| e.accessible_label())
            .map(|l| l.to_string())
            .collect()
    }

    pub fn shows(&self, text: &str) -> bool {
        self.labels().iter().any(|l| l == text)
    }

    /// Whether element `id` is on screen; queries skip invisible elements.
    pub fn found(&self, id: &str) -> bool {
        ElementQuery::from_root(&self.app)
            .match_id(id)
            .find_first()
            .is_some()
    }

    pub fn press(&self, label: &str) {
        let button = ElementQuery::from_root(&self.app)
            .match_accessible_label(label)
            .find_first()
            .unwrap_or_else(|| panic!("{label} is on screen"));
        self.click(&button);
    }
}

/// Types `text` into the focused field, one key press and release per char.
#[allow(dead_code)]
pub fn type_into(app: &AppWindow, text: &str) {
    for ch in text.chars() {
        let key: slint::SharedString = ch.to_string().into();
        app.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.clone() });
        app.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key });
    }
}

/// Presses `keys` together and releases them in reverse.
fn chord(app: &AppWindow, keys: &[slint::platform::Key]) {
    for key in keys {
        app.window().dispatch_event(WindowEvent::KeyPressed {
            text: (*key).into(),
        });
    }
    for key in keys.iter().rev() {
        app.window().dispatch_event(WindowEvent::KeyReleased {
            text: (*key).into(),
        });
    }
}

/// Moves the focused field's cursor to the start (`end == false`) or the end
/// of its line. Plain Home and End move no cursor on Apple platforms, where
/// Command with an arrow does.
fn cursor_to_line_edge(app: &AppWindow, end: bool) {
    use slint::platform::Key;
    match (cfg!(target_vendor = "apple"), end) {
        (false, false) => chord(app, &[Key::Home]),
        (false, true) => chord(app, &[Key::End]),
        // Slint names the Command key `Control` on Apple platforms.
        (true, false) => chord(app, &[Key::Control, Key::LeftArrow]),
        (true, true) => chord(app, &[Key::Control, Key::RightArrow]),
    }
}

/// Types past the width of the focused `FFTextField` that `field` finds and
/// checks that it scrolls with the cursor: the text never moves right of its
/// origin, the cursor at the end of the text sits `min(4, width / 2)` px
/// inside the right edge, and the cursor back at the start restores offset 0.
#[allow(dead_code)]
pub fn assert_field_follows_cursor(app: &AppWindow, field: &dyn Fn() -> ElementHandle) {
    // Theme.space-2: the text's inset from each edge.
    const INSET: f32 = 8.0;
    let input = || {
        field()
            .query_descendants()
            .match_id("FFTextField::input")
            .find_first()
            .expect("the field holds its text input")
    };
    cursor_to_line_edge(app, false);
    let rest = input().absolute_position().x;
    let viewport = field().size().width - 2.0 * INSET;
    let margin = 4.0_f32.min(viewport / 2.0);

    cursor_to_line_edge(app, true);
    let mut overflowed = 0;
    for _ in 0..8 {
        type_into(app, "1234567890");
        let text_width = input().size().width;
        let offset = input().absolute_position().x - rest;
        assert!(
            offset <= 0.0,
            "the text moved right of its origin: {offset}"
        );
        if text_width > viewport + 0.5 {
            overflowed += 1;
            let cursor = text_width + offset;
            assert!(
                (cursor - (viewport - margin)).abs() <= 1.0,
                "the cursor at the end of the text sits {margin} px inside the edge of a \
                 {viewport} px field, got {cursor}"
            );
        }
    }
    assert!(
        overflowed > 0,
        "the typed text never outgrew a {viewport} px field"
    );

    cursor_to_line_edge(app, false);
    assert_eq!(
        input().absolute_position().x,
        rest,
        "the cursor back at the start shows the start of the text"
    );
}

/// The entry points of one scrollable pane owned by a `C`.
#[allow(dead_code)]
pub struct ScrollbarPane<C> {
    pub press: fn(&mut C, focusforge_gui::input_map::PointerKind, f32),
    pub drag: fn(&mut C, f32),
    pub offset: fn(&C) -> f32,
    pub resize: fn(&mut C, f32),
    /// The pane's content height, taller than `viewport`.
    pub content: f32,
    pub viewport: f32,
}

/// Runs one pane's scrollbar through a press on the thumb (no jump), a drag
/// by the thumb's distance scaled by content over viewport, a release, a press
/// on the bare track (centres the thumb), a drag past both ends (clamps) and a
/// resize that makes the content fit (back to 0).
#[allow(dead_code)]
pub fn assert_scrollbar_pane<C>(c: &mut C, pane: &ScrollbarPane<C>, label: &str) {
    use focusforge_gui::input_map::PointerKind::{Down, Up};
    let (content, viewport) = (pane.content, pane.viewport);
    let max = content - viewport;
    let thumb = (viewport * viewport / content).max(16.0);
    let step = 5.0;
    let near = |actual: f32, expected: f32, what: &str| {
        assert!(
            (actual - expected).abs() < 1e-3,
            "{label}: {what}: offset {actual}, expected {expected}"
        );
    };
    assert!(
        max > 0.0 && step * content / viewport < max && viewport - 10.0 > thumb,
        "{label}: the pane's content and viewport leave room for every step"
    );

    (pane.resize)(c, viewport);
    near((pane.offset)(c), 0.0, "start");

    (pane.press)(c, Down, thumb / 2.0);
    near((pane.offset)(c), 0.0, "a thumb press must not jump");
    (pane.drag)(c, thumb / 2.0 + step);
    near(
        (pane.offset)(c),
        step * content / viewport,
        "a drag moves by the distance scaled by content over viewport",
    );
    (pane.press)(c, Up, thumb / 2.0 + step);
    let released = (pane.offset)(c);
    (pane.drag)(c, thumb / 2.0 + 2.0 * step);
    near((pane.offset)(c), released, "a drag after the release");

    let track = viewport - 10.0;
    (pane.press)(c, Down, track);
    near(
        (pane.offset)(c),
        ((track - thumb / 2.0) * content / viewport).clamp(0.0, max),
        "a bare-track press centres the thumb on the pointer",
    );
    (pane.drag)(c, -500.0);
    near(
        (pane.offset)(c),
        0.0,
        "a drag above the track clamps at the top",
    );
    (pane.drag)(c, viewport + 5000.0);
    near(
        (pane.offset)(c),
        max,
        "a drag below the track clamps at the end",
    );
    (pane.press)(c, Up, viewport);

    (pane.resize)(c, content);
    near(
        (pane.offset)(c),
        0.0,
        "a resize that fits the content re-clamps",
    );
}

/// The length in pixels of `out property <length> <name>: <n>px;` in
/// `geometry.slint`.
///
/// `#[allow(dead_code)]`: not every test binary that compiles this module
/// reads `geometry.slint`.
#[allow(dead_code)]
pub fn geometry_px(name: &str) -> f32 {
    let source = std::fs::read_to_string(ui_dir().join("geometry.slint")).unwrap();
    geometry_px_in(&source, name)
}

/// [`geometry_px`] over an already read `source`.
#[allow(dead_code)]
pub fn geometry_px_in(source: &str, name: &str) -> f32 {
    let declaration = format!("property <length> {name}:");
    let start = source
        .find(&declaration)
        .unwrap_or_else(|| panic!("geometry.slint declares no `{name}`"))
        + declaration.len();
    let value = source[start..].split(';').next().unwrap().trim();
    value
        .strip_suffix("px")
        .and_then(|px| px.parse().ok())
        .unwrap_or_else(|| panic!("`{name}` is not a plain pixel length: {value}"))
}
