// SPDX-License-Identifier: GPL-3.0-only
//! One cargo feature per capture backend. A backend is compiled in only when
//! its feature is on; [`open`] turns a backend id and its settings table into
//! a connected [`Rig`]; [`attach_parts`] swaps the rig's trigger and frame
//! source for the ones a profile names separately.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use focusforge_capture::profile::Part;
use focusforge_capture::sequencer::Rig;
use focusforge_capture::{CaptureError, FrameSource, Trigger};

#[cfg(feature = "simulator")]
mod simulated;

#[cfg(any(feature = "wemacro", feature = "grbl"))]
mod devices;

#[cfg(feature = "wemacro")]
mod wemacro;

#[cfg(feature = "grbl")]
mod grbl;

#[cfg(feature = "process")]
pub mod process;

pub mod rig;

mod rows;
pub use rows::KindSettings;

/// One device a setting can name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundDevice {
    /// What the setting is set to: a serial port's name or a Bluetooth address.
    pub value: String,
    /// What the system says of it, for the user to tell devices apart.
    pub detail: String,
    /// Whether leaving the setting out would pick this device.
    pub automatic: bool,
}

/// The devices a setting can name, and why none is the automatic choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceList {
    pub devices: Vec<FoundDevice>,
    /// Why no device is automatic, when the setting has an automatic choice
    /// and found none.
    pub reason: Option<String>,
}

#[cfg(feature = "ccapi")]
mod tether;

#[cfg(feature = "folder")]
mod folder;

/// The wait of a queueing frame source: asks `check` for a frame or a terminal
/// error, again after each change signalled on `changed`, and returns
/// `timed_out`'s error once `timeout` has passed.
#[cfg(any(feature = "process", feature = "ccapi"))]
fn next_queued_frame<S>(
    mut state: std::sync::MutexGuard<'_, S>,
    changed: &std::sync::Condvar,
    timeout: std::time::Duration,
    mut check: impl FnMut(&mut S) -> Option<Result<focusforge_capture::Frame, CaptureError>>,
    timed_out: impl FnOnce(&S) -> CaptureError,
) -> Result<focusforge_capture::Frame, CaptureError> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(result) = check(&mut state) {
            return result;
        }
        let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return Err(timed_out(&state));
        };
        state = changed
            .wait_timeout(state, left)
            .expect("the frame queue state is never poisoned")
            .0;
    }
}

/// Names of the backends this build contains.
pub fn compiled_backends() -> &'static [&'static str] {
    &[
        #[cfg(feature = "simulator")]
        "simulator",
        #[cfg(feature = "wemacro")]
        "wemacro",
        #[cfg(feature = "grbl")]
        "grbl",
        #[cfg(feature = "process")]
        "process",
    ]
}

/// Names of the trigger and frame-source backends this build contains. They
/// never serve as a rail, and a rail backend never serves as one of them.
pub fn compiled_parts() -> &'static [&'static str] {
    &[
        #[cfg(feature = "ccapi")]
        "ccapi",
        #[cfg(feature = "folder")]
        "folder",
    ]
}

/// Whether the part `id` can fire the camera. A frames-only part such as
/// `folder` cannot, and is never offered or accepted as a profile's `trigger`.
pub fn serves_as_trigger(id: &str) -> bool {
    id != "folder"
}

/// Where and over what range a session happens; the same for every backend.
#[derive(Debug, Clone, Copy)]
pub struct OpenContext<'a> {
    /// Where the session's frames land.
    pub out_dir: &'a Path,
    /// The positions the session visits, lowest and highest. Only the
    /// simulator reads it, to lay its frames over; absent, it uses its travel.
    pub span_nm: Option<(i64, i64)>,
    /// The per-user list of drivers the user confirmed. The `process`
    /// backend starts only a driver on it; with no list, none is confirmed.
    pub confirmed_drivers: Option<&'a Path>,
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(
        "the driver {} (blake3 {hash}) has not been confirmed to run",
        .path.display()
    )]
    UnconfirmedDriver { path: PathBuf, hash: String },
    #[error(
        "the {id} backend is not available in this build; compiled backends: {}",
        if .compiled.is_empty() { "none".to_string() } else { .compiled.join(", ") }
    )]
    NotAvailable {
        id: String,
        compiled: Vec<&'static str>,
    },
    #[error("backend setting `{key}`: {detail}")]
    Settings { key: String, detail: String },
    #[error(transparent)]
    Device(#[from] CaptureError),
}

/// Connects the backend `id` with its own `settings` table.
#[cfg_attr(not(feature = "simulator"), allow(unused_variables))]
pub fn open(id: &str, settings: &toml::Table, ctx: &OpenContext) -> Result<Rig, OpenError> {
    match id {
        #[cfg(feature = "simulator")]
        "simulator" => simulated::open(settings, ctx),
        #[cfg(feature = "wemacro")]
        "wemacro" => wemacro::open(settings),
        #[cfg(feature = "grbl")]
        "grbl" => grbl::open(settings),
        #[cfg(feature = "process")]
        "process" => process::open(settings, ctx),
        _ => Err(OpenError::NotAvailable {
            id: id.to_string(),
            compiled: compiled_backends().to_vec(),
        }),
    }
}

/// Every id this build can describe and check: the rail backends and the parts.
fn compiled_kinds() -> Vec<&'static str> {
    [compiled_backends(), compiled_parts()].concat()
}

fn not_available(id: &str) -> OpenError {
    OpenError::NotAvailable {
        id: id.to_string(),
        compiled: compiled_kinds(),
    }
}

