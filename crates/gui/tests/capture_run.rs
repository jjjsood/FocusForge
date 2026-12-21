// SPDX-License-Identifier: GPL-3.0-only

//! A capture run from the Live stack tab, over a simulated rig.

mod common;
#[cfg(feature = "capture-folder")]
#[allow(dead_code)] // only `exif_text` is used here
#[path = "../../core/tests/common/exif_tiff.rs"]
mod exif_tiff;

use focusforge_gui::Shell;
use std::cell::RefCell;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::Headless;
use common::capture::*;
use focusforge_capture::profile::{self, Part};
use focusforge_capture::second_axis::folder_name;
use focusforge_core::fuse::{LiveDepthMap, LiveFold};
use focusforge_core::io::test_frames::write_frame_with_capture_time;
use focusforge_core::io::{Rect, TiffSpec, TiffStack, TiffWriter, open_frame_set};
use focusforge_core::params::{self, ParamValues};
use focusforge_core::project::capture_log::{self, CAPTURE_LOG, ShotRecord};
use focusforge_core::tile::plan::DEFAULT_TILE_SIZE;
use focusforge_core::zmap::ZMapReader;
use focusforge_core::{host, registry};
use focusforge_gui::canvas::{OverlayDraw, PaneReader};
use focusforge_gui::job::{self, RunState};
use focusforge_gui::live_stack::{CaptureView, CardRow, FrameList, GapMarks, RangeField, RunCard};
use focusforge_gui::notifications::Kind;
use focusforge_gui::rig::RigStatus;
use focusforge_gui::texts::{Text, TextKey, english};
use focusforge_gui::viewport::PaneRect;
use focusforge_gui::{AppController, FramePane, bridge};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery, mock_elapsed_time};
use slint::ComponentHandle as _;
use slint::platform::{Key, WindowEvent};
use tempfile::TempDir;

const MM: i64 = 1_000_000;
/// Holds every simulator command long enough to act between two shots.
const SLOW: &str = "command_latency_ms = 200";
const STOP_QUESTION: &str = "Stop the capture?";
const FUSE_REASON: &str = "Wait for Fuse stack to finish";

/// A window with a connected simulator and a run folder of its own.
struct Run {
    w: Headless,
    config: TempDir,
}

impl Run {
    /// Profile `sim` with `extra` settings, set to shoot `from` to `to`
    /// millimetres in 1 mm steps with no settle wait and no re-shoot pass.
    fn new(extra: &str, from: i64, to: i64) -> Self {
        Self::over(AppController::with_capture_config_dir, extra, from, to)
    }

    fn over(
        controller: impl FnOnce(Option<PathBuf>) -> AppController,
        extra: &str,
        from: i64,
        to: i64,
    ) -> Self {
        let config = TempDir::new().unwrap();
        save_simulator(config.path(), "sim", extra);
        Self::open(config, controller, from, to)
    }

    /// A window over the profiles in `config`, shooting `from` to `to`
    /// millimetres into the run folder under `config`.
    fn open(
        config: TempDir,
        controller: impl FnOnce(Option<PathBuf>) -> AppController,
        from: i64,
        to: i64,
    ) -> Self {
        let mut controller = controller(Some(config.path().to_path_buf()));
        controller.set_scratch_root_for_test(config.path().join("scratch"));
        controller.set_output_folder_for_test(config.path().join("pictures"));
        let w = common::headless(controller);
        let folder = config.path().join("run");
        act_open(&w, |c| {
            c.take_live_stack();
            c.select_rig_profile("sim").unwrap();
            set_up_capture(c, folder, from, to);
        });
        connect(&w);
        Run { w, config }
    }

    /// The output folder every run's own folder lies in.
    fn parent(&self) -> PathBuf {
        self.config.path().join("run")
    }

    /// The newest run folder under the output folder.
    fn folder(&self) -> PathBuf {
        run_folders(&self.parent())
            .pop()
            .expect("a run folder under the output folder")
    }

    fn log(&self) -> Vec<ShotRecord> {
        read_log(&self.folder())
    }

    /// The app closed and started again over the same profiles and output
    /// folder: a new controller that has shot nothing, its rig connected.
    fn restarted(self) -> Run {
        let Run { w, config } = self;
        drop(w);
        Run::open(config, AppController::with_capture_config_dir, 0, 4)
    }

    fn view(&self) -> CaptureView {
        self.w.controller.lock().unwrap().capture_view()
    }

    fn toolbar(&self) -> &'static str {
        self.view().toolbar
    }

    /// Presses the toolbar button `label`.
    fn press(&self, label: &str) {
        press_in(&self.w, "FFToolbar", label);
    }

    fn start(&self) {
        self.press("Start capture");
        assert_eq!(self.toolbar(), "running");
    }

    /// Starts a capture and waits for its run folder, which the rig worker
    /// makes after the toolbar already reads running.
    fn start_in_new_folder(&self) -> PathBuf {
        let before = run_folders(&self.parent()).len();
        self.start();
        wait_for(&self.w, "the run folder", |_| {
            run_folders(&self.parent()).len() > before
        });
        self.folder()
    }

    /// Waits until the running pass has logged at least `shots`.
    fn wait_shot(&self, shots: usize) {
        wait_for(&self.w, "the shot", |c| shot(&c.capture_view()) >= shots);
    }

    /// Waits for the run's end.
    fn ended(&self) {
        wait_for(&self.w, "the run's end", |c| {
            !matches!(c.capture_view().toolbar, "running" | "paused" | "stopping")
                && !c.rig().busy()
        });
    }

    fn badge(&self) -> (String, bool) {
        use slint::Model as _;
        let tabs = self.w.app.global::<Shell>().get_project_tabs();
        let tab = tabs.iter().last().expect("the Live stack tab");
        (tab.badge.to_string(), tab.badge_live)
    }

    fn button(&self, component: &'static str, label: &str) -> Option<bool> {
        ElementQuery::from_root(&self.w.app)
            .match_descendants()
            .match_predicate(move |e| e.type_name().as_deref() == Some(component))
            .find_first()?
            .query_descendants()
            .match_accessible_role(AccessibleRole::Button)
            .match_accessible_label(label)
            .find_first()?
            .accessible_enabled()
    }

    fn in_toolbar(&self, label: &str) -> Option<bool> {
        self.button("FFToolbar", label)
    }

    fn position(&self) -> i64 {
        let c = self.w.controller.lock().unwrap();
        c.rig().position_nm().expect("the position is read back")
    }

    fn series_asked(&self) -> bool {
        let asked = self.w.controller.lock().unwrap().series_stop_open();
        assert_eq!(self.w.shows(STOP_QUESTION), asked);
        asked
    }

    /// Lets a started command run for a while, then drains the rig worker.
    fn run_a_while(&self) {
        thread::sleep(Duration::from_millis(700));
        poll(&self.w);
    }
}

/// Sets the Live stack tab to shoot `from` to `to` millimetres into `folder`
/// in 1 mm steps with no settle wait and no re-shoot pass.
fn set_up_capture(c: &mut AppController, folder: PathBuf, from: i64, to: i64) {
    c.live_edit_range(RangeField::Start, &from.to_string());
    c.live_edit_range(RangeField::End, &to.to_string());
    c.live_edit_range(RangeField::Step, "1000");
    c.live_edit_timing("settle_s", "0");
    c.live_step_reshoot(-100);
    c.live_set_output_folder(folder);
}

/// `n` of the view's `Shot n of N`; 0 without one.
fn shot(view: &CaptureView) -> usize {
    let values = view.shot.iter().flat_map(|shot| shot.values.iter().rev());
    let mut values = values.skip(1);
    values.next().and_then(|n| n.parse().ok()).unwrap_or(0)
}

/// `text` in English; empty without one.
fn words(text: &Option<Text>) -> String {
    text.as_ref().map(english).unwrap_or_default()
}

/// The `live-stack-…` folders of `parent`, oldest first.
fn run_folders(parent: &Path) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = std::fs::read_dir(parent)
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("live-stack-"))
        })
        .collect();
    folders.sort();
    folders
}

fn read_log(folder: &Path) -> Vec<ShotRecord> {
    capture_log::read(&folder.join(CAPTURE_LOG))
        .expect("the log parses")
        .shots
}

/// Appends the main-pass shots `folder`'s log lacks, so the run is finished
/// without the window having been told.
fn finish_by_hand(folder: &Path) {
    use std::io::Write as _;
    let path = folder.join(CAPTURE_LOG);
    let log = capture_log::read(&path).expect("the log parses");
    let last = log.shots.last().expect("a logged shot").clone();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    for (index, target) in log.targets_nm.iter().enumerate().skip(log.shots.len()) {
        let shot = ShotRecord {
            index,
            target_nm: *target,
            reported_nm: *target,
            frame: None,
            ..last.clone()
        };
        let line = serde_json::to_string(&capture_log::CaptureRecord::Shot(shot)).unwrap();
        writeln!(file, "{line}").unwrap();
    }
}

/// Cuts the log of `folder` to its first `shots` shots, so the run is
/// unfinished without the window having been told.
fn cut_log(folder: &Path, shots: usize) {
    let path = folder.join(CAPTURE_LOG);
    let text = std::fs::read_to_string(&path).unwrap();
    let kept: Vec<&str> = text.lines().take(1 + shots).collect();
    std::fs::write(&path, kept.join("\n") + "\n").unwrap();
}

fn targets(from: i64, to: i64) -> Vec<i64> {
    let step = (to - from).signum();
    (0..=(to - from).abs())
        .map(|i| (from + step * i) * MM)
        .collect()
}

fn logged_targets(log: &[ShotRecord]) -> Vec<i64> {
    log.iter().map(|s| s.target_nm).collect()
}

fn key(w: &Headless, event: WindowEvent) {
    use slint::ComponentHandle as _;
    w.app.window().dispatch_event(event);
    w.pump();
}

#[test]
fn capture_run_view_start_runs_to_completion() {
    for (from, to) in [(0, 4), (8, 0)] {
        let run = Run::new(SLOW, from, to);
        let expected = targets(from, to);
        let n = expected.len();
        assert_eq!(run.w.app.global::<Shell>().get_bar_fraction(), 0.0);
        run.start();
        let seen = RefCell::new(Vec::new());
        wait_for(&run.w, "the run's end", |c| {
            let view = c.capture_view();
            if view.toolbar == "idle" {
                return true;
            }
            // The coverage check counts its frames, not shots.
            if view.stage_word.key == TextKey::LiveChecking {
                return false;
            }
            let done = shot(&view);
            if seen
                .borrow()
                .last()
                .map(|s: &(usize, CaptureView, Option<i64>)| s.0)
                != Some(done)
            {
                let position = c.rig().position_nm();
                seen.borrow_mut().push((done, view, position));
            }
            false
        });
        // The last shot and the run's end can arrive in one poll.
        let seen = seen.into_inner();
        let counts: Vec<usize> = seen.iter().map(|s| s.0).collect();
        assert!(
            counts == (0..=n).collect::<Vec<_>>() || counts == (0..n).collect::<Vec<_>>(),
            "{n} shots: {counts:?}"
        );
        for (done, view, position) in &seen {
            assert_eq!(view.badge, format!("{done} / {n}"));
            assert!(view.badge_live);
            assert_eq!(words(&view.shot), format!("Shot {done} of {n}"));
            assert_eq!(english(&view.stage_word), "Capturing");
            assert_eq!(view.fraction, *done as f32 / n as f32);
            if *done > 0 {
                assert_eq!(*position, Some(expected[done - 1]), "shot {done}");
            }
        }
        settle(&run.w);

        let log = run.log();
        assert_eq!(logged_targets(&log), expected);
        for record in &log {
            let name = record.frame.as_ref().expect("a frame is logged");
            assert!(run.folder().join(name).is_file(), "{name}");
        }
        assert_eq!(run.position(), expected[n - 1]);
        assert_eq!(
            run.w.app.global::<Shell>().get_live_info().position,
            format!("{to}.000 mm").as_str()
        );
        assert_eq!(run.in_toolbar("Start capture"), Some(true));
        assert_eq!(run.in_toolbar("Pause"), None);
        assert_eq!(run.badge(), (String::new(), false));
        assert!(run.w.shows("Ready") && !run.w.shows("Capturing"));
    }
}

