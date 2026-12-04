// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared by the contract and process tests: the reference driver, the
//! fixture frames and the two ways to open the same simulated rig.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use focusforge_capture::sequencer::Rig;
use focusforge_capture_backends::process::confirm::{ConfirmedDrivers, DriverIdentity};
use focusforge_capture_backends::{OpenContext, OpenError, open};

pub const DRIVER: &str = env!("CARGO_BIN_EXE_focusforge-sim-driver");

pub fn frames_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames")
}

pub fn table(text: &str) -> toml::Table {
    toml::from_str(text).expect("test settings are valid TOML")
}

/// Simulator settings over the fixture frames, plus `extra` TOML lines.
pub fn sim(extra: &str) -> toml::Table {
    table(&format!(
        "frames = {:?}\n{extra}",
        frames_dir().display().to_string()
    ))
}

pub fn context(out: &Path) -> OpenContext<'_> {
    OpenContext {
        out_dir: out,
        span_nm: None,
        confirmed_drivers: None,
    }
}

/// The list of confirmed drivers every `open_process` call shares.
pub fn confirmed_list() -> &'static Path {
    static LIST: OnceLock<PathBuf> = OnceLock::new();
    LIST.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        dir.join(format!("confirmed-drivers-{}.toml", std::process::id()))
    })
}

/// Confirms the driver `settings` name, if it resolves to a file.
pub fn confirm_command(settings: &toml::Table) {
    static WRITING: Mutex<()> = Mutex::new(());
    let Some(command) = settings.get("command").and_then(toml::Value::as_str) else {
        return;
    };
    let working_dir = settings.get("working_dir").and_then(toml::Value::as_str);
    if let Ok(identity) = DriverIdentity::of(command, working_dir.map(Path::new)) {
        let _writing = WRITING.lock().unwrap();
        ConfirmedDrivers::new(confirmed_list())
            .confirm(&identity)
            .expect("the test list is writable");
    }
}

/// The `process` settings that run the reference driver on `simulator`
/// settings, with `flags` after them and `extra` TOML lines beside `command`.
pub fn driver_table(simulator: &toml::Table, flags: &[&str], extra: &str) -> toml::Table {
    let args: Vec<toml::Value> = simulator
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .chain(flags.iter().map(|f| f.to_string()))
        .map(toml::Value::String)
        .collect();
    let mut settings = table(extra);
    settings.insert("command".into(), DRIVER.into());
    settings.insert("args".into(), toml::Value::Array(args));
    settings
}

/// The reference driver over the fixture frames.
pub fn driver(flags: &[&str], extra: &str) -> toml::Table {
    driver_table(&sim(""), flags, extra)
}

/// Opens the `process` backend with the driver already confirmed.
pub fn open_process(settings: &toml::Table, out: &Path) -> Result<Rig, OpenError> {
    confirm_command(settings);
    let ctx = OpenContext {
        confirmed_drivers: Some(confirmed_list()),
        ..context(out)
    };
    open("process", settings, &ctx)
}

/// Where the simulated rig runs.
#[derive(Debug, Clone, Copy)]
pub enum Backend {
    InProcess,
    OverProcess,
}

impl Backend {
    pub fn open(self, simulator: &toml::Table, out: &Path) -> Rig {
        let opened = match self {
            Backend::InProcess => open("simulator", simulator, &context(out)),
            Backend::OverProcess => {
                open_process(&driver_table(simulator, &[], "quit_grace_s = 0.5"), out)
            }
        };
        match opened {
            Ok(rig) => rig,
            Err(e) => panic!("{self:?} backend opens: {e}"),
        }
    }
}