/// The settings the backend `id` offers, with the rows that depend on the
/// values in `current` (WeMacro's `transport`, CCAPI's `https`). Reads at most
/// a driver's description file; never opens a device or starts a driver.
/// `None` for an id this build lacks.
#[cfg_attr(
    not(any(feature = "wemacro", feature = "process", feature = "ccapi")),
    allow(unused_variables)
)]
pub fn describe(id: &str, current: &toml::Table) -> Option<KindSettings> {
    match id {
        #[cfg(feature = "simulator")]
        "simulator" => Some(simulated::settings()),
        #[cfg(feature = "wemacro")]
        "wemacro" => Some(wemacro::settings(current)),
        #[cfg(feature = "grbl")]
        "grbl" => Some(grbl::settings()),
        #[cfg(feature = "process")]
        "process" => Some(process::settings(current)),
        #[cfg(feature = "ccapi")]
        "ccapi" => Some(tether::ccapi::settings(current)),
        #[cfg(feature = "folder")]
        "folder" => Some(folder::settings(current)),
        _ => None,
    }
}

/// The devices the setting `key` of the backend `id` can name, as the system
/// lists them; the one the backend would pick when `key` is left out is marked.
/// Reads the system's serial port table or scans for Bluetooth LE devices,
/// until `stop` is set; opens no port and connects to nothing. An id this build
/// lacks is not available, and a `key` that names no device is refused.
#[cfg_attr(not(feature = "wemacro"), allow(unused_variables))]
pub fn list_devices(id: &str, key: &str, stop: &AtomicBool) -> Result<DeviceList, OpenError> {
    match (id, key) {
        #[cfg(feature = "wemacro")]
        ("wemacro", "port") => wemacro::list_usb(),
        #[cfg(feature = "wemacro")]
        ("wemacro", "device") => wemacro::list_bluetooth(stop),
        #[cfg(feature = "grbl")]
        ("grbl", "port") => Ok(devices::usb_listing(&devices::usb_ports()?, None)),
        _ if compiled_kinds().contains(&id) => Err(OpenError::Settings {
            key: key.to_string(),
            detail: "no device list for this setting".to_string(),
        }),
        _ => Err(not_available(id)),
    }
}

/// Runs the parser of the backend `id` over `settings` and nothing else:
/// no device is opened and no driver started, so a fault the backend
/// simulates at connect time does not show here.
#[cfg_attr(
    not(any(
        feature = "simulator",
        feature = "wemacro",
        feature = "grbl",
        feature = "process",
        feature = "ccapi",
        feature = "folder"
    )),
    allow(unused_variables)
)]
pub fn check_settings(id: &str, settings: &toml::Table) -> Result<(), OpenError> {
    match id {
        #[cfg(feature = "simulator")]
        "simulator" => simulated::check_settings(settings),
        #[cfg(feature = "wemacro")]
        "wemacro" => wemacro::check_settings(settings),
        #[cfg(feature = "grbl")]
        "grbl" => grbl::parse_settings(settings).map(drop),
        #[cfg(feature = "process")]
        "process" => process::check_settings(settings),
        #[cfg(feature = "ccapi")]
        "ccapi" => tether::ccapi::check_settings(settings),
        #[cfg(feature = "folder")]
        "folder" => folder::check_settings(settings),
        _ => Err(not_available(id)),
    }
}

/// What one part session serves: a trigger, when the part can fire the
/// camera, and a frame source.
type PartDevices = (Option<Arc<dyn Trigger>>, Arc<dyn FrameSource>);

#[cfg_attr(
    not(any(feature = "ccapi", feature = "folder")),
    allow(unused_variables)
)]
fn open_part(
    id: &str,
    settings: &toml::Table,
    ctx: &OpenContext,
) -> Result<PartDevices, OpenError> {
    match id {
        #[cfg(feature = "ccapi")]
        "ccapi" => tether::ccapi::open(settings, ctx),
        #[cfg(feature = "folder")]
        "folder" => folder::open(settings, ctx),
        _ => Err(OpenError::NotAvailable {
            id: id.to_string(),
            compiled: compiled_parts().to_vec(),
        }),
    }
}

/// Replaces the trigger and the frame source of the opened `rig` by the parts
/// a profile names. Both parts naming one backend with equal settings share one
/// session. `axis` and `second_axis` stay the rail's. An error carries the
/// profile field it comes from: `trigger`, `frames` or `<field>.<key>`.
pub fn attach_parts(
    rig: Rig,
    trigger: Option<&Part>,
    frames: Option<&Part>,
    ctx: &OpenContext,
) -> Result<Rig, OpenError> {
    attach_parts_with(rig, trigger, frames, ctx, &open_part)
}

/// Refuses a rail backend named as profile field `field` (`trigger` or `frames`).
fn refuse_rail(field: &str, part: &Part) -> Result<(), OpenError> {
    if compiled_backends().contains(&part.backend.as_str()) {
        return Err(OpenError::Settings {
            key: field.to_string(),
            detail: format!(
                "{} is a rail backend, not a trigger or frame source; \
                 compiled parts: {}",
                part.backend,
                match compiled_parts() {
                    [] => "none".to_string(),
                    parts => parts.join(", "),
                }
            ),
        });
    }
    Ok(())
}

/// Refuses a frames-only part named as the profile's `trigger`.
fn refuse_frames_only(field: &str, part: &Part) -> Result<(), OpenError> {
    if field == "trigger" && !serves_as_trigger(&part.backend) {
        return Err(OpenError::Settings {
            key: field.to_string(),
            detail: format!(
                "{} delivers frames only and cannot fire the camera",
                part.backend
            ),
        });
    }
    Ok(())
}

/// The error opening a profile gives for `part` as field `field` when its
/// backend can never serve there: a rail backend, a frames-only part named as
/// the trigger, or an id this build lacks. Touches no device and leaves the
/// part's settings unread.
pub fn check_part(field: &str, part: &Part) -> Result<(), OpenError> {
    refuse_rail(field, part)?;
    refuse_frames_only(field, part)?;
    if compiled_parts().contains(&part.backend.as_str()) {
        Ok(())
    } else {
        Err(OpenError::NotAvailable {
            id: part.backend.clone(),
            compiled: compiled_parts().to_vec(),
        })
    }
}