#[test]
fn capture_run_view_start_shows_the_count_in_the_window() {
    let run = Run::new(SLOW, 0, 4);
    run.start();
    run.wait_shot(2);
    let view = run.view();
    assert_eq!(run.badge(), (view.badge.clone(), true));
    let count = words(&view.shot);
    assert!(run.w.shows("Capturing") && run.w.shows(&count));
    // The count stands in the bottom bar alone, not in the toolbar.
    let in_toolbar = ElementQuery::from_root(&run.w.app)
        .match_descendants()
        .match_predicate(|e| e.type_name().as_deref() == Some("FFToolbar"))
        .find_first()
        .expect("the toolbar is on screen")
        .query_descendants()
        .match_accessible_label(count.as_str())
        .find_first();
    assert!(in_toolbar.is_none());
    run.press("Stop");
    run.ended();
}

#[test]
fn capture_run_view_pause_resume() {
    let run = Run::new(SLOW, 0, 5);
    run.start();
    run.wait_shot(2);
    run.press("Pause");
    wait_for(&run.w, "the pause", |c| {
        c.capture_view().toolbar == "paused"
    });
    let held = (run.view().shot, run.log().len(), run.position());
    // Several commands' worth of time brings no further move or frame.
    run.run_a_while();
    run.run_a_while();
    assert_eq!((run.view().shot, run.log().len(), run.position()), held);
    assert!(held.1 < 6, "{held:?}");
    assert_eq!(run.in_toolbar("Resume"), Some(true));
    assert_eq!(run.in_toolbar("Stop"), Some(true));
    assert_eq!(run.in_toolbar("Pause"), None);
    assert!(run.w.shows("Paused"));
    assert!(run.badge().1, "a paused badge stays live");

    run.press("Resume");
    wait_for(&run.w, "the resume", |c| {
        c.capture_view().toolbar != "paused"
    });
    run.ended();
    assert_eq!(logged_targets(&run.log()), targets(0, 5));
    assert_eq!(run.toolbar(), "idle");
}

#[test]
fn capture_run_view_panic_stop_and_resume() {
    let run = Run::new(SLOW, 0, 5);
    run.start();
    run.wait_shot(2);
    run.press("Stop");
    // No question, and the run has not reported its end yet.
    assert!(!run.series_asked());
    assert_eq!(run.toolbar(), "stopping");
    assert_eq!(run.in_toolbar("Stopping\u{2026}"), Some(false));
    assert_eq!(run.in_toolbar("Stop"), None);
    assert_eq!(run.button("FFJogBar", "Stop"), Some(true));
    assert_eq!(run.button("FFJogBar", "Forward"), Some(false));
    run.ended();

    assert_eq!(run.toolbar(), "resumable");
    assert_eq!(run.in_toolbar("Resume"), Some(true));
    assert!(run.w.shows("Stopped"));
    let labels = run.w.labels();
    assert!(
        !labels.iter().any(|l| l.contains("stopped after")),
        "{labels:?}"
    );
    assert!(!run.badge().1, "a stopped badge is not live");
    let done = run.log().len();
    assert!((2..6).contains(&done), "{done}");
    assert_eq!(words(&run.view().shot), format!("Shot {done} of 6"));

    run.press("Resume");
    assert_eq!(run.toolbar(), "running");
    assert_eq!(shot(&run.view()), done, "the count holds until a shot");
    run.ended();
    assert_eq!(run.toolbar(), "idle");
    assert_eq!(logged_targets(&run.log()), targets(0, 5));

    // The jog bar's Stop halts a run too, in a re-shoot pass included.
    // Only the larger fixture has the detail the coverage check finds gaps in.
    let sharp = |dir: Option<PathBuf>| {
        let frames = common::workspace_root().join("fixtures/mantis-512/frames");
        let settings = format!(
            "frames = {:?}\nframes_span_mm = [0.1, 7.1]\ndefocus_after = 7\n{SLOW}",
            frames.display().to_string()
        );
        let dir = dir.expect("a config folder");
        save_profile(&dir, "sim", "simulator", &settings, None);
        AppController::with_capture_config_dir(Some(dir))
    };
    let run = Run::over(sharp, "", 0, 7);
    act_open(&run.w, |c| {
        c.live_edit_range(RangeField::Start, "0.1");
        c.live_edit_range(RangeField::End, "7.1");
        c.live_step_reshoot(2);
    });
    let log = run.start_in_new_folder().join(CAPTURE_LOG);
    wait_for(&run.w, "two logged shots", |_| {
        capture_log::read(&log).is_ok_and(|log| log.shots.len() >= 2)
    });
    press_in(&run.w, "FFJogBar", "Stop");
    assert!(!run.series_asked());
    run.ended();
    assert_eq!(run.toolbar(), "resumable");
    run.press("Resume");
    run.ended();
    assert_eq!(run.toolbar(), "idle");
    let log = run.log();
    let mut shots: Vec<(u32, i64)> = log.iter().map(|s| (s.pass, s.target_nm)).collect();
    let taken = shots.len();
    shots.sort_unstable();
    shots.dedup();
    assert_eq!(shots.len(), taken, "each target of a pass once");
    let main: Vec<i64> = (0..8).map(|i| MM / 10 + i * MM).collect();
    assert_eq!(logged_targets(&log[..8]), main);
}

#[test]
fn capture_run_view_backend_error_stops_run() {
    for (fault, error) in [
        ("refuse-move", "refused"),
        ("trigger-failed", "trigger"),
        ("no-frame-arrived", "no frame arrived"),
        ("device-not-responding", "disconnected"),
    ] {
        let run = Run::new(&format!("fault = \"{fault}\""), 0, 2);
        act_open(&run.w, |c| {
            c.live_edit_timing("frame_timeout_s", "1");
        });
        run.press("Start capture");
        run.ended();

        {
            let c = run.w.controller.lock().unwrap();
            let records = c.notifications();
            assert_eq!(records.len(), 1, "{fault}");
            let record = &records[0];
            assert_eq!(record.kind, Kind::Failure, "{fault}");
            assert_eq!(
                focusforge_gui::texts::english(&record.title),
                "Capture failed",
                "{fault}"
            );
            assert_eq!(
                record.project_title,
                Some(Text::new(TextKey::LiveStackTitle))
            );
            let named = focusforge_gui::texts::english(&record.message);
            assert!(named.to_lowercase().contains(error), "{fault}: {named}");
            assert!(c.visible_toast().is_some(), "{fault}");
        }
        assert!(run.w.shows("Failed"), "{fault}");
        assert_eq!(
            run.w.app.global::<Shell>().get_capture_error(),
            "",
            "{fault}"
        );
        assert_eq!(run.toolbar(), "resumable", "{fault}");
        assert_eq!(words(&run.view().shot), "Shot 0 of 3", "{fault}");

        if fault == "device-not-responding" {
            let lost = status(&run.w);
            assert!(matches!(lost, RigStatus::Failed { .. }), "{lost:?}");
            assert_eq!(run.in_toolbar("Resume"), Some(false));
            continue;
        }
        assert_eq!(status(&run.w), RigStatus::Connected, "{fault}");
        // The one-shot fault is spent: Resume takes the failed frame again.
        run.press("Resume");
        run.ended();
        assert_eq!(run.toolbar(), "idle", "{fault}");
        assert_eq!(logged_targets(&run.log()), targets(0, 2), "{fault}");
    }
}

#[test]
fn capture_run_view_panic_stop_not_queued() {
    // The first move, 90 mm away, is held for as long as the rail takes.
    let run = Run::new("command_latency_ms = 500", 80, 82);
    let start = run.position();
    run.start();
    run.run_a_while();
    // The poll came back while the move is held.
    assert_eq!(run.toolbar(), "running");
    assert_eq!(shot(&run.view()), 0);
    run.press("Stop");
    run.ended();
    let rest = run.position();
    assert!(start < rest && rest < 80 * MM, "stopped on the way: {rest}");
    assert!(run.log().is_empty());
    assert_eq!(run.toolbar(), "resumable");
}

#[test]
fn capture_run_view_stop_key_asks_first() {
    let run = Run::new(SLOW, 0, 40);
    run.start();
    for close in ["Continue", "Esc", "\u{d7}"] {
        tap(&run.w, Key::F8, false);
        assert!(run.series_asked(), "{close}");
        // The series goes on while the question is open.
        let asked_at = shot(&run.view());
        run.wait_shot(asked_at + 1);
        assert!(run.series_asked(), "{close}");
        match close {
            "Continue" => run.w.press("Continue"),
            "Esc" => tap(&run.w, Key::Escape, false),
            _ => run.w.press("Close dialog"),
        }
        run.w.pump();
        assert!(!run.series_asked(), "{close}");
        assert_eq!(run.toolbar(), "running", "{close}");
    }
    // The window-level route asks too, and the question's Stop stops.
    assert!(window_f8(&run.w, false));
    run.w.pump();
    assert!(run.series_asked());
    let question = ElementQuery::from_root(&run.w.app)
        .match_id("AppWindow::series-stop")
        .find_first()
        .expect("the question is on screen");
    let stop = question
        .query_descendants()
        .match_accessible_role(AccessibleRole::Button)
        .match_accessible_label("Stop")
        .find_first()
        .expect("the question holds Stop");
    run.w.click(&stop);
    assert!(!run.series_asked());
    assert_eq!(run.toolbar(), "stopping");
    run.ended();
    assert_eq!(run.toolbar(), "resumable");

    // A paused series asks too, and a second press stops it.
    run.press("Resume");
    run.press("Pause");
    wait_for(&run.w, "the pause", |c| {
        c.capture_view().toolbar == "paused"
    });
    tap(&run.w, Key::F8, false);
    assert!(run.series_asked());
    assert_eq!(run.toolbar(), "paused");
    tap(&run.w, Key::F8, false);
    assert!(!run.series_asked());
    run.ended();
    assert_eq!(run.toolbar(), "resumable");

    // The question closes by itself when the run ends.
    let run = Run::new(SLOW, 0, 3);
    run.start();
    tap(&run.w, Key::F8, false);
    assert!(run.series_asked());
    run.ended();
    assert_eq!(run.toolbar(), "idle");
    assert!(!run.series_asked());

    // A jog still stops on the key without a question.
    act_open(&run.w, |c| c.jog(-1));
    tap(&run.w, Key::F8, false);
    assert!(!run.series_asked());
    assert_eq!(
        run.w.controller.lock().unwrap().jog_bar_view().motion,
        Some(Text::new(TextKey::JogStopping))
    );
    settle(&run.w);
}

#[test]
fn capture_run_view_stop_key_repeat_does_not_confirm() {
    let run = Run::new(SLOW, 0, 20);
    run.start();
    let f8 = || Key::F8.into();
    key(&run.w, WindowEvent::KeyPressed { text: f8() });
    assert!(run.series_asked());
    for _ in 0..3 {
        key(&run.w, WindowEvent::KeyPressRepeated { text: f8() });
    }
    assert!(run.series_asked(), "a held key answers nothing");
    assert_eq!(run.toolbar(), "running");
    // The window-level route takes a repeat without answering either.
    assert!(window_f8(&run.w, true));
    run.w.pump();
    assert!(run.series_asked());
    assert_eq!(run.toolbar(), "running");
    key(&run.w, WindowEvent::KeyReleased { text: f8() });
    key(&run.w, WindowEvent::KeyPressed { text: f8() });
    assert!(!run.series_asked());
    assert_eq!(run.toolbar(), "stopping");
    run.ended();
}

