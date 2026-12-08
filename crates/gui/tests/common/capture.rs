// SPDX-License-Identifier: GPL-3.0-only

//! The Live stack tab over a simulated rig, shared by the capture tests.

#![allow(dead_code)]

use focusforge_gui::Shell;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use focusforge_capture::profile::{self, Part, Profile};
use focusforge_gui::bridge::window_stop_key;
use focusforge_gui::rig::RigStatus;
use focusforge_gui::{AppController, ShellEvent};
use i_slint_backend_testing::{AccessibleRole, ElementQuery};
use slint::ComponentHandle;
use slint::platform::{Key, WindowEvent};
use slint::winit_030::winit::keyboard::{Key as WinitKey, ModifiersState, NamedKey};

use super::{Headless, headless, workspace_root};

/// Upper bound on one rig worker answer; a settled worker answers at once.
const ANSWER: Duration = Duration::from_secs(60);

/// Writes profile `name` under `config`. A device backend is saved only to be
/// edited: the tests never connect it, and install a device lister before the
/// editor shows it.
pub fn save_profile(
    config: &Path,
    name: &str,
    backend: &str,
    settings: &str,
    trigger: Option<&str>,
) {
    assert!(
        ["simulator", "process", "nonesuch", "wemacro", "grbl"].contains(&backend),
        "test profiles name a simulated or process backend; WeMacro and GRBL are only saved and edited, never connected"
    );
    let dir = config.join("capture-profiles");
    let profile = Profile {
        backend: backend.to_string(),
        backend_settings: toml::from_str(settings).expect("test settings are TOML"),
        trigger: trigger.map(|backend| Part {
            backend: backend.to_string(),
            settings: toml::Table::new(),
        }),
        frames: None,
        mechanics: Default::default(),
    };
    profile::save(&dir, name, &profile).expect("the profile saves");
}

/// A simulated rig over the 64 px fixture frames, with `extra` settings.
pub fn save_simulator(config: &Path, name: &str, extra: &str) {
    let frames = workspace_root().join("fixtures/mantis-64/frames");
    let settings = format!("frames = {:?}\n{extra}", frames.display().to_string());
    save_profile(config, name, "simulator", &settings, None);
}

/// A window on the Live stack tab whose rig reads `config`.
pub fn window(config: &Path) -> Headless {
    let w = headless(AppController::with_capture_config_dir(Some(
        config.to_path_buf(),
    )));
    w.controller.lock().unwrap().take_live_stack();
    w.pump();
    w
}

/// Drains the rig worker and pushes the result, as the window's poll timer does.
pub fn poll(w: &Headless) {
    w.controller.lock().unwrap().poll_rig();
    w.pump();
}

/// Polls until `done` holds for the controller.
pub fn wait_for(w: &Headless, what: &str, done: impl Fn(&AppController) -> bool) {
    let deadline = Instant::now() + ANSWER;
    loop {
        poll(w);
        if done(&w.controller.lock().unwrap()) {
            return;
        }
        assert!(Instant::now() < deadline, "waited a minute for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Polls until the worker has answered every command.
pub fn settle(w: &Headless) {
    wait_for(w, "the rig worker", |c| !c.rig().busy());
}

pub fn status(w: &Headless) -> RigStatus {
    w.controller.lock().unwrap().rig().status()
}

/// Whether the button labelled `label` is enabled; `None` when none is on screen.
pub fn button_enabled(w: &Headless, label: &str) -> Option<bool> {
    ElementQuery::from_root(&w.app)
        .match_descendants()
        .match_accessible_role(AccessibleRole::Button)
        .match_accessible_label(label)
        .find_first()
        .and_then(|button| button.accessible_enabled())
}

/// Presses the button labelled `label` inside the dialog component `dialog`.
pub fn press_in(w: &Headless, dialog: &str, label: &str) {
    let dialog_name = dialog.to_string();
    let button = ElementQuery::from_root(&w.app)
        .match_descendants()
        .match_predicate(move |e| e.type_name().as_deref() == Some(dialog_name.as_str()))
        .find_first()
        .unwrap_or_else(|| panic!("{dialog} is on screen"))
        .query_descendants()
        .match_accessible_role(AccessibleRole::Button)
        .match_accessible_label(label)
        .find_first()
        .unwrap_or_else(|| panic!("{dialog} holds {label}"));
    w.click(&button);
}

pub fn reason(w: &Headless) -> String {
    w.app
        .global::<Shell>()
        .get_start_capture_reason()
        .to_string()
}

/// Connects the chosen profile's rig and waits for it.
pub fn connect(w: &Headless) {
    w.controller.lock().unwrap().connect_rig();
    settle(w);
    assert_eq!(status(w), RigStatus::Connected);
}

fn send(w: &Headless, event: WindowEvent) {
    w.app.window().dispatch_event(event);
    w.pump();
}

/// Presses and releases `key` in the window, holding Shift around it.
pub fn tap(w: &Headless, key: Key, shift: bool) {
    let held = |pressed: bool, key: Key| {
        let text = key.into();
        send(
            w,
            if pressed {
                WindowEvent::KeyPressed { text }
            } else {
                WindowEvent::KeyReleased { text }
            },
        );
    };
    if shift {
        held(true, Key::Shift);
    }
    held(true, key);
    held(false, key);
    if shift {
        held(false, Key::Shift);
    }
}

/// A window with the rig of profile `sim` connected.
pub fn connected_window(config: &Path) -> Headless {
    let w = window(config);
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("sim")
        .unwrap();
    connect(&w);
    w
}

/// Applies `change` to the controller and pushes it, without waiting for the
/// rig.
pub fn act_open(w: &Headless, change: impl FnOnce(&mut AppController)) {
    change(&mut w.controller.lock().unwrap());
    w.pump();
}

pub type Events = Arc<Mutex<Vec<ShellEvent>>>;

/// How many times the window was told to close.
pub fn closes(events: &Events) -> usize {
    let events = events.lock().unwrap();
    let closing = |e: &&ShellEvent| **e == ShellEvent::WindowCloseRequested;
    events.iter().filter(closing).count()
}

/// Offers one press of F8, or the repeat of a held one, to the window-level
/// stop check; true when taken.
pub fn window_f8(w: &Headless, repeat: bool) -> bool {
    let f8 = WinitKey::Named(NamedKey::F8);
    let mut c = w.controller.lock().unwrap();
    let mods = ModifiersState::empty();
    window_stop_key(&mut c, true, repeat, false, &f8, None, mods)
}