fn attach_parts_with(
    mut rig: Rig,
    trigger: Option<&Part>,
    frames: Option<&Part>,
    ctx: &OpenContext,
    opener: &dyn Fn(&str, &toml::Table, &OpenContext) -> Result<PartDevices, OpenError>,
) -> Result<Rig, OpenError> {
    let fields = [("trigger", trigger), ("frames", frames)];
    for (field, part) in fields.iter().filter_map(|(f, p)| p.map(|p| (*f, p))) {
        refuse_rail(field, part)?;
        refuse_frames_only(field, part)?;
    }
    let open = |field: &str, part: &Part| {
        opener(&part.backend, &part.settings, ctx).map_err(|err| match err {
            OpenError::Settings { key, detail } => OpenError::Settings {
                key: format!("{field}.{key}"),
                detail,
            },
            other => other,
        })
    };
    match (trigger, frames) {
        (Some(t), Some(f)) if t.backend == f.backend => {
            // Opened first: an id no build has is named before a settings clash.
            let (trigger, frames) = open("trigger", t)?;
            if t.settings != f.settings {
                return Err(OpenError::Settings {
                    key: "frames".to_string(),
                    detail: format!(
                        "the trigger and the frames both name {} with different settings; \
                         one backend serves both with one set of settings",
                        t.backend
                    ),
                });
            }
            if let Some(trigger) = trigger {
                rig.trigger = trigger;
            }
            rig.frames = Some(frames);
        }
        _ => {
            if let Some(part) = trigger {
                rig.trigger = open("trigger", part)?
                    .0
                    .expect("a part that serves as a trigger opens one");
            }
            if let Some(part) = frames {
                rig.frames = Some(open("frames", part)?.1);
            }
        }
    }
    Ok(rig)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(out: &Path) -> OpenContext<'_> {
        OpenContext {
            out_dir: out,
            span_nm: None,
            confirmed_drivers: None,
        }
    }

    #[cfg(not(any(feature = "simulator", feature = "wemacro", feature = "grbl")))]
    #[test]
    fn no_backend_is_compiled_without_features() {
        assert!(compiled_backends().is_empty());
    }

    #[cfg(not(any(feature = "simulator", feature = "wemacro", feature = "grbl")))]
    #[test]
    fn open_refuses_the_simulator_without_its_feature() {
        let out = tempfile::tempdir().unwrap();
        let err = open("simulator", &toml::Table::new(), &context(out.path()))
            .err()
            .expect("the simulator is compiled out");
        assert!(matches!(
            &err,
            OpenError::NotAvailable { id, compiled } if id == "simulator" && compiled.is_empty()
        ));
        assert!(err.to_string().contains("compiled backends: none"), "{err}");
    }

    #[test]
    fn open_refuses_an_id_no_build_has() {
        let out = tempfile::tempdir().unwrap();
        let err = open("nonesuch", &toml::Table::new(), &context(out.path()))
            .err()
            .expect("an unknown id is refused");
        assert!(matches!(&err, OpenError::NotAvailable { id, .. } if id == "nonesuch"));
    }

    fn part(backend: &str) -> Part {
        Part {
            backend: backend.to_string(),
            settings: toml::Table::new(),
        }
    }

    #[test]
    fn check_part_refuses_an_id_no_build_has_as_opening_it_does() {
        let out = tempfile::tempdir().unwrap();
        for field in ["trigger", "frames"] {
            let err = check_part(field, &part("nonesuch")).expect_err("no build has nonesuch");
            let opened = open_part("nonesuch", &toml::Table::new(), &context(out.path()))
                .err()
                .expect("no build has nonesuch");
            assert!(
                matches!(&err, OpenError::NotAvailable { id, .. } if id == "nonesuch"),
                "{err}"
            );
            assert_eq!(err.to_string(), opened.to_string());
        }
    }

    #[cfg(feature = "simulator")]
    #[test]
    fn check_part_refuses_a_rail_backend_naming_its_field() {
        for field in ["trigger", "frames"] {
            for &rail in compiled_backends() {
                let err = check_part(field, &part(rail)).expect_err("a rail is not a part");
                assert!(
                    matches!(&err, OpenError::Settings { key, detail }
                        if key == field && detail.starts_with(&format!("{rail} is a rail backend"))),
                    "{err}"
                );
            }
        }
    }

    #[cfg(feature = "ccapi")]
    #[test]
    fn check_part_passes_every_compiled_part() {
        for field in ["trigger", "frames"] {
            for &id in compiled_parts() {
                if field == "trigger" && !serves_as_trigger(id) {
                    continue;
                }
                let mut part = part(id);
                if id == "folder" {
                    part.settings.insert("dir".into(), "/nonexistent".into());
                }
                check_part(field, &part).expect("a compiled part passes");
            }
        }
    }

    #[cfg(feature = "ccapi")]
    #[test]
    fn ccapi_feature_registers_a_trigger_and_frame_source_only() {
        assert!(compiled_parts().contains(&"ccapi"));
        assert!(!compiled_backends().contains(&"ccapi"));
        let out = tempfile::tempdir().unwrap();
        let err = open("ccapi", &toml::Table::new(), &context(out.path()))
            .err()
            .expect("a part is not a rail");
        assert!(
            matches!(&err, OpenError::NotAvailable { id, .. } if id == "ccapi"),
            "{err}"
        );
        // The settings are read before any request goes out.
        let bad: toml::Table = toml::from_str("host = \"192.0.2.1\"\nfire_timeout_s = 0").unwrap();
        let err = open_part("ccapi", &bad, &context(out.path()))
            .err()
            .expect("a zero timeout is refused");
        assert!(
            matches!(&err, OpenError::Settings { key, .. } if key == "fire_timeout_s"),
            "{err}"
        );
    }

    #[cfg(not(feature = "ccapi"))]
    #[test]
    fn ccapi_is_not_available_without_its_feature() {
        let out = tempfile::tempdir().unwrap();
        let err = open_part("ccapi", &toml::Table::new(), &context(out.path()))
            .err()
            .expect("the feature is off");
        assert!(
            matches!(&err, OpenError::NotAvailable { id, .. } if id == "ccapi"),
            "{err}"
        );
        assert!(
            err.to_string().contains("ccapi backend is not available"),
            "{err}"
        );
    }

    #[cfg(feature = "simulator")]
    #[test]
    fn simulator_feature_registers_the_simulator() {
        assert!(compiled_backends().contains(&"simulator"));
    }

    #[cfg(feature = "wemacro")]
    #[test]
    fn wemacro_feature_registers_the_wemacro_rail() {
        assert!(compiled_backends().contains(&"wemacro"));
        let table: toml::Table = toml::from_str("speed_mm_s = 0").unwrap();
        let out = tempfile::tempdir().unwrap();
        let err = open("wemacro", &table, &context(out.path()))
            .err()
            .expect("an invalid setting is refused through the registry");
        assert!(
            matches!(&err, OpenError::Settings { key, .. } if key == "speed_mm_s"),
            "{err}"
        );
    }

    #[cfg(feature = "grbl")]
    #[test]
    fn grbl_feature_registers_the_grbl_backend() {
        assert!(compiled_backends().contains(&"grbl"));
        let table: toml::Table = toml::from_str("port = \"/dev/null\"\npulse_ms = 0").unwrap();
        let out = tempfile::tempdir().unwrap();
        let err = open("grbl", &table, &context(out.path()))
            .err()
            .expect("an invalid setting is refused through the registry");
        assert!(
            matches!(&err, OpenError::Settings { key, .. } if key == "pulse_ms"),
            "{err}"
        );
    }

    #[cfg(feature = "simulator")]
    mod simulator_settings {
        use super::*;

        fn frames() -> String {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/mantis-512/frames")
                .display()
                .to_string()
        }

        fn table(text: &str) -> toml::Table {
            toml::from_str(text).unwrap()
        }

        #[test]
        fn open_connects_the_simulator_from_a_settings_table() {
            let out = tempfile::tempdir().unwrap();
            let settings = table(&format!("frames = {:?}", frames()));
            let rig = open("simulator", &settings, &context(out.path())).expect("opens");
            assert_eq!(rig.axis.position().unwrap(), -10_000_000);
            assert!(rig.frames.is_some());
        }

        #[test]
        fn open_refuses_a_missing_frames_setting_naming_the_key() {
            let out = tempfile::tempdir().unwrap();
            let err = open("simulator", &toml::Table::new(), &context(out.path()))
                .err()
                .expect("frames is required");
            assert!(
                matches!(&err, OpenError::Settings { key, .. } if key == "frames"),
                "{err}"
            );
        }

        #[test]
        fn open_lays_the_frames_over_frames_span_mm() {
            let out = tempfile::tempdir().unwrap();
            let settings = table(&format!(
                "frames = {:?}\nframes_span_mm = [2.0, 5]",
                frames()
            ));
            // The session's own span is elsewhere and does not move the frames.
            let ctx = OpenContext {
                out_dir: out.path(),
                span_nm: Some((0, 1_000_000)),
                confirmed_drivers: None,
            };
            let rig = open("simulator", &settings, &ctx).expect("opens");
            let source = rig.frames.as_ref().expect("a frame source");
            source.start().unwrap();
            for (at_nm, index) in [(2_000_000, 0), (5_000_000, 7), (3_000_000, 2)] {
                rig.axis.move_to(at_nm).unwrap();
                rig.trigger.fire().unwrap();
                let frame = source
                    .next_frame(std::time::Duration::from_secs(5))
                    .unwrap();
                let source_bytes = std::fs::read(format!("{}/{index:02}.tif", frames())).unwrap();
                assert_eq!(std::fs::read(frame.path).unwrap(), source_bytes, "{at_nm}");
            }
        }

        #[test]
        fn open_refuses_a_malformed_frames_span_mm_naming_the_key() {
            let out = tempfile::tempdir().unwrap();
            for bad in [
                "\"2,5\"",
                "[2.0]",
                "[2.0, 3.0, 4.0]",
                "[2.0, \"5\"]",
                "[2.0, nan]",
                "[5.0, 2.0]",
                "[3.0, 3.0]",
            ] {
                let settings = table(&format!("frames = {:?}\nframes_span_mm = {bad}", frames()));
                let err = open("simulator", &settings, &context(out.path()))
                    .err()
                    .unwrap_or_else(|| panic!("{bad} is refused"));
                assert!(
                    matches!(&err, OpenError::Settings { key, detail }
                        if key == "frames_span_mm" && !detail.contains("unknown")),
                    "{bad}: {err}"
                );
            }
        }

        #[test]
        fn open_refuses_a_setting_it_does_not_know_and_a_bad_fault() {
            let out = tempfile::tempdir().unwrap();
            for (extra, key) in [("speed = 1", "speed"), ("fault = \"gremlins\"", "fault")] {
                let settings = table(&format!("frames = {:?}\n{extra}", frames()));
                let err = open("simulator", &settings, &context(out.path()))
                    .err()
                    .expect("refused");
                assert!(
                    matches!(&err, OpenError::Settings { key: k, .. } if k == key),
                    "{err}"
                );
            }
        }
    }

    mod parts {
        use std::cell::{Cell, RefCell};
        use std::sync::Arc;
        use std::time::Duration;

        use focusforge_capture::profile::Part;
        use focusforge_capture::sequencer::Rig;
        use focusforge_capture::simulator::{SimulatorConfig, connect};
        use focusforge_capture::{
            AxisCapabilities, CaptureError, ErrorKind, Frame, FrameSource, FrameSourceCapabilities,
            Trigger, TriggerCapabilities,
        };

        use super::*;

        struct FakeTrigger;

        impl Trigger for FakeTrigger {
            fn capabilities(&self) -> TriggerCapabilities {
                TriggerCapabilities::default()
            }
            fn fire(&self) -> Result<(), CaptureError> {
                Ok(())
            }
        }

        struct FakeFrames;

        impl FrameSource for FakeFrames {
            fn capabilities(&self) -> FrameSourceCapabilities {
                FrameSourceCapabilities::default()
            }
            fn start(&self) -> Result<(), CaptureError> {
                Ok(())
            }
            fn stop(&self) -> Result<(), CaptureError> {
                Ok(())
            }
            fn next_frame(&self, _timeout: Duration) -> Result<Frame, CaptureError> {
                Err(CaptureError::new(ErrorKind::NoFrameArrived, "nothing"))
            }
        }

        /// Opens a fake session per call, refusing a `bad` setting; keeps what it made.
        #[derive(Default)]
        struct Opener {
            calls: Cell<usize>,
            made: RefCell<Vec<PartDevices>>,
        }

        impl Opener {
            fn open(
                &self,
                _id: &str,
                settings: &toml::Table,
                _ctx: &OpenContext,
            ) -> Result<PartDevices, OpenError> {
                self.calls.set(self.calls.get() + 1);
                if settings.contains_key("bad") {
                    return Err(OpenError::Settings {
                        key: "bad".into(),
                        detail: "refused".into(),
                    });
                }
                let session: PartDevices = (Some(Arc::new(FakeTrigger)), Arc::new(FakeFrames));
                self.made.borrow_mut().push(session.clone());
                Ok(session)
            }
        }

        fn part(id: &str, settings: &str) -> Part {
            Part {
                backend: id.into(),
                settings: toml::from_str(settings).unwrap(),
            }
        }

        /// A simulator rail with a second axis.
        fn rail(out: &Path) -> Rig {
            let frames =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames");
            let mut config = SimulatorConfig::new(frames, out.to_path_buf());
            config.second_axis = Some(AxisCapabilities::default());
            let rig = connect(config).expect("the fixture frames open");
            Rig {
                axis: rig.axis(),
                second_axis: rig.second_axis(),
                trigger: rig.trigger(),
                frames: Some(rig.frame_source()),
            }
        }

        fn attach(
            rig: &Rig,
            trigger: Option<&Part>,
            frames: Option<&Part>,
            opener: &Opener,
        ) -> Result<Rig, OpenError> {
            let out = tempfile::tempdir().unwrap();
            attach_parts_with(
                rig.clone(),
                trigger,
                frames,
                &context(out.path()),
                &|id, s, c| opener.open(id, s, c),
            )
        }

        fn settings_key(result: Result<Rig, OpenError>) -> (String, String) {
            match result.err().expect("refused") {
                OpenError::Settings { key, detail } => (key, detail),
                other => panic!("{other}"),
            }
        }

        #[test]
        fn parts_none_leave_the_rails_own_devices() {
            let out = tempfile::tempdir().unwrap();
            let rail = rail(out.path());
            let opener = Opener::default();
            let rig = attach(&rail, None, None, &opener).unwrap();
            assert!(Arc::ptr_eq(&rig.axis, &rail.axis));
            assert!(Arc::ptr_eq(&rig.trigger, &rail.trigger));
            assert!(Arc::ptr_eq(
                rig.frames.as_ref().unwrap(),
                rail.frames.as_ref().unwrap()
            ));
            assert_eq!(opener.calls.get(), 0);
        }

        #[test]
        fn parts_naming_one_backend_with_equal_settings_open_one_session() {
            let out = tempfile::tempdir().unwrap();
            let rail = rail(out.path());
            let opener = Opener::default();
            let trigger = part("cam", "port = \"usb\"");
            let frames = part("cam", "port = \"usb\"");
            let rig = attach(&rail, Some(&trigger), Some(&frames), &opener).unwrap();
            assert_eq!(opener.calls.get(), 1);
            let made = opener.made.borrow();
            assert!(Arc::ptr_eq(&rig.trigger, made[0].0.as_ref().unwrap()));
            assert!(Arc::ptr_eq(rig.frames.as_ref().unwrap(), &made[0].1));
            assert!(Arc::ptr_eq(&rig.axis, &rail.axis));
            assert!(Arc::ptr_eq(
                rig.second_axis.as_ref().unwrap(),
                rail.second_axis.as_ref().unwrap()
            ));
        }

        #[test]
        fn parts_frames_only_keeps_the_rails_trigger() {
            let out = tempfile::tempdir().unwrap();
            let rail = rail(out.path());
            let opener = Opener::default();
            let rig = attach(&rail, None, Some(&part("cam", "")), &opener).unwrap();
            assert!(Arc::ptr_eq(&rig.trigger, &rail.trigger));
            assert!(Arc::ptr_eq(
                rig.frames.as_ref().unwrap(),
                &opener.made.borrow()[0].1
            ));
            assert!(Arc::ptr_eq(&rig.axis, &rail.axis));
        }

        #[cfg(feature = "folder")]
        #[test]
        fn folder_part_describes_and_checks_its_settings_attach_refuses_trigger() {
            let out = tempfile::tempdir().unwrap();
            let rail = rail(out.path());
            let opener = Opener::default();
            let (key, detail) = settings_key(attach(
                &rail,
                Some(&part("folder", "dir = \"/x\"")),
                None,
                &opener,
            ));
            assert_eq!(key, "trigger");
            assert!(detail.contains("frames only"), "{detail}");
            assert_eq!(opener.calls.get(), 0);
        }

        #[test]
        fn parts_trigger_only_keeps_the_rails_frames() {
            let out = tempfile::tempdir().unwrap();
            let rail = rail(out.path());
            let opener = Opener::default();
            let rig = attach(&rail, Some(&part("cam", "")), None, &opener).unwrap();
            assert!(Arc::ptr_eq(
                &rig.trigger,
                opener.made.borrow()[0].0.as_ref().unwrap()
            ));
            assert!(Arc::ptr_eq(
                rig.frames.as_ref().unwrap(),
                rail.frames.as_ref().unwrap()
            ));
        }

        #[test]
        fn parts_naming_one_backend_with_different_settings_are_refused() {
            let out = tempfile::tempdir().unwrap();
            let rail = rail(out.path());
            let opener = Opener::default();
            let trigger = part("cam", "port = \"usb:1\"");
            let frames = part("cam", "port = \"usb:2\"");
            let (key, detail) = settings_key(attach(&rail, Some(&trigger), Some(&frames), &opener));
            assert_eq!(key, "frames");
            assert!(detail.contains("trigger"), "{detail}");
        }

        #[test]
        fn parts_name_the_field_of_a_bad_setting() {
            let out = tempfile::tempdir().unwrap();
            let rail = rail(out.path());
            let bad = part("cam", "bad = 1");
            let good = part("other", "");
            let opener = Opener::default();
            let (key, detail) = settings_key(attach(&rail, Some(&bad), Some(&good), &opener));
            assert_eq!(key, "trigger.bad");
            assert_eq!(detail, "refused");
            let (key, _) = settings_key(attach(&rail, Some(&good), Some(&bad), &opener));
            assert_eq!(key, "frames.bad");
            let (key, _) = settings_key(attach(&rail, Some(&bad), Some(&bad), &opener));
            assert_eq!(key, "trigger.bad");
        }

        #[test]
        fn parts_refuse_an_id_no_build_has() {
            let out = tempfile::tempdir().unwrap();
            let rail = rail(out.path());
            for (trigger, frames) in [
                (Some(part("nonesuch", "")), None),
                (None, Some(part("nonesuch", ""))),
                (
                    Some(part("nonesuch", "port = \"usb\"")),
                    Some(part("nonesuch", "")),
                ),
            ] {
                let err = attach_parts(
                    rail.clone(),
                    trigger.as_ref(),
                    frames.as_ref(),
                    &context(out.path()),
                )
                .err()
                .expect("no build has the id");
                match &err {
                    OpenError::NotAvailable { id, compiled } => {
                        assert_eq!(id, "nonesuch");
                        assert_eq!(compiled.as_slice(), compiled_parts());
                    }
                    other => panic!("{other}"),
                }
            }
        }

        #[cfg(feature = "simulator")]
        #[test]
        fn parts_refuse_a_rail_backend() {
            let out = tempfile::tempdir().unwrap();
            let rail = rail(out.path());
            let opener = Opener::default();
            let (key, detail) =
                settings_key(attach(&rail, Some(&part("simulator", "")), None, &opener));
            assert_eq!(key, "trigger");
            assert!(detail.contains("rail backend"), "{detail}");
            let (key, _) = settings_key(attach(&rail, None, Some(&part("simulator", "")), &opener));
            assert_eq!(key, "frames");
            assert_eq!(opener.calls.get(), 0);
        }
    }
}