#[test]
fn capture_run_view_start_refusals() {
    // A connection test holds the rail.
    let run = Run::new(SLOW, 0, 1);
    act_open(&run.w, AppController::test_rig);
    assert_eq!(reason(&run.w), "Wait for the rail to stop");
    assert_eq!(run.in_toolbar("Start capture"), Some(false));
    act_open(&run.w, AppController::start_capture);
    assert_eq!(run.toolbar(), "idle");
    settle(&run.w);
    act_open(&run.w, AppController::close_rig_test);
    assert_eq!(run.in_toolbar("Start capture"), Some(true));

    // A folder that already holds a finished run: the next start is not refused.
    run.start();
    run.ended();
    run.start();
    run.ended();
    assert_eq!(run.view().error, None);
    assert_eq!(run.in_toolbar("Start capture"), Some(true));
    assert_eq!(run.in_toolbar("Resume"), None);
    assert!(run.w.controller.lock().unwrap().notifications().is_empty());

    // A fuse that runs: it stays unsettled until the controller reads it.
    let run = Run::new("", 0, 1);
    fuse_beside(&run, "capture_run_refusals");
    assert_eq!(reason(&run.w), FUSE_REASON);
    assert!(run.w.shows(FUSE_REASON));
    assert_eq!(run.in_toolbar("Start capture"), Some(false));
    act_open(&run.w, AppController::start_capture);
    assert_eq!(run.toolbar(), "idle");
    settle_fuse(&run);
    assert_eq!(run.in_toolbar("Start capture"), Some(true));
}

/// Opens a project tab over two fixture frames and selects the Live stack tab
/// again.
fn open_tab(run: &Run, name: &str) {
    act_open(&run.w, |c| {
        c.set_scratch_root_for_test(common::tree(&format!("{name}_scratch")));
        common::open_mantis64_tab(c, name, 2);
        select_live(c);
    });
}

fn select_live(c: &mut AppController) {
    c.select_project(c.project_tabs().len() - 1);
}

/// Starts a fuse on a new project tab and selects the Live stack tab again.
fn fuse_beside(run: &Run, name: &str) {
    open_tab(run, name);
    act_open(&run.w, |c| {
        c.select_project(0);
        assert!(c.start_fuse());
        select_live(c);
    });
}

fn settle_fuse(run: &Run) {
    act_open(&run.w, common::settle_all);
}

#[test]
fn capture_run_view_fuse_waits_behind_capture() {
    for (case, extra) in [
        ("finished", ""),
        ("stopped", SLOW),
        ("failed", "fault = \"refuse-move\""),
    ] {
        let run = Run::new(extra, 0, 3);
        open_tab(&run, &format!("capture_run_queue_{case}"));
        run.start();
        act_open(&run.w, |c| c.select_project(0));
        run.press("Queued");
        let fuse = || {
            let c = run.w.controller.lock().unwrap();
            c.job_view().state
        };
        assert_eq!(fuse(), RunState::Queued { position: 1 }, "{case}");
        if case == "stopped" {
            act_open(&run.w, AppController::stop_capture);
        }
        wait_for(&run.w, "the capture's end", |c| !c.rig().busy());
        assert!(!matches!(fuse(), RunState::Queued { .. }), "{case}");
        assert!(
            run.w.controller.lock().unwrap().any_job_running(),
            "{case}: the fuse started"
        );
        settle_fuse(&run);
        act_open(&run.w, select_live);
        let after = match case {
            "finished" => "idle",
            _ => "resumable",
        };
        assert_eq!(run.toolbar(), after, "{case}");
    }
}

#[test]
fn capture_run_view_resume_waits_for_fuse() {
    let run = Run::new(SLOW, 0, 5);
    run.start();
    run.wait_shot(1);
    run.press("Stop");
    run.ended();
    fuse_beside(&run, "capture_run_resume_fuse");
    assert_eq!(run.in_toolbar("Resume"), Some(false));
    assert_eq!(
        run.view().resume_reason.as_ref().map(english),
        Some(FUSE_REASON.to_string())
    );
    assert!(run.w.shows(FUSE_REASON));
    act_open(&run.w, AppController::resume_capture);
    assert_eq!(run.toolbar(), "resumable");
    settle_fuse(&run);
    assert_eq!(run.in_toolbar("Resume"), Some(true));
    assert_eq!(run.view().resume_reason, None);
    assert!(!run.w.shows(FUSE_REASON));
}

fn rail_asked(run: &Run) -> bool {
    run.w.controller.lock().unwrap().rail_close_open()
}

fn tab_asked(run: &Run) -> bool {
    run.w.controller.lock().unwrap().live_close_open()
}

#[test]
fn capture_run_view_quit_asks_and_stops() {
    let run = Run::new(SLOW, 0, 40);
    let events = common::record_events(&mut run.w.controller.lock().unwrap());
    run.start();
    // A close replaces the series question; Cancel leaves the run going.
    tap(&run.w, Key::F8, false);
    assert!(run.series_asked());
    act_open(&run.w, AppController::window_close);
    assert!(rail_asked(&run) && !run.series_asked());
    assert!(run.w.shows("The rail is moving"));
    run.w.press("Cancel");
    assert!(!rail_asked(&run) && !run.series_asked());
    run.wait_shot(shot(&run.view()) + 1);
    assert_eq!(run.toolbar(), "running");
    assert_eq!(closes(&events), 0);

    act_open(&run.w, AppController::window_close);
    run.w.press("Stop rail and quit");
    assert_eq!(closes(&events), 1);
    run.ended();
    assert_eq!(run.toolbar(), "resumable");
    assert!(run.log().len() < 41);

    // A quit's teardown stops a run too.
    run.press("Resume");
    run.wait_shot(1);
    act_open(&run.w, AppController::stop_background_work);
    let c = run.w.controller.lock().unwrap();
    assert_eq!(c.rig().status(), RigStatus::NotConnected);
    assert!(!c.rig().busy());
    drop(c);
    assert!(run.log().len() < 41);
}

#[test]
fn capture_run_view_tab_close_asks() {
    const BODY: &str = "Closing the tab stops it.";
    const CONFIRM: &str = "Stop and close";
    let run = Run::new(SLOW, 0, 40);
    let close = || act_open(&run.w, |c| c.request_close(0));
    let open = || run.w.controller.lock().unwrap().project_tabs().len();
    run.start();
    close();
    assert!(tab_asked(&run));
    assert!(run.w.shows("A capture is running") && run.w.shows(BODY));
    // The window's question stacks above and returns to this one.
    act_open(&run.w, AppController::window_close);
    assert!(rail_asked(&run));
    act_open(&run.w, AppController::rail_close_cancelled);
    assert!(tab_asked(&run));
    run.w.press("Cancel");
    assert!(!tab_asked(&run) && !run.w.shows(BODY));
    assert_eq!(open(), 1);
    run.wait_shot(shot(&run.view()) + 1);
    assert_eq!(run.toolbar(), "running");

    run.press("Pause");
    wait_for(&run.w, "the pause", |c| {
        c.capture_view().toolbar == "paused"
    });
    close();
    assert!(tab_asked(&run));
    run.w.press(CONFIRM);
    assert!(!tab_asked(&run));
    assert_eq!(open(), 0);
    settle(&run.w);
    assert!(!run.w.controller.lock().unwrap().any_job_running());
    assert!(run.log().len() < 41);
}

#[test]
fn capture_run_view_rig_actions_gated() {
    let with_other = |dir: Option<PathBuf>| {
        save_simulator(dir.as_ref().expect("a config folder"), "other", "");
        AppController::with_capture_config_dir(dir)
    };
    let run = Run::over(with_other, SLOW, 0, 40);
    let saved = |name: &str| {
        run.config
            .path()
            .join(format!("capture-profiles/{name}.toml"))
            .is_file()
    };
    let menu = || {
        act_open(&run.w, AppController::toggle_rig_menu);
        common::settle_slide();
        let rows = ["Disconnect", "Test connection\u{2026}", "other"]
            .map(|label| button_enabled(&run.w, label));
        act_open(&run.w, AppController::toggle_rig_menu);
        common::settle_slide();
        rows
    };
    run.start();
    for state in ["running", "paused"] {
        if state == "paused" {
            run.press("Pause");
            wait_for(&run.w, "the pause", |c| {
                c.capture_view().toolbar == "paused"
            });
        }
        assert_eq!(menu(), [Some(false); 3], "{state}");
        act_open(&run.w, |c| {
            c.press_rig_action();
            c.test_rig();
            assert!(c.select_rig_profile("other").is_err());
            assert!(c.rig().test().is_none());
            c.open_rig_settings();
        });
        common::settle_slide();
        assert!(
            !run.w.app.global::<Shell>().get_rig_editor().delete_enabled,
            "{state}"
        );
        assert_eq!(button_enabled(&run.w, "Delete"), Some(false), "{state}");
        act_open(&run.w, |c| {
            c.delete_rig_profile();
            c.close_rig_settings();
            c.open_new_rig_profile();
            c.edit_rig_settings(|editor| editor.edit_name("fresh"));
        });
        assert!(
            !run.w.app.global::<Shell>().get_rig_editor().can_save,
            "{state}"
        );
        act_open(&run.w, |c| {
            c.save_rig_settings();
            c.close_rig_settings();
        });
        common::settle_slide();
        assert!(saved("sim") && !saved("fresh"), "{state}");
        let c = run.w.controller.lock().unwrap();
        assert_eq!(c.rig().status(), RigStatus::Connected, "{state}");
        assert_eq!(c.rig().view().name, Text::plain("sim"), "{state}");
        assert_eq!(c.capture_view().toolbar, state);
    }
    run.press("Stop");
    run.ended();
    assert_eq!(menu(), [Some(true); 3]);
    act_open(&run.w, AppController::open_rig_settings);
    common::settle_slide();
    assert!(run.w.app.global::<Shell>().get_rig_editor().delete_enabled);
    assert_eq!(button_enabled(&run.w, "Delete"), Some(true));
}

#[test]
fn capture_run_view_no_travel_warns() {
    const WARNING: &str = "This rail does not know its ends";
    let run = Run::new(&format!("{SLOW}\nreport_travel = false"), 0, 40);
    let asked = |case: &str| {
        assert!(run.w.shows(WARNING), "{case}");
        let at = run.position();
        run.run_a_while();
        assert_eq!(run.position(), at, "{case}: nothing moves");
        assert!(!run.w.controller.lock().unwrap().rig().busy(), "{case}");
    };
    run.press("Start capture");
    asked("start");
    run.w.press("Cancel");
    assert_eq!(run.toolbar(), "idle");
    run.press("Start capture");
    run.w.press("Move");
    assert_eq!(run.toolbar(), "running");
    run.wait_shot(1);
    run.press("Stop");
    run.ended();

    run.press("Resume");
    asked("resume");
    run.w.press("Cancel");
    assert_eq!(run.toolbar(), "resumable");
    run.press("Resume");
    run.w.press("Move");
    run.press("Pause");
    wait_for(&run.w, "the pause", |c| {
        c.capture_view().toolbar == "paused"
    });
    // A stop drops a Resume that waits on the warning.
    run.press("Resume");
    assert!(run.w.shows(WARNING));
    act_open(&run.w, AppController::stop_capture);
    assert!(!run.w.shows(WARNING));
    run.ended();
    assert_eq!(run.toolbar(), "resumable");

    run.press("Resume");
    run.w.press("Move, don't ask again this session");
    assert_eq!(run.toolbar(), "running");
    run.press("Stop");
    run.ended();
    run.press("Resume");
    assert!(!run.w.shows(WARNING));
    assert_eq!(run.toolbar(), "running");
    run.press("Stop");
    run.ended();
}