#[cfg(test)]
mod settings_description {
    use std::collections::BTreeSet;

    #[cfg(any(feature = "ccapi", feature = "folder"))]
    use focusforge_core::params::ParamValue;
    use focusforge_core::params::{ParamDesc, ParamKind};

    use super::*;

    /// Keys of a kind that the parser accepts but no row describes.
    const UNDESCRIBED: [&str; 6] = [
        "args",
        "description",
        "driver",
        "frames_span_mm",
        "defocus_after",
        "turntable_degrees",
    ];

    /// Every compiled kind with the `current` tables that select its branches.
    fn kinds() -> Vec<(&'static str, Vec<&'static str>)> {
        vec![
            #[cfg(feature = "simulator")]
            ("simulator", vec![""]),
            #[cfg(feature = "wemacro")]
            (
                "wemacro",
                vec!["transport = \"usb\"", "transport = \"bluetooth\""],
            ),
            #[cfg(feature = "grbl")]
            ("grbl", vec![""]),
            #[cfg(feature = "process")]
            ("process", vec![""]),
            #[cfg(feature = "ccapi")]
            ("ccapi", vec!["https = true", "https = false"]),
            #[cfg(feature = "folder")]
            ("folder", vec![""]),
        ]
    }

    fn table(text: &str) -> toml::Table {
        text.parse().expect("test settings parse")
    }

    fn rows(kind: &KindSettings) -> Vec<&ParamDesc> {
        [&kind.shared, &kind.settings, &kind.trigger]
            .into_iter()
            .flatten()
            .collect()
    }

    /// A file that is never run, standing for the folder, port, host and
    /// driver a required key names.
    fn filler(dir: &tempfile::TempDir) -> String {
        let path = dir.path().join("driver");
        std::fs::write(&path, b"not a program").unwrap();
        path.display().to_string()
    }

    fn known_keys(id: &str) -> (String, BTreeSet<String>) {
        let probe = table("nonesuch = 1");
        let Err(OpenError::Settings { key, detail }) = check_settings(id, &probe) else {
            panic!("{id}: an unknown key is refused");
        };
        let list = detail
            .strip_prefix("unknown setting; known: ")
            .unwrap_or_else(|| panic!("{id}: {detail}"));
        (key, list.split(", ").map(str::to_string).collect())
    }

    #[test]
    fn described_defaults_with_the_required_keys_filled_pass_check_settings() {
        let dir = tempfile::tempdir().unwrap();
        let filler = filler(&dir);
        for (id, currents) in kinds() {
            for current in currents {
                let kind = describe(id, &table(current)).expect("a compiled kind");
                assert!(!kind.name.is_empty(), "{id}");
                assert!(kind.problem.is_none(), "{id}");
                check_settings(id, &rows::defaults(&kind, &filler))
                    .unwrap_or_else(|e| panic!("{id} ({current}): {e}"));
            }
        }
    }