/// Runs a capture of two frames to its end with no window, whose poll timer
/// would send the banners.
fn run_without_window(extra: &str, focused: bool) -> (AppController, TempDir) {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", extra);
    let mut c = AppController::with_capture_config_dir(Some(config.path().to_path_buf()));
    c.take_live_stack();
    c.select_rig_profile("sim").unwrap();
    c.live_edit_range(RangeField::Start, "0");
    c.live_edit_range(RangeField::End, "1");
    c.live_edit_range(RangeField::Step, "1000");
    c.live_edit_timing("settle_s", "0");
    c.live_set_output_folder(config.path().join("run"));
    c.connect_rig();
    drain(&mut c);
    c.set_window_focused(1, focused);
    c.start_capture();
    assert!(c.any_job_running());
    drain(&mut c);
    (c, config)
}

fn drain(c: &mut AppController) {
    for _ in 0..6000 {
        c.poll_rig();
        if !c.rig().busy() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("waited a minute for the rig worker");
}

#[test]
fn capture_run_view_finished_notifies_in_background() {
    for focused in [false, true] {
        let (mut c, _config) = run_without_window("", focused);
        assert_eq!(c.capture_view().toolbar, "idle");
        assert!(c.notifications().is_empty(), "focused {focused}");
        assert!(c.visible_toast().is_none(), "focused {focused}");
        let banners = c.take_native_notifications();
        assert_eq!(banners.len(), usize::from(!focused), "focused {focused}");
        for banner in banners {
            assert_eq!(
                focusforge_gui::texts::english(&banner.title),
                "Capture finished"
            );
            let body = banner
                .context
                .iter()
                .map(focusforge_gui::texts::english)
                .collect::<Vec<_>>()
                .join(" \u{b7} ");
            assert!(body.starts_with("Live stack \u{b7} "), "{body}");
        }
    }
    // A failure in the background raises its banner as well as its record.
    let (mut c, _config) = run_without_window("fault = \"refuse-move\"", false);
    assert_eq!(c.notifications().len(), 1);
    assert!(c.visible_toast().is_none());
    let banners = c.take_native_notifications();
    assert_eq!(banners.len(), 1);
    assert_eq!(
        focusforge_gui::texts::english(&banners[0].title),
        "Capture failed"
    );
}

const NO_FRAMES: &str = "No preview: this rig does not send frames.";
const CAPTION: &str = "Preview, not aligned";
const CAPTION_ALIGNED: &str = "Preview, aligned";

/// A composite's samples, read as the canvas reads them, and its Z-Map indices.
fn planes(composite: &Path, zmap: &Path) -> (Vec<u16>, Vec<u16>) {
    let composite = TiffStack::open_staged(composite).expect("the composite opens");
    let header = composite.header(0);
    let whole = Rect::new(0, 0, header.width, header.height);
    let pixels = (header.width * header.height) as usize;
    let mut samples = vec![0; pixels * header.samples_per_pixel as usize];
    PaneReader::read_step_into(&composite, whole, NonZeroU32::MIN, &mut samples)
        .expect("the composite reads");
    let zmap = ZMapReader::open(zmap).expect("the Z-Map opens");
    assert_eq!(zmap.dimensions(), (header.width, header.height));
    let mut indices = vec![0; pixels];
    zmap.read_tile_into(whole, &mut indices)
        .expect("the Z-Map reads");
    (samples, indices)
}

/// Three 256 px windows of one `mantis-512` frame, each 5 x 3 px further along
/// and at full contrast in its own third: frames that alignment moves onto each
/// other, each the sharpest somewhere.
fn drifting_frames(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let source = common::workspace_root().join("fixtures/mantis-512");
    let stack = TiffStack::open(source).expect("mantis-512 opens");
    let side = 256;
    for i in 0..3 {
        let window = Rect::new(128 + 5 * i, 128 + 3 * i, side, side);
        let mut tile = stack.read_tile(3, window).expect("a window");
        let spp = tile.samples_per_pixel;
        for (at, sample) in tile.samples.iter_mut().enumerate() {
            let x = at as u32 / spp % side;
            if x * 3 / side != i {
                *sample = *sample / 8 * 7 + u16::MAX / 16;
            }
        }
        let spec = TiffSpec {
            width: side,
            height: side,
            samples_per_pixel: tile.samples_per_pixel,
            description: None,
        };
        let path = dir.join(format!("{i:02}.tif"));
        let mut writer = TiffWriter::create(&path, spec).expect("frame create");
        let whole = Rect {
            x: 0,
            y: 0,
            ..window
        };
        writer
            .write_tile(whole, &tile.samples)
            .expect("frame write");
        writer.finish().expect("frame finish");
    }
}

/// The planes of a new default `depth-map` live stack folding the frames of
/// `log`, found in `folder`, in log order, aligned or not.
fn fold_of(folder: &Path, log: &[ShotRecord], align: bool) -> (Vec<u16>, Vec<u16>) {
    let algorithm = registry::find_stack("depth-map").expect("depth-map is registered");
    let resolved = params::resolve_in(
        algorithm.params(),
        &ParamValues::new(),
        None,
        &host::snapshot(),
    )
    .expect("the defaults resolve");
    let values = params::resolved_values(&resolved);
    let mut fold: Option<LiveFold> = None;
    for shot in log {
        let path = folder.join(shot.frame.as_ref().expect("the shot has a frame"));
        let set = open_frame_set(&[path], job::host_budget()).expect("the frame opens");
        let (width, height) = set.reader.dimensions();
        let samples = set.reader.frame(0).samples_per_pixel;
        fold.get_or_insert_with(|| {
            let live =
                LiveDepthMap::new(width, height, samples, &values, DEFAULT_TILE_SIZE).unwrap();
            LiveFold::new(live, align)
        })
        .fold(set.reader)
        .expect("the frame folds");
    }
    let out = TempDir::new().unwrap();
    let (composite, zmap) = (out.path().join("c.tif"), out.path().join("z.tif"));
    let fold = fold.expect("a logged frame");
    fold.live()
        .write(&composite, Some(&zmap))
        .expect("the reference writes");
    let (samples, indices) = planes(&composite, &zmap);
    assert!(
        indices.iter().any(|&index| index != indices[0]),
        "one frame wins every pixel, so the fold order would not show"
    );
    (samples, indices)
}

impl Run {
    /// Polls until every delivered frame is in the preview.
    fn preview_settled(&self) {
        wait_for(&self.w, "the preview", |c| !c.live_preview_busy());
    }

    /// Clicks the Settings tab's Align frames switch.
    fn click_align(&self) {
        // Tall enough to show the panel's last section without scrolling.
        let size = slint::PhysicalSize::new(1280, 1600);
        self.w.app.window().set_size(size);
        self.w.app.global::<Shell>().set_dock_tab("settings".into());
        self.w.pump();
        let shown = self
            .w
            .app
            .global::<Shell>()
            .get_live_settings()
            .align_frames;
        let switch = ElementQuery::from_root(&self.w.app)
            .match_descendants()
            .match_predicate(|e| e.type_name().as_deref() == Some("FFLiveSettingsPanel"))
            .find_first()
            .expect("the settings panel is on screen")
            .query_descendants()
            .match_accessible_role(AccessibleRole::Button)
            .match_accessible_label("Align frames")
            .find_first()
            .expect("the panel holds the switch");
        assert_eq!(switch.accessible_checked(), Some(shown));
        self.w.click(&switch);
        self.w.pump();
        assert_eq!(
            self.w
                .app
                .global::<Shell>()
                .get_live_settings()
                .align_frames,
            !shown
        );
    }

    /// The preview holds the fold of the frames logged in `folder`, aligned or
    /// not, and the left pane the last of them.
    fn assert_preview_of_log(&self, folder: &Path, shots: usize, align: bool) {
        self.preview_settled();
        let log = read_log(folder);
        assert_eq!(log.len(), shots);
        let c = self.w.controller.lock().unwrap();
        let live = c.live_planes().expect("the preview wrote");
        assert_eq!(live.frames, shots);
        let (composite, zmap) = planes(&live.composite, &live.zmap);
        assert_eq!(c.live_preview_aligned(), align);
        let (expected, indices) = fold_of(folder, &log, align);
        assert!(
            composite == expected,
            "{shots} shots: the composite differs"
        );
        assert!(zmap == indices, "{shots} shots: the Z-Map differs");
        let last = log.last().and_then(|shot| shot.frame.clone()).unwrap();
        let path = folder.join(&last);
        assert_eq!(c.frame_pane(), Some(FramePane::Frame(path, None)));
        assert_eq!(c.frame_pane_label(), last);
        assert_eq!(c.frame_pane_label_mark(), None);
    }

    /// Detaches the Composite pane into its own window, runs `read` on whether
    /// that window shows a text, and docks it back.
    fn detached<T>(&self, read: impl FnOnce(&dyn Fn(&str) -> bool) -> T) -> T {
        self.w
            .app
            .global::<Shell>()
            .invoke_composite_undock_requested();
        let window = bridge::comparison_window().expect("the composite is detached");
        window
            .window()
            .set_size(slint::LogicalSize::new(820.0, 600.0));
        let answer = read(&|text| {
            ElementHandle::find_by_accessible_label(&*window, text)
                .next()
                .is_some()
        });
        bridge::dock_comparison_for_inspection();
        self.w.pump();
        answer
    }
}

#[test]
fn capture_run_view_preview_equals_live_stack() {
    for (from, to, shots) in [(0, 2, 3), (4, 0, 5)] {
        // The run's range spans the replayed frames, so the shots differ.
        let span = format!("frames_span_mm = [0, {}]", shots - 1);
        let run = Run::new(&span, from, to);
        run.click_align();
        run.press("Start capture");
        run.ended();
        run.assert_preview_of_log(&run.folder(), shots, false);

        let mut c = run.w.controller.lock().unwrap();
        assert!(c.overlay_available());
        c.set_overlay_on(true);
        let overlay = c.overlay_draw().expect("the overlay draws");
        let frames = OverlayDraw::for_opacity(shots as u32, 1.0);
        assert_eq!(overlay.table, frames.table);
        assert!(overlay.ops.is_empty());
    }
}

#[test]
fn capture_run_view_preview_viewport() {
    let run = Run::new("", 0, 2);
    // Smaller than the 64 px frames, so a fit leaves room to zoom in.
    let pane = PaneRect {
        x: 0.0,
        y: 0.0,
        width: 48.0,
        height: 48.0,
        scale_factor: 1.0,
    };
    let cards = |run: &Run| {
        [
            run.w.found("FFCanvas::live-frame-placeholder"),
            run.w.found("FFCanvas::live-composite-placeholder"),
        ]
    };
    act_open(&run.w, |c| c.set_pane_geometry(pane, pane));
    assert_eq!(run.w.controller.lock().unwrap().plane_draw(), None);
    assert_eq!(cards(&run), [true, true], "before the first write");
    assert!(!run.w.shows(CAPTION) && !run.w.shows(CAPTION_ALIGNED));

    run.press("Start capture");
    run.ended();
    run.preview_settled();
    act_open(&run.w, |c| c.set_pane_geometry(pane, pane));
    assert_eq!(cards(&run), [false, false], "after the first write");
    assert!(run.w.shows(CAPTION_ALIGNED));

    let mut c = run.w.controller.lock().unwrap();
    assert!(c.frame_draw().is_some() && c.plane_draw().is_some());
    c.fit();
    let fitted = c.zoom_readout();
    c.zoom_in();
    let zoomed = c.zoom_readout();
    assert_ne!(zoomed, fitted);
    c.fit();
    assert_eq!(c.zoom_readout(), fitted);
    c.zoom_in();

    let frames = common::workspace_root().join("fixtures/mantis-64/frames");
    let load = c.open_paths(&[frames]).expect("the folder loads");
    load.join().expect("the load worker did not panic");
    c.settle_open().expect("the load settles");
    c.select_project(0);
    c.set_pane_geometry(pane, pane);
    c.zoom_in();
    c.zoom_in();
    let project = c.zoom_readout();
    assert_ne!(project, zoomed);
    c.take_live_stack();
    assert_eq!(c.zoom_readout(), zoomed, "the preview keeps its viewport");
    c.select_project(0);
    assert_eq!(c.zoom_readout(), project, "the project keeps its viewport");
}

#[test]
fn capture_run_view_backend_error_keeps_preview() {
    let slow = format!("{SLOW}\nframes_span_mm = [0, 4]");
    let run = Run::new(&slow, 0, 4);
    act_open(&run.w, |c| {
        c.live_edit_timing("frame_timeout_s", "1");
    });
    run.click_align();
    run.start();
    run.wait_shot(2);
    run.press("Stop");
    run.ended();
    let taken = run.log().len();
    assert!((2..5).contains(&taken), "{taken}");

    let faulty = format!("{slow}\nfault = \"no-frame-arrived\"");
    save_simulator(run.config.path(), "sim", &faulty);
    act_open(&run.w, |c| c.select_rig_profile("sim").unwrap());
    connect(&run.w);
    run.press("Resume");
    run.ended();
    let c = run.w.controller.lock().unwrap();
    let failed = c.notifications().iter().any(|n| n.kind == Kind::Failure);
    assert!(failed, "the run ends Failed");
    drop(c);
    assert_eq!(run.toolbar(), "resumable");
    assert!(run.w.shows("Failed"));
    run.assert_preview_of_log(&run.folder(), taken, false);
}

#[test]
fn capture_run_view_preview_follows_frame_source() {
    let run = Run::new("frame_source = false", 0, 2);
    run.press("Start capture");
    run.ended();
    assert_eq!(run.toolbar(), "idle");
    assert_eq!(run.log().len(), 3);
    {
        let c = run.w.controller.lock().unwrap();
        assert_eq!(c.live_planes(), None);
        assert_eq!(c.live_frame(), None);
        assert_eq!(c.live_preview_reason(), Some(Text::new(TextKey::NoPreview)));
        assert!(!c.live_preview_busy());
    }
    assert!(!run.config.path().join("scratch/live").exists());
    for text in ["No live preview", NO_FRAMES] {
        let panes = ElementHandle::find_by_accessible_label(&run.w.app, text).count();
        assert_eq!(panes, 2, "{text}");
    }
    run.detached(|shows| {
        assert!(shows("No live preview") && shows(NO_FRAMES));
        assert!(!shows(CAPTION) && !shows(CAPTION_ALIGNED));
    });

    save_simulator(run.config.path(), "frames", "");
    act_open(&run.w, |c| {
        c.select_rig_profile("frames").unwrap();
        c.live_set_output_folder(run.config.path().join("second"));
    });
    connect(&run.w);
    run.press("Start capture");
    run.ended();
    run.preview_settled();
    let c = run.w.controller.lock().unwrap();
    assert_eq!(c.live_planes().expect("a preview").frames, 3);
    assert_eq!(c.live_preview_reason(), None);
    drop(c);
    assert!(!run.w.shows("No live preview"));
}

#[test]
fn capture_run_view_preview_stopped_while_the_run_goes_on() {
    let run = Run::new(SLOW, 0, 3);
    run.start();
    run.wait_shot(1);
    run.press("Pause");
    run.run_a_while();
    run.preview_settled();
    let written = run.w.controller.lock().unwrap().live_planes();
    let written = written.expect("the preview wrote");
    assert!(run.w.shows(CAPTION_ALIGNED));
    run.detached(|shows| assert!(shows(CAPTION_ALIGNED) && !shows("Preview stopped")));

    // Without its folder the preview's next write fails.
    std::fs::remove_dir_all(written.composite.parent().unwrap()).unwrap();
    run.press("Resume");
    run.ended();
    run.preview_settled();
    assert_eq!(run.toolbar(), "idle", "the run goes on");
    assert_eq!(run.log().len(), 4);
    {
        let c = run.w.controller.lock().unwrap();
        assert!(c.live_preview_stopped());
        assert_eq!(c.live_planes(), Some(written));
    }
    assert!(run.w.shows("Preview stopped") && !run.w.shows(CAPTION_ALIGNED));
    run.detached(|shows| assert!(shows("Preview stopped") && !shows(CAPTION_ALIGNED)));

    act_open(&run.w, |c| c.select_plus());
    run.detached(|shows| assert!(!shows("Preview stopped"), "off the Live stack tab"));
}

#[test]
fn capture_run_view_preview_aligns_as_the_switch_stood_at_its_start() {
    let run = Run::new("", 0, 2);
    let frames = run.config.path().join("drift");
    drifting_frames(&frames);
    let drift = format!(
        "frames = {:?}\nframes_span_mm = [0, 2]\n{SLOW}",
        frames.display().to_string()
    );
    save_profile(run.config.path(), "drift", "simulator", &drift, None);
    act_open(&run.w, |c| c.select_rig_profile("drift").unwrap());
    connect(&run.w);
    assert!(
        run.w.app.global::<Shell>().get_live_settings().align_frames,
        "on by default"
    );

    // Switched off mid-run: the running preview goes on aligned.
    run.start();
    run.wait_shot(1);
    run.press("Pause");
    run.run_a_while();
    run.click_align();
    assert!(run.w.controller.lock().unwrap().live_preview_aligned());
    run.press("Resume");
    run.ended();
    run.assert_preview_of_log(&run.folder(), 3, true);
    let log = run.log();
    assert!(
        fold_of(&run.folder(), &log, true) != fold_of(&run.folder(), &log, false),
        "alignment changes nothing on these frames, so the switch would not show"
    );

    // The next fresh preview reads the switch.
    run.press("Start capture");
    run.ended();
    run.assert_preview_of_log(&run.folder(), 3, false);
}

#[test]
fn capture_run_view_preview_caption_follows_alignment() {
    let run = Run::new(SLOW, 0, 3);
    // The captions the pane and the detached window show: aligned, unaligned.
    let captions = |run: &Run| {
        let pane = (run.w.shows(CAPTION_ALIGNED), run.w.shows(CAPTION));
        let window = run.detached(|shows| (shows(CAPTION_ALIGNED), shows(CAPTION)));
        assert_eq!(pane, window, "pane and detached window");
        pane
    };

    run.click_align();
    run.start();
    run.wait_shot(1);
    run.press("Pause");
    run.run_a_while();
    run.preview_settled();
    assert_eq!(captions(&run), (false, true));
    run.click_align();
    assert_eq!(
        captions(&run),
        (false, true),
        "the running preview's caption"
    );

    // Without its folder the preview's next write fails.
    let written = run.w.controller.lock().unwrap().live_planes();
    let written = written.expect("the preview wrote").composite;
    std::fs::remove_dir_all(written.parent().unwrap()).unwrap();
    run.press("Resume");
    run.ended();
    run.preview_settled();
    assert!(run.w.shows("Preview stopped"));
    assert_eq!(captions(&run), (false, false));

    std::fs::rename(run.folder(), run.config.path().join("first")).unwrap();
    run.press("Start capture");
    run.ended();
    run.preview_settled();
    assert_eq!(captions(&run), (true, false));
    assert!(!run.w.shows("Preview stopped"));
}

#[test]
fn capture_run_view_output_folder_refuses_start() {
    let run = Run::new("", 0, 2);
    let file = run.config.path().join("a-file");
    std::fs::write(&file, b"").unwrap();
    let under_file = file.join("shots").display().to_string();
    let typed = |text: &str| {
        run.w
            .app
            .global::<Shell>()
            .invoke_live_output_folder_edited(text.into());
        run.w.pump();
        let settings = run.w.app.global::<Shell>().get_live_settings();
        assert_eq!(settings.output_folder, text);
        (
            settings.output_folder_invalid,
            settings.output_folder_note.to_string(),
            reason(&run.w),
            run.in_toolbar("Start capture"),
        )
    };
    for (text, why) in [
        ("", "Set an output folder"),
        ("shots/mantis", "Give the output folder a full path"),
        (under_file.as_str(), "This path runs through a file"),
    ] {
        let refused = (true, String::new(), why.to_string(), Some(false));
        assert_eq!(typed(text), refused, "{text:?}");
    }
    let unmade = run.config.path().join("unmade").display().to_string();
    let accepted = |note: &str| (false, note.to_string(), String::new(), Some(true));
    assert_eq!(typed(&unmade), accepted("Created at start"));
    let made = run.config.path().display().to_string();
    assert_eq!(typed(&made), accepted(""));
}

impl Run {
    /// `reopen_tab`, then the output folder chosen again as a returning user
    /// would; any settings edit retires the last run's card.
    fn reopen_tab_on_parent(&self) {
        self.reopen_tab();
        act_open(&self.w, |c| c.live_set_output_folder(self.parent()));
    }

    /// Closes the Live stack tab, the only tab, and opens it again.
    fn reopen_tab(&self) {
        act_open(&self.w, |c| {
            c.close_project(0);
            assert!(!c.live_stack_selected(), "the tab closed");
            c.take_live_stack();
            assert_eq!((c.live_frame(), c.live_planes()), (None, None));
        });
    }

    /// Presses Resume and checks that, before any new shot reaches the window,
    /// the left pane shows the last frame logged in `folder` and the preview's
    /// first write holds some of the logged frames, none beyond them.
    fn resume_over_log(&self, folder: &Path) {
        let log = read_log(folder);
        let last = log.last().and_then(|shot| shot.frame.as_ref());
        let last = folder.join(last.expect("a logged frame"));
        self.press("Resume");
        {
            let c = self.w.controller.lock().unwrap();
            assert_eq!(c.live_frame(), Some(last.as_path()));
            assert_eq!(c.frame_pane(), Some(FramePane::Frame(last, None)));
        }
        // Only a poll hands new shots to the preview, so its first write covers
        // the log alone, from its first frame on.
        let deadline = Instant::now() + Duration::from_secs(60);
        let first = loop {
            if let Some(planes) = self.w.controller.lock().unwrap().live_planes() {
                break planes;
            }
            assert!(Instant::now() < deadline, "the logged frames never wrote");
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            (1..=log.len()).contains(&first.frames),
            "the first write holds {} of {} logged frames",
            first.frames,
            log.len()
        );
    }

    /// Starts the run and stops it once the log in its folder (or in `below`
    /// within it) holds two shots, short of all `total`; returns that folder.
    fn stop_midway(&self, below: Option<&str>, total: usize) -> PathBuf {
        let made = self.start_in_new_folder();
        let folder = below.map_or_else(|| made.clone(), |name| made.join(name));
        let log = folder.join(CAPTURE_LOG);
        wait_for(&self.w, "two logged shots", |_| {
            capture_log::read(&log).is_ok_and(|log| log.shots.len() >= 2)
        });
        self.press("Stop");
        self.ended();
        let logged = read_log(&folder).len();
        assert!((2..total).contains(&logged), "{logged}");
        folder
    }
}

#[test]
fn capture_run_view_preview_after_reopen_folds_the_logged_shots() {
    let run = Run::new(&format!("{SLOW}\nframes_span_mm = [0, 4]"), 0, 4);
    let folder = run.stop_midway(None, 5);
    run.reopen_tab_on_parent();
    run.resume_over_log(&folder);
    run.ended();
    assert_eq!(run.toolbar(), "idle");
    run.assert_preview_of_log(&folder, 5, true);

    // A fresh Start capture from a reopened tab folds its own shots alone.
    run.reopen_tab_on_parent();
    let second = run.config.path().join("second");
    act_open(&run.w, |c| set_up_capture(c, second.clone(), 0, 2));
    run.start();
    assert_eq!(run.w.controller.lock().unwrap().live_frame(), None);
    run.ended();
    run.assert_preview_of_log(&run_folders(&second)[0], 3, true);
}

#[test]
fn capture_run_view_preview_after_reopen_second_axis() {
    let turn = format!("{SLOW}\nframes_span_mm = [0, 3]\nturntable_degrees = [0, 360]");
    let run = Run::new(&turn, 0, 3);
    act_open(&run.w, |c| {
        c.live_edit_second_axis("second_axis_step", "90");
        c.live_edit_second_axis("second_axis_count", "2");
    });
    let second = run.stop_midway(Some(&folder_name(1, 2, 90, "degrees")), 4);
    run.reopen_tab_on_parent();
    run.resume_over_log(&second);
    run.ended();
    assert_eq!(run.toolbar(), "idle");
    run.assert_preview_of_log(&second, 4, true);
}

#[test]
fn capture_run_view_preview_after_reopen_missing_frame() {
    let run = Run::new(SLOW, 0, 4);
    run.stop_midway(None, 5);
    let first = run.log()[0].frame.clone().expect("a frame is logged");
    std::fs::remove_file(run.folder().join(first)).unwrap();
    run.reopen_tab_on_parent();
    run.press("Resume");
    run.ended();
    run.preview_settled();
    assert!(run.w.controller.lock().unwrap().live_preview_stopped());
    assert!(run.w.shows("Preview stopped"));
    assert_eq!(run.toolbar(), "idle", "the run goes on");
    assert_eq!(run.log().len(), 5);
}

/// A connected window on `mantis-512`, shooting `from` to `to` nanometres in
/// 1 mm steps with `passes` re-shoot passes.
fn gap_run(extra: &str, from: i64, to: i64, passes: i64) -> Run {
    let frames = common::workspace_root().join("fixtures/mantis-512/frames");
    let settings = format!("frames = {:?}\n{extra}", frames.display().to_string());
    let controller = move |dir: Option<PathBuf>| {
        let dir = dir.expect("a config folder");
        save_profile(&dir, "sim", "simulator", &settings, None);
        AppController::with_capture_config_dir(Some(dir))
    };
    let run = Run::over(controller, "", 0, 1);
    act_open(&run.w, |c| {
        let mm = |nm: i64| format!("{}", nm as f64 / MM as f64);
        c.live_edit_range(RangeField::Start, &mm(from));
        c.live_edit_range(RangeField::End, &mm(to));
        c.live_step_reshoot(passes);
    });
    run
}

/// Every shot past the seventh is defocused: gaps no pass closes.
fn open_gaps(extra: &str, reverse: bool, passes: i64) -> Run {
    let extra = format!("frames_span_mm = [0.1, 7.1]\ndefocus_after = 7\n{extra}");
    let (from, to) = (MM / 10, 7 * MM + MM / 10);
    let (from, to) = if reverse { (to, from) } else { (from, to) };
    gap_run(&extra, from, to, passes)
}

/// 1 mm per frame in 1 mm steps: gaps one pass closes.
fn closing_gaps(extra: &str) -> Run {
    gap_run(&format!("frames_span_mm = [0, 7]\n{extra}"), 0, 7 * MM, 1)
}

impl Run {
    /// Waits for the preview's first write and gives both panes 400 px.
    fn size_panes(&self) {
        wait_for(&self.w, "the first write", |c| c.live_planes().is_some());
        let pane = PaneRect {
            x: 0.0,
            y: 0.0,
            width: 400.0,
            height: 400.0,
            scale_factor: 1.0,
        };
        act_open(&self.w, |c| c.set_pane_geometry(pane, pane));
        assert!(self.w.controller.lock().unwrap().plane_draw().is_some());
    }

    fn marks(&self) -> GapMarks {
        self.w.controller.lock().unwrap().live_gap_marks()
    }

    fn card(&self) -> RunCard {
        let c = self.w.controller.lock().unwrap();
        c.live_run_card().expect("a run card")
    }

    fn frames(&self) -> FrameList {
        self.w.controller.lock().unwrap().live_frame_list()
    }

    fn next_run_shown(&self) -> bool {
        self.w.controller.lock().unwrap().live_next_run_shown()
    }

    fn flagged(&self) -> Vec<String> {
        let rows = self.frames().rows.into_iter();
        rows.filter(|row| !row.flags.is_empty())
            .map(|row| row.rail)
            .collect()
    }

    /// Asserts that every mark is a cell of the 64 px grid under the pane's
    /// draw.
    fn assert_marks_on_the_grid(&self, marks: &GapMarks) {
        let draw = self.w.controller.lock().unwrap().plane_draw();
        let draw = draw.expect("the composite is drawn");
        let (scale_x, scale_y) = (
            draw.dst.2 / draw.src.2 as f32,
            draw.dst.3 / draw.src.3 as f32,
        );
        for cell in &marks.cells {
            let (x, y, width, height) = cell.rect;
            let left = (x - draw.dst.0) / scale_x + draw.src.0 as f32;
            let top = (y - draw.dst.1) / scale_y + draw.src.1 as f32;
            for at in [left / 64.0, top / 64.0] {
                assert!((at - at.round()).abs() < 0.01, "{cell:?} in {draw:?}");
            }
            assert!((width - 64.0 * scale_x).abs() < 0.01, "{cell:?}");
            assert!((height - 64.0 * scale_y).abs() < 0.01, "{cell:?}");
        }
    }
}

/// Asserts that every cell element `root` shows stands at a mark's place from
/// the pane's origin, and that every mark inside the 400 px test pane is shown;
/// the 8 px colour marks are left out.
fn assert_cells_shown<T: slint::ComponentHandle>(root: &T, marks: &GapMarks) {
    let elements = ElementQuery::from_root(root)
        .match_descendants()
        .match_predicate(|e| e.type_name().as_deref() == Some("FFGapCell") && e.size().width > 10.0)
        .find_all();
    let shown: Vec<[f32; 4]> = elements
        .iter()
        .map(|cell| {
            let (at, size) = (cell.absolute_position(), cell.size());
            [at.x, at.y, size.width, size.height]
        })
        .collect();
    let marked: Vec<[f32; 4]> = marks
        .cells
        .iter()
        .map(|cell| [cell.rect.0, cell.rect.1, cell.rect.2, cell.rect.3])
        .collect();
    if marked.is_empty() {
        assert!(shown.is_empty(), "{shown:?}");
        return;
    }
    // The pane's origin: the offset most elements share with a mark of their size.
    let offsets = || {
        shown.iter().flat_map(|e| {
            let sized = marked
                .iter()
                .filter(|m| (e[2] - m[2]).abs() < 0.5 && (e[3] - m[3]).abs() < 0.5);
            sized.map(|m| [e[0] - m[0], e[1] - m[1]])
        })
    };
    let near = |a: [f32; 2], b: [f32; 2]| (a[0] - b[0]).abs() < 0.5 && (a[1] - b[1]).abs() < 0.5;
    let origin = offsets()
        .max_by_key(|&at| offsets().filter(|&other| near(at, other)).count())
        .expect("a shown cell");
    let same = |a: &[f32; 4], b: &[f32; 4]| {
        (a[0] - origin[0] - b[0]).abs() < 0.5
            && (a[1] - origin[1] - b[1]).abs() < 0.5
            && (a[2] - b[2]).abs() < 0.5
            && (a[3] - b[3]).abs() < 0.5
    };
    let inside = |m: &&[f32; 4]| m[0] >= 0.0 && m[1] >= 0.0 && m[0] + m[2] <= 400.0;
    let mut inner = marked.iter().filter(inside);
    let each_marked = inner.all(|m| shown.iter().any(|e| same(e, m)));
    let each_shown = shown.iter().all(|e| marked.iter().any(|m| same(e, m)));
    assert!(
        each_marked && each_shown,
        "shown {shown:?}, marked {marked:?}"
    );
}

/// The card's gap rows as `(number, range)`.
fn gap_rows(card: &RunCard) -> Vec<(usize, String)> {
    let rows = card.rows.iter().filter_map(|row| match row {
        CardRow::Gap { flag, range } => Some((flag.number, english(range))),
        _ => None,
    });
    rows.collect()
}

#[test]
fn capture_run_view_gap_flags_overlay() {
    for reverse in [false, true] {
        let mut counts = Vec::new();
        for align in [true, false] {
            let run = open_gaps(SLOW, reverse, 0);
            if !align {
                run.click_align();
            }
            run.start();
            run.wait_shot(2);
            run.size_panes();
            assert_eq!(run.marks(), GapMarks::default(), "before a check ends");
            assert_cells_shown(&run.w.app, &GapMarks::default());
            assert_eq!(run.toolbar(), "running");
            run.ended();
            run.preview_settled();
            run.size_panes();

            let marks = run.marks();
            let gaps = gap_rows(&run.card());
            assert!(!marks.cells.is_empty() && !gaps.is_empty());
            let labels: Vec<usize> = marks.labels.iter().map(|label| label.number).collect();
            assert_eq!(labels, (1..=gaps.len()).collect::<Vec<_>>());
            for (label, (_, range)) in marks.labels.iter().zip(&gaps) {
                assert_eq!(english(&label.words), range.replace('\u{2013}', "to"));
            }
            assert_cells_shown(&run.w.app, &marks);
            counts.push(marks.cells.len());
            if !align {
                run.assert_marks_on_the_grid(&marks);
                act_open(&run.w, AppController::zoom_in);
                let zoomed = run.marks();
                assert_eq!(zoomed.cells.len(), marks.cells.len());
                assert_ne!(zoomed.cells, marks.cells, "the cells follow the picture");
                run.assert_marks_on_the_grid(&zoomed);
                act_open(&run.w, AppController::fit);
            }

            run.w
                .app
                .global::<Shell>()
                .invoke_composite_undock_requested();
            let window = bridge::comparison_window().expect("the composite is detached");
            window
                .window()
                .set_size(slint::LogicalSize::new(820.0, 600.0));
            run.w.pump();
            assert_cells_shown(&*window, &run.marks());
            bridge::dock_comparison_for_inspection();
            run.w.pump();

            let shots = run.log().len();
            run.assert_preview_of_log(&run.folder(), shots, align);
        }
        assert_eq!(counts[0], counts[1], "alignment moves cells, none is lost");
    }
}

#[test]
fn capture_run_view_reshoot_closes_gap() {
    // One pass closes the gaps.
    let run = closing_gaps(SLOW);
    run.start();
    wait_for(&run.w, "the re-shoot pass", |c| {
        c.capture_view()
            .shot
            .is_some_and(|shot| shot.key == TextKey::LiveReshootShot && shot.values[0] == "1")
    });
    let card = run.card();
    assert_eq!(card.heading, Some(Text::new(TextKey::Reshoot)));
    let title = words(&card.title);
    assert!(title.starts_with("Re-shoot pass 1: "), "{card:?}");
    assert!(run.w.shows("Re-shoot"));
    run.size_panes();
    wait_for(&run.w, "the cells", |c| {
        !c.live_gap_marks().cells.is_empty()
    });
    assert!(run.marks().labels.is_empty(), "no label while the run runs");
    assert!(!run.flagged().is_empty());
    run.ended();
    run.preview_settled();
    assert_eq!(run.marks(), GapMarks::default());
    assert!(run.flagged().is_empty());
    let card = run.card();
    assert_eq!(
        (
            words(&card.heading).as_str(),
            card.icon,
            words(&card.title).as_str()
        ),
        ("Last run", "check", "Focus gaps closed")
    );
    assert!(card.rows.is_empty() && run.log().iter().any(|shot| shot.pass == 1));

    // A gap open at the limit stays flagged.
    let run = open_gaps("", false, 1);
    run.start();
    run.ended();
    run.preview_settled();
    run.size_panes();
    let card = run.card();
    assert_eq!(card.icon, "flag");
    assert_eq!(
        words(&card.title),
        "Focus gaps remain after 1 re-shoot pass"
    );
    let gaps = gap_rows(&card);
    assert!(!gaps.is_empty() && !run.marks().cells.is_empty() && !run.flagged().is_empty());
    for (_, range) in &gaps {
        assert!(range.ends_with(" mm"), "{range}");
    }
    assert!(run.w.shows("Focus gaps remain after 1 re-shoot pass"));

    // With no pass allowed, the gaps are only reported.
    let run = open_gaps("", false, 0);
    run.start();
    run.ended();
    run.preview_settled();
    let card = run.card();
    assert_eq!(words(&card.title), "Focus gaps found");
    assert_eq!(card.lines, [Text::new(TextKey::LiveNothingReshot)]);
    assert!(!gap_rows(&card).is_empty() && !run.flagged().is_empty());
    assert!(run.log().iter().all(|shot| shot.pass == 0));
    assert_eq!(run.log().len(), 8);

    // A stopped preview draws no cell; the flags and the card stay.
    let run = open_gaps(SLOW, false, 1);
    run.start();
    run.size_panes();
    // Without its folder the preview's next write fails.
    let written = run.w.controller.lock().unwrap().live_planes();
    let written = written.expect("the preview wrote");
    std::fs::remove_dir_all(written.composite.parent().unwrap()).unwrap();
    run.ended();
    run.preview_settled();
    assert!(run.w.controller.lock().unwrap().live_preview_stopped());
    assert_eq!(run.marks(), GapMarks::default());
    assert_cells_shown(&run.w.app, &GapMarks::default());
    assert!(!run.flagged().is_empty() && !gap_rows(&run.card()).is_empty());
}

#[test]
fn capture_run_view_second_axis_follows_capability() {
    // Without a frame source the same run has no gap display at all.
    let run = open_gaps("frame_source = false", false, 1);
    run.start();
    wait_for(&run.w, "the run's end", |c| {
        assert_eq!(c.live_gap_marks(), GapMarks::default());
        assert!(
            c.live_run_card()
                .is_none_or(|card| card.heading != Some(Text::new(TextKey::Reshoot)))
        );
        let rows = c.live_frame_list().rows;
        assert!(rows.iter().all(|row| row.flags.is_empty()));
        c.capture_view().toolbar == "idle"
    });
    let card = run.card();
    assert_eq!((card.icon, &card.title), ("", &None));
    assert!(card.positions.is_empty() && card.rows.is_empty() && card.lines.is_empty());
    assert_eq!(card.closing.len(), 1);
    let closing = english(&card.closing[0]);
    assert!(closing.starts_with("8 shots done"), "{card:?}");
    assert_eq!(english(&run.frames().rows[0].name), "shot 1");
    assert_eq!(english(&run.frames().count), "8");
    assert!(run.w.shows("No live preview"));
    assert_eq!(run.toolbar(), "idle");
    assert!(!words(&run.view().shot).contains("Position"));

    // With a second axis each position counts and restarts the list.
    let turn = format!("{SLOW}\nframes_span_mm = [0, 2]\nturntable_degrees = [0, 360]");
    let run = Run::new(&turn, 0, 2);
    act_open(&run.w, |c| {
        c.live_edit_second_axis("second_axis_step", "90");
        c.live_edit_second_axis("second_axis_count", "2");
    });
    run.start();
    for (position, value, kept) in [(1, 0, 0), (2, 90, 3)] {
        let at = Text::new(TextKey::LivePositionShot)
            .value(position.to_string())
            .value("2")
            .value("2")
            .value("3");
        assert_eq!(
            english(&at),
            format!("Position {position} of 2 \u{b7} shot 2 of 3")
        );
        wait_for(&run.w, "two shots of the position", |c| {
            c.capture_view().shot.as_ref() == Some(&at)
        });
        let card = run.card();
        assert_eq!(words(&card.heading), "Turntable");
        assert_eq!(
            words(&card.title),
            format!("Stack {position} of 2: {value} degrees")
        );
        assert!(card.lines.is_empty(), "{card:?}");
        assert_eq!(run.badge(), (format!("{} / 6", kept + 2), true));
        assert_eq!(run.frames().rows.len(), 2, "the list restarts");
    }
    run.ended();
    let positions: Vec<String> = run.card().positions.iter().map(english).collect();
    assert_eq!(
        positions,
        ["Stack 1 of 2: no focus gaps", "Stack 2 of 2: no focus gaps"]
    );
    assert!(run.w.shows("Stack 2 of 2: no focus gaps"));

    // Without one neither shows.
    let run = Run::new(SLOW, 0, 2);
    run.start();
    run.wait_shot(1);
    assert_eq!(run.w.controller.lock().unwrap().live_run_card(), None);
    assert!(!words(&run.view().shot).contains("Position") && !run.w.shows("Turntable"));
    run.ended();
    assert!(run.card().positions.is_empty());
}

#[test]
fn capture_run_view_images_and_last_run() {
    let run = Run::new(&format!("{SLOW}\nframes_span_mm = [0, 4]"), 0, 4);
    assert!(run.next_run_shown() && run.frames().rows.is_empty());
    run.stop_midway(None, 5);
    let log = run.log();
    let kept = log.len();
    let list = run.frames();
    let names: Vec<_> = list.rows.iter().map(|row| english(&row.name)).collect();
    let logged: Vec<_> = log.iter().filter_map(|shot| shot.frame.clone()).collect();
    assert_eq!(names, logged, "the rows are in shot order");
    {
        use slint::Model as _;
        let rows = run.w.app.global::<Shell>().get_live_frames();
        assert_eq!(rows.row_count(), kept);
        for (index, row) in rows.iter().enumerate() {
            let [red, green, blue] = job::source_color(index as u16, 5);
            assert_eq!(
                row.chip,
                slint::Color::from_rgb_u8(red, green, blue),
                "row {index} takes its place in the five planned frames"
            );
        }
    }
    assert_eq!(list.rows[1].rail, "1.000 mm");
    assert_eq!(english(&list.count), format!("{kept} of 5"));
    assert_eq!(words(&list.note), "Pass 0");
    let card = run.card();
    let title = words(&card.title);
    assert_eq!(title, format!("{kept} of 5 frames kept"));
    assert_eq!(card.lines, [Text::new(TextKey::LiveResumeNote)]);
    assert!(!run.next_run_shown() && !run.w.shows("Next run"));
    assert!(run.w.shows(&title) && run.w.shows(&names[0]));

    // The reopened tab's output folder holds no unfinished run, so the toolbar
    // offers no Resume and the card names none. A reopened tab starts on the
    // default folder, which on a machine in use holds runs of its own, so the
    // test opens it on an empty one.
    let empty = run.config.path().join("empty");
    act_open(&run.w, |c| c.set_output_folder_for_test(empty));
    run.reopen_tab();
    let unoffered = RunCard {
        lines: Vec::new(),
        ..card
    };
    // A row's warning comes from the preview's fold, which timing decides.
    let unmarked = |mut list: FrameList| {
        list.rows.iter_mut().for_each(|row| row.warning = None);
        list
    };
    assert_eq!(
        (unmarked(run.frames()), run.card()),
        (unmarked(list.clone()), unoffered)
    );
    act_open(&run.w, |c| c.live_set_output_folder(run.parent()));
    run.press("Resume");
    assert_eq!(
        unmarked(run.frames()).rows[..kept],
        unmarked(list.clone()).rows[..],
        "a resume keeps them"
    );
    // A setting changed while the run runs leaves the run's card in place.
    act_open(&run.w, |c| c.live_edit_timing("settle_s", "0"));
    run.ended();
    assert!(!run.next_run_shown());
    assert_eq!(english(&run.frames().count), "5");
    let card = run.card();
    let closing = english(&card.closing[0]);
    assert!(closing.starts_with("5 shots done"), "{card:?}");
    assert_eq!(words(&card.title), "No focus gaps");

    // Each setting, and an applied step plan, brings the next run's summary
    // back; a start hides it.
    type Change = fn(&Run);
    let changes: [Change; 8] = [
        |run| act_open(&run.w, |c| c.live_edit_range(RangeField::End, "2")),
        |run| act_open(&run.w, |c| c.live_edit_timing("settle_s", "0")),
        |run| act_open(&run.w, |c| c.live_edit_second_axis("second_axis_step", "1")),
        |run| act_open(&run.w, |c| c.live_step_reshoot(0)),
        |run| act_open(&run.w, AppController::live_toggle_align_frames),
        |run| {
            let other = run.config.path().join("other");
            act_open(&run.w, |c| c.live_set_output_folder(other));
        },
        |run| press_in(&run.w, "FFJogBar", "End"),
        |run| {
            act_open(&run.w, |c| {
                c.toggle_calculator();
                c.calculator_apply();
            });
        },
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let folder = run.config.path().join(format!("run-{index}"));
        act_open(&run.w, |c| set_up_capture(c, folder, 0, 1));
        run.start();
        assert!(!run.next_run_shown(), "{index}: a start hides it");
        assert!(run.frames().rows.len() < 2, "{index}: a fresh list");
        run.ended();
        assert!(!run.next_run_shown(), "{index}");
        change(&run);
        assert!(run.next_run_shown() && run.w.shows("Next run"), "{index}");
        assert_eq!(run.w.controller.lock().unwrap().live_run_card(), None);
        assert_eq!(run.frames().rows.len(), 2, "{index}: the list stays");
    }

    // The flags sit on exactly the frames whose positions end an open gap.
    let run = open_gaps("", false, 0);
    run.start();
    run.ended();
    let ends: std::collections::BTreeSet<String> = gap_rows(&run.card())
        .iter()
        .flat_map(|(_, range)| {
            let (a, b) = range.split_once(" \u{2013} ").expect("an interval");
            let b = b.strip_suffix(" mm").expect("in millimetres");
            [format!("{a} mm"), format!("{b} mm")]
        })
        .collect();
    assert_eq!(run.flagged(), ends.into_iter().collect::<Vec<_>>());

    // A failure that can resume keeps the note.
    let run = Run::new("fault = \"no-frame-arrived\"", 0, 4);
    act_open(&run.w, |c| c.live_edit_timing("frame_timeout_s", "1"));
    run.press("Start capture");
    run.ended();
    let card = run.card();
    let title = words(&card.title);
    assert!(title.ends_with(" of 5 frames kept"), "{card:?}");
    assert_eq!(card.lines, [Text::new(TextKey::LiveResumeNote)]);
}

#[test]
fn capture_run_find_range_takes_the_first_free_folder() {
    let run = Run::new("", 0, 1);
    // The rig's own folder already holds an earlier sweep's log.
    let held = format!("focusforge-rig-{}-", std::process::id());
    let seeded: Vec<PathBuf> = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(&held) && e.path().is_dir())
        .map(|e| e.path())
        .collect();
    assert!(!seeded.is_empty(), "the connected rig has its folder");
    for folder in &seeded {
        std::fs::create_dir_all(folder.join("search-1")).unwrap();
        std::fs::write(
            folder.join("search-1").join(CAPTURE_LOG),
            b"earlier sweep\n",
        )
        .unwrap();
    }
    run.w.app.global::<Shell>().set_dock_tab("settings".into());
    run.w.pump();
    run.w.press("Find range");
    // A query builds the card's elements, which starts their fade-in.
    run.w.labels();
    mock_elapsed_time(Duration::from_secs(1));
    run.w.pump();
    act_open(&run.w, |c| {
        c.find_range_edit(RangeField::Start, "0");
        c.find_range_edit(RangeField::End, "2");
        c.find_range_edit(RangeField::Step, "1000");
    });
    press_in(&run.w, "FFInsetCard", "Search");
    settle(&run.w);
    let swept: Vec<&PathBuf> = seeded
        .iter()
        .filter(|f| f.join("search-2").join(CAPTURE_LOG).is_file())
        .collect();
    let card = run
        .w
        .controller
        .lock()
        .unwrap()
        .live_settings_view()
        .map(|v| v.find_range);
    assert_eq!(
        swept.len(),
        1,
        "the sweep lands in search-2 of the rig's folder: {card:?}"
    );
    assert_eq!(
        std::fs::read(swept[0].join("search-1").join(CAPTURE_LOG)).unwrap(),
        b"earlier sweep\n",
        "the earlier sweep folder is untouched"
    );
}

#[test]
fn capture_run_view_start_makes_a_subfolder() {
    let run = Run::new("", 0, 1);
    for _ in 0..2 {
        run.start();
        run.ended();
    }
    let folders = run_folders(&run.parent());
    assert_eq!(folders.len(), 2, "one folder per start");
    for folder in &folders {
        assert_eq!(logged_targets(&read_log(folder)), targets(0, 1));
    }
    let entries = std::fs::read_dir(run.parent()).unwrap().count();
    assert_eq!(entries, 2, "nothing else lands in the parent");
}

#[test]
fn capture_resume_list_opens_for_several() {
    let run = Run::new(SLOW, 0, 4);
    let first = run.stop_midway(None, 5);
    // One unfinished run resumes at once.
    assert_eq!(run.toolbar(), "resumable");
    run.press("Resume");
    assert_eq!(run.toolbar(), "running");
    run.ended();
    assert_eq!(read_log(&first).len(), 5);

    // Two unfinished runs ask which one.
    let older = run.stop_midway(None, 5);
    let newer = run.stop_midway(None, 5);
    assert_ne!(older, newer);
    run.press("Resume");
    let rows = {
        let c = run.w.controller.lock().unwrap();
        assert!(c.resume_list_open());
        assert_eq!(c.resume_list_selected(), newer.to_string_lossy());
        c.resume_list()
    };
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1, newer.to_string_lossy());
    assert_eq!(rows[1].1, older.to_string_lossy());
    for (row, folder) in rows.iter().zip([&newer, &older]) {
        let name = folder.file_name().unwrap().to_string_lossy();
        let note = english(&row.2);
        assert!(note.ends_with(&format!("of 5 shots · {name}")), "{note}");
    }
    assert_eq!(run.toolbar(), "resumable", "nothing starts before the pick");

    act_open(&run.w, |c| {
        c.resume_list_select(&rows[1].1);
        c.resume_list_confirm();
    });
    assert!(!run.w.controller.lock().unwrap().resume_list_open());
    assert_eq!(run.toolbar(), "running");
    run.ended();
    assert_eq!(read_log(&older).len(), 5, "the picked run finished");
    assert!(read_log(&newer).len() < 5, "the other stays unfinished");
}