    #[test]
    fn every_key_the_parser_names_is_described() {
        for (id, currents) in kinds() {
            let described: BTreeSet<String> = currents
                .iter()
                .flat_map(|current| {
                    let kind = describe(id, &table(current)).unwrap();
                    rows(&kind)
                        .into_iter()
                        .map(|r| r.id.clone())
                        .collect::<Vec<_>>()
                })
                .collect();
            let (_, known) = known_keys(id);
            for key in &known {
                assert!(
                    described.contains(key) || UNDESCRIBED.contains(&key.as_str()),
                    "{id}: `{key}` is not described"
                );
            }
            for key in &described {
                assert!(
                    known.contains(key),
                    "{id}: `{key}` is described but unknown"
                );
            }
        }
    }

    #[test]
    fn a_key_left_undescribed_is_no_row_of_any_kind() {
        for (id, currents) in kinds() {
            for current in currents {
                let kind = describe(id, &table(current)).unwrap();
                for row in rows(&kind) {
                    assert!(
                        !UNDESCRIBED.contains(&row.id.as_str()),
                        "{id}: `{}` is described",
                        row.id
                    );
                }
            }
        }
    }

    /// The kind `id` describes with `current`.
    fn described(id: &str, current: &str) -> KindSettings {
        describe(id, &table(current)).expect("a compiled kind")
    }

    #[test]
    fn each_kind_has_a_readable_name() {
        let names: [(&str, &str); _] = [
            #[cfg(feature = "simulator")]
            ("simulator", "Simulator"),
            #[cfg(feature = "wemacro")]
            ("wemacro", "WeMacro"),
            #[cfg(feature = "grbl")]
            ("grbl", "GRBL"),
            #[cfg(feature = "process")]
            ("process", "External driver"),
            #[cfg(feature = "ccapi")]
            ("ccapi", "Canon CCAPI"),
            #[cfg(feature = "folder")]
            ("folder", "Camera upload folder"),
        ];
        for (id, name) in names {
            assert_eq!(described(id, "").name, name, "{id}");
        }
    }

    #[cfg(feature = "folder")]
    #[test]
    fn folder_part_describes_and_checks_its_settings() {
        let kind = described("folder", "");
        let defaults: Vec<(&str, ParamValue)> = rows(&kind)
            .iter()
            .map(|r| (r.id.as_str(), r.default.clone()))
            .collect();
        assert_eq!(
            defaults,
            [
                ("dir", ParamValue::Text(String::new())),
                ("match_by_time", ParamValue::Bool(true)),
                ("clock_offset_s", ParamValue::Float(0.0)),
                ("tolerance_s", ParamValue::Float(1.5)),
                ("poll_s", ParamValue::Float(0.1)),
                ("settle_s", ParamValue::Float(10.0)),
            ]
        );
        assert!(matches!(
            rows(&kind)[0].kind,
            ParamKind::Folder { required: true }
        ));

        // Switched off, the rows that only time matching uses are not offered.
        let off = described("folder", "match_by_time = false");
        let ids: Vec<&str> = rows(&off).iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["dir", "match_by_time", "poll_s", "settle_s"]);
        check_settings("folder", &table("dir = \"/x\"\nmatch_by_time = false")).unwrap();
        assert!(matches!(
            check_settings("folder", &table("dir = \"/x\"\nmatch_by_time = \"no\"")),
            Err(OpenError::Settings { key, .. }) if key == "match_by_time"
        ));

        // A missing folder and a bad tolerance are refused by key, with no file system read.
        let key = |settings: &str| match check_settings("folder", &table(settings)) {
            Err(OpenError::Settings { key, .. }) => key,
            other => panic!("{settings}: {other:?}"),
        };
        assert_eq!(key("tolerance_s = 1.0"), "dir");
        for tolerance in ["0", "0.0", "-1"] {
            assert_eq!(
                key(&format!(
                    "dir = \"/nonexistent\"\ntolerance_s = {tolerance}"
                )),
                "tolerance_s"
            );
        }
        assert_eq!(
            key("dir = \"/x\"\nclock_offset_s = \"soon\""),
            "clock_offset_s"
        );
        for offset in ["-3600.5", "-800000000.0", "400000000"] {
            check_settings(
                "folder",
                &table(&format!(
                    "dir = \"/nonexistent\"\nclock_offset_s = {offset}"
                )),
            )
            .unwrap_or_else(|e| panic!("{offset}: {e}"));
        }
        let offset_row = rows(&kind)
            .into_iter()
            .find(|r| r.id == "clock_offset_s")
            .unwrap();
        let ParamKind::Float { min, max, .. } = offset_row.kind else {
            panic!("the offset is a number row");
        };
        assert!(
            min <= -8.0e8 && max >= 8.0e8,
            "an unset camera clock fits: {min}..{max}"
        );