#[test]
fn capture_resume_after_restart_uses_the_logs_range() {
    for typed in [("7", "9"), ("", "")] {
        let run = Run::new(SLOW, 0, 4);
        let folder = run.stop_midway(None, 5);
        let run = run.restarted();
        let fresh = run.w.controller.lock().unwrap().live_run_card();
        assert_eq!(fresh, None, "the new window shot nothing");
        act_open(&run.w, |c| {
            c.live_edit_range(RangeField::Start, typed.0);
            c.live_edit_range(RangeField::End, typed.1);
        });
        assert_eq!(run.toolbar(), "resumable");
        assert_eq!(run.in_toolbar("Resume"), Some(true));
        run.press("Resume");
        run.ended();
        assert_eq!(logged_targets(&read_log(&folder)), targets(0, 4));
        assert_eq!(english(&run.frames().count), "5", "the logged shots too");
        assert_eq!(run_folders(&run.parent()), [folder], "no second folder");
    }
}

#[test]
fn capture_folder_state_click_verifies() {
    let run = Run::new(SLOW, 0, 4);
    let folder = run.stop_midway(None, 5);
    assert_eq!(run.toolbar(), "resumable");

    // The run disappears behind the toolbar's back: the click only updates it.
    std::fs::remove_dir_all(&folder).unwrap();
    run.press("Resume");
    assert_eq!(run.toolbar(), "idle");
    assert_eq!(run.in_toolbar("Resume"), None);

    // A window gaining focus re-reads without a click.
    let again = run.stop_midway(None, 5);
    assert_eq!(run.toolbar(), "resumable");
    std::fs::remove_dir_all(&again).unwrap();
    act_open(&run.w, |c| c.set_window_focused(0, true));
    assert_eq!(run.toolbar(), "idle");

    // Start capture over a list that changed starts nothing.
    let third = run.stop_midway(None, 5);
    assert_eq!(run.toolbar(), "resumable");
    std::fs::remove_dir_all(&third).unwrap();
    run.press("Start capture");
    assert_eq!(run.toolbar(), "idle");
    assert!(run_folders(&run.parent()).is_empty());
}