        assert!(compiled_parts().contains(&"folder"));
        assert!(!serves_as_trigger("folder"));
        let out = tempfile::tempdir().unwrap();
        let frames_only = Part {
            backend: "folder".into(),
            settings: table("dir = \"/x\""),
        };
        let OpenError::Settings { key, detail } = check_part("trigger", &frames_only).unwrap_err()
        else {
            panic!("a frames-only part named as the trigger is a settings error");
        };
        assert_eq!(key, "trigger");
        assert!(detail.contains("frames only"), "{detail}");
        check_part("frames", &frames_only).expect("frames accepts it");
        drop(out);
    }

    #[test]
    fn the_rows_not_marked_advanced_are_the_ones_the_boards_draw() {
        let core: [(&str, &str, Vec<&str>); _] = [
            #[cfg(feature = "simulator")]
            ("simulator", "", vec!["frames"]),
            #[cfg(feature = "wemacro")]
            (
                "wemacro",
                "transport = \"usb\"",
                vec!["transport", "port", "pulses_per_mm", "speed_mm_s"],
            ),
            #[cfg(feature = "wemacro")]
            (
                "wemacro",
                "transport = \"bluetooth\"",
                vec!["transport", "device", "pulses_per_mm", "speed_mm_s"],
            ),
            #[cfg(feature = "grbl")]
            (
                "grbl",
                "",
                vec!["port", "baud", "axis", "trigger_output", "pulse_ms"],
            ),
            #[cfg(feature = "process")]
            ("process", "", vec!["command"]),
            #[cfg(feature = "ccapi")]
            (
                "ccapi",
                "https = true",
                vec!["host", "https", "port", "fire_timeout_s"],
            ),
            #[cfg(feature = "ccapi")]
            (
                "ccapi",
                "https = false",
                vec!["host", "https", "port", "fire_timeout_s"],
            ),
        ];
        for (id, current, expected) in core {
            let kind = described(id, current);
            let ids: BTreeSet<_> = rows(&kind)
                .into_iter()
                .filter(|r| !r.advanced)
                .map(|r| r.id.as_str())
                .collect();
            assert_eq!(ids, expected.into_iter().collect(), "{id} ({current})");
        }
    }

    #[test]
    fn only_the_rows_naming_a_folder_are_folder_rows() {
        let mut folders = BTreeSet::new();
        for (id, currents) in kinds() {
            for current in currents {
                let kind = described(id, current);
                for row in rows(&kind) {
                    if matches!(row.kind, ParamKind::Folder { .. }) {
                        folders.insert((id, row.id.clone()));
                    }
                }
            }
        }
        let expected: BTreeSet<_> = [
            #[cfg(feature = "simulator")]
            ("simulator", "frames".to_string()),
            #[cfg(feature = "process")]
            ("process", "working_dir".to_string()),
            #[cfg(feature = "folder")]
            ("folder", "dir".to_string()),
        ]
        .into_iter()
        .collect();
        assert_eq!(folders, expected);
    }

    #[test]
    fn only_the_wemacro_and_grbl_ports_are_device_rows() {
        let mut devices = BTreeSet::new();
        for (id, currents) in kinds() {
            for current in currents {
                let kind = described(id, current);
                for row in rows(&kind) {
                    if let ParamKind::Device { auto } = row.kind {
                        devices.insert((id, row.id.clone(), auto));
                    }
                }
            }
        }
        let expected: BTreeSet<_> = [
            #[cfg(feature = "wemacro")]
            ("wemacro", "port".to_string(), true),
            #[cfg(feature = "wemacro")]
            ("wemacro", "device".to_string(), true),
            #[cfg(feature = "grbl")]
            ("grbl", "port".to_string(), false),
        ]
        .into_iter()
        .collect();
        assert_eq!(devices, expected);
    }

    #[test]
    fn an_unknown_key_gets_the_parsers_own_text_under_that_key() {
        for (id, _) in kinds() {
            let (key, known) = known_keys(id);
            assert_eq!(key, "nonesuch", "{id}");
            assert!(known.len() > 1, "{id}");
        }
    }

    #[test]
    fn a_missing_or_empty_required_key_is_refused_naming_it() {
        let dir = tempfile::tempdir().unwrap();
        let filler = filler(&dir);
        for (id, currents) in kinds() {
            for current in currents {
                let kind = describe(id, &table(current)).unwrap();
                let required: Vec<_> = rows(&kind)
                    .into_iter()
                    .filter(|r| r.kind.is_required_text())
                    .map(|r| r.id.clone())
                    .collect();
                assert!(!required.is_empty() || id == "wemacro", "{id}");
                for key in required {
                    let mut missing = rows::defaults(&kind, &filler);
                    missing.remove(&key);
                    let mut empty = missing.clone();
                    empty.insert(key.clone(), "".into());
                    for (what, settings) in [("missing", missing), ("empty", empty)] {
                        match check_settings(id, &settings) {
                            Err(OpenError::Settings { key: named, .. }) => {
                                assert_eq!(named, key, "{id} {what}");
                            }
                            other => panic!("{id} {key} {what}: {other:?}"),
                        }
                    }
                }
            }
        }
    }

    #[cfg(feature = "ccapi")]
    #[test]
    fn ccapi_port_follows_https_and_the_certificate_needs_it() {
        let port = |current: &str| {
            let kind = describe("ccapi", &table(current)).unwrap();
            let port = kind.settings.iter().find(|r| r.id == "port").unwrap();
            let certificate = kind.settings.iter().any(|r| r.id == "certificate");
            (port.default.clone(), certificate)
        };
        assert_eq!(port("https = true"), (ParamValue::Int(443), true));
        assert_eq!(port("https = false"), (ParamValue::Int(8080), false));
        assert_eq!(port(""), (ParamValue::Int(443), true));
    }

    #[cfg(feature = "wemacro")]
    #[test]
    fn wemacro_lists_port_with_usb_and_device_with_bluetooth() {
        let ids = |current: &str| -> Vec<String> {
            let kind = describe("wemacro", &table(current)).unwrap();
            rows(&kind).into_iter().map(|r| r.id.clone()).collect()
        };
        let usb = ids("transport = \"usb\"");
        assert!(usb.contains(&"port".to_string()) && !usb.contains(&"device".to_string()));
        let bluetooth = ids("transport = \"bluetooth\"");
        assert!(
            bluetooth.contains(&"device".to_string()) && !bluetooth.contains(&"port".to_string())
        );
    }

    #[test]
    fn a_unit_trails_the_label_as_a_parenthesis() {
        for (id, currents) in kinds() {
            for current in currents {
                let kind = describe(id, &table(current)).unwrap();
                for row in rows(&kind) {
                    for (suffix, unit) in [("_mm_s", "mm/s"), ("_ms", "ms"), ("_s", "s")] {
                        if row.id.ends_with(suffix) {
                            let ending = format!(" ({unit})");
                            assert!(
                                row.label.ends_with(&ending),
                                "{id}.{}: {}",
                                row.id,
                                row.label
                            );
                            break;
                        }
                    }
                }
            }
        }
    }

    #[cfg(feature = "simulator")]
    #[test]
    fn check_settings_never_opens_a_device() {
        let dir = tempfile::tempdir().unwrap();
        let settings = table(&format!(
            "frames = {:?}\nfault = \"device-not-found\"",
            dir.path().display().to_string()
        ));
        check_settings("simulator", &settings).expect("the fault shows only when opening");
    }

    #[test]
    fn listing_devices_refuses_an_unknown_kind_and_a_key_that_names_no_device() {
        let stop = std::sync::atomic::AtomicBool::new(false);
        assert!(matches!(
            list_devices("nonesuch", "port", &stop),
            Err(OpenError::NotAvailable { id, .. }) if id == "nonesuch"
        ));
        for (id, _) in kinds() {
            match list_devices(id, "nonesuch", &stop) {
                Err(OpenError::Settings { key, .. }) => assert_eq!(key, "nonesuch", "{id}"),
                other => panic!("{id}: {other:?}"),
            }
        }
    }

    #[test]
    fn an_id_that_is_not_compiled_is_not_available() {
        assert!(describe("nonesuch", &toml::Table::new()).is_none());
        assert!(matches!(
            check_settings("nonesuch", &toml::Table::new()),
            Err(OpenError::NotAvailable { id, .. }) if id == "nonesuch"
        ));
    }
}