#[test]
fn capture_resume_list_confirm_over_a_finished_run_starts_nothing() {
    let run = Run::new(SLOW, 0, 4);
    let older = run.stop_midway(None, 5);
    let newer = run.stop_midway(None, 5);
    run.press("Resume");
    {
        let c = run.w.controller.lock().unwrap();
        assert!(c.resume_list_open());
        assert_eq!(c.resume_list_selected(), newer.to_string_lossy());
    }
    let kept = read_log(&older).len();

    // The picked run is finished behind the list's back; the click only
    // updates the list, which closes with one run left.
    finish_by_hand(&newer);
    act_open(&run.w, |c| c.resume_list_confirm());
    assert_eq!(run.toolbar(), "resumable", "nothing started");
    {
        let c = run.w.controller.lock().unwrap();
        assert!(!c.resume_list_open());
        let rows = c.resume_list();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, older.to_string_lossy());
    }
    assert_eq!(run.in_toolbar("Resume"), Some(true));
    run.run_a_while();
    assert_eq!(run.toolbar(), "resumable");
    assert_eq!(read_log(&newer).len(), 5, "the finished run is untouched");
    assert_eq!(read_log(&older).len(), kept, "the other run did not go on");
    assert_eq!(run_folders(&run.parent()), [older, newer], "no new folder");
}

#[test]
fn capture_folder_state_focus_re_reads_both_ways() {
    let run = Run::new(SLOW, 0, 4);
    let first = run.stop_midway(None, 5);
    assert_eq!(run.toolbar(), "resumable");

    // A run finished by hand stays on offer until the window gains focus.
    finish_by_hand(&first);
    assert_eq!(run.toolbar(), "resumable", "no click, no focus, no re-read");
    act_open(&run.w, |c| c.set_window_focused(0, true));
    assert_eq!(run.toolbar(), "idle");
    assert_eq!(run.in_toolbar("Resume"), None);

    // An unfinished run appearing behind the toolbar's back.
    run.start();
    run.ended();
    let second = run.folder();
    assert_ne!(second, first);
    assert_eq!(run.toolbar(), "idle");
    cut_log(&second, 2);
    assert_eq!(run.toolbar(), "idle", "no click, no focus, no re-read");
    act_open(&run.w, |c| c.set_window_focused(0, true));
    assert_eq!(run.toolbar(), "resumable");
    assert_eq!(run.in_toolbar("Resume"), Some(true));
}

#[test]
fn capture_folder_state_typed_parent_re_reads() {
    let run = Run::new(SLOW, 0, 4);
    let folder = run.stop_midway(None, 5);
    // The run moves to another parent while the window is not looking, then a
    // focus re-read leaves the first parent empty. Copied, with only the old log
    // removed: Windows moves no folder while one of its files is open.
    let other = run.config.path().join("other");
    let moved = other.join(folder.file_name().unwrap());
    std::fs::create_dir_all(&moved).unwrap();
    for entry in std::fs::read_dir(&folder).unwrap() {
        let file = entry.unwrap().path();
        std::fs::copy(&file, moved.join(file.file_name().unwrap())).unwrap();
    }
    std::fs::remove_file(folder.join(CAPTURE_LOG)).unwrap();
    act_open(&run.w, |c| c.set_window_focused(0, true));
    assert_eq!(run.toolbar(), "idle");

    act_open(&run.w, |c| c.live_set_output_folder(other.clone()));
    assert_eq!(run.toolbar(), "resumable");
    assert_eq!(run.in_toolbar("Resume"), Some(true));

    act_open(&run.w, |c| c.live_set_output_folder(run.parent()));
    assert_eq!(run.toolbar(), "idle");
    assert_eq!(run.in_toolbar("Resume"), None);
}

/// A camera an hour ahead of this computer, uploading into `drop` all the
/// time until the returned flag is raised.
#[cfg(feature = "capture-folder")]
fn uploading_camera(drop: PathBuf) -> (Arc<AtomicBool>, thread::JoinHandle<()>) {
    let stop = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&stop);
    let camera = thread::spawn(move || {
        let staged = drop.with_extension("stage");
        std::fs::create_dir_all(&staged).unwrap();
        for n in 0.. {
            if seen.load(Ordering::SeqCst) {
                break;
            }
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            let name = format!("IMG_{n:05}.tif");
            let part = staged.join(&name);
            let when = exif_tiff::exif_text(now.as_secs() as i64 + 3600);
            write_frame_with_capture_time(&part, 64, 64, Some(&when)).unwrap();
            std::fs::rename(&part, drop.join(&name)).unwrap();
            thread::sleep(Duration::from_millis(100));
        }
    });
    (stop, camera)
}

#[cfg(feature = "capture-folder")]
#[test]
fn window_test_stores_the_drop_folder_clock_offset_and_uses_the_offset_the_test_measured() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let drop = config.path().join("drop");
    std::fs::create_dir_all(&drop).unwrap();
    let profiles = config.path().join("capture-profiles");
    let mut saved = profile::load(&profiles, "sim").unwrap();
    let settings = format!(
        "dir = {:?}\ntolerance_s = 5.0\npoll_s = 0.05",
        drop.display().to_string()
    );
    saved.frames = Some(Part {
        backend: "folder".into(),
        settings: toml::from_str(&settings).unwrap(),
    });
    profile::save(&profiles, "sim", &saved).unwrap();

    let run = Run::open(config, AppController::with_capture_config_dir, 0, 2);
    let timeout = |seconds| {
        let mut c = run.w.controller.lock().unwrap();
        c.live_edit_timing("frame_timeout_s", seconds);
    };

    // A test that gets no frame stores nothing.
    timeout("1");
    act_open(&run.w, |c| c.test_rig());
    settle(&run.w);
    {
        let mut c = run.w.controller.lock().unwrap();
        let test = c.rig().test().expect("the test modal stays open");
        assert_eq!(test.outcome.map(|o| o.id()), Some("no-frame-arrived"));
        c.close_rig_test();
    }
    let untested = profile::load(&profiles, "sim").unwrap();
    let untested = untested.frames.expect("the frames part stays").settings;
    assert!(!untested.contains_key("clock_offset_s"), "{untested:?}");

    timeout("10");
    let (stop, camera) = uploading_camera(drop);
    act_open(&run.w, |c| c.test_rig());
    settle(&run.w);
    let stored = profile::load(&profiles, "sim").unwrap();
    let offset = stored.frames.expect("the frames part stays").settings["clock_offset_s"]
        .as_float()
        .expect("the measured offset is written");
    assert!((offset - 3600.0).abs() < 5.0, "{offset}");
    {
        let mut c = run.w.controller.lock().unwrap();
        let test = c.rig().test().expect("the test modal stays open");
        assert_eq!(test.outcome.map(|o| o.id()), Some("ok"));
        let details: Vec<String> = test.rows().iter().map(|row| english(&row.detail)).collect();
        let frame = details.join("\n");
        assert!(
            frame.contains("Frame arrived") && !frame.contains("clock"),
            "the window shows the frame, not the clock: {frame}"
        );
        c.close_rig_test();
    }
    assert_eq!(status(&run.w), RigStatus::Connected);

    // Saving the unchanged editor keeps the rig: the chosen profile holds the
    // offset the file holds.
    act_open(&run.w, |c| {
        c.open_rig_settings();
        c.save_rig_settings();
        assert!(!c.rig_settings_open());
    });
    settle(&run.w);
    assert_eq!(status(&run.w), RigStatus::Connected);

    run.start();
    run.ended();
    stop.store(true, Ordering::SeqCst);
    camera.join().unwrap();
    assert_eq!(
        logged_targets(&run.log()),
        targets(0, 2),
        "{:?}",
        run.view()
    );
}
