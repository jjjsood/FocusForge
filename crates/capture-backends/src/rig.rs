// SPDX-License-Identifier: GPL-3.0-or-later
//! Opening a rig from a backend, its settings and a profile's parts, and the
//! per-user files that go with it: the saved profiles and the list of
//! confirmed drivers, both under the configuration folder the caller passes.

use std::path::{Path, PathBuf};

use focusforge_capture::profile::Part;
use focusforge_capture::sequencer::Rig;
use focusforge_capture::setup::Outcome;

use crate::{OpenContext, OpenError, attach_parts, open};

/// Connects `backend` with its `settings`, then attaches the `trigger` and
/// `frames` parts a profile names in place of the backend's own.
pub fn open_rig(
    backend: &str,
    settings: &toml::Table,
    trigger: Option<&Part>,
    frames: Option<&Part>,
    ctx: &OpenContext,
) -> Result<Rig, OpenError> {
    let rig = open(backend, settings, ctx)?;
    attach_parts(rig, trigger, frames, ctx)
}

/// The connection test's outcome for a rig that failed to open: a device
/// error maps as while connecting, a backend this build lacks is
/// `backend-not-available`. `None` for a refusal before any device call: a
/// bad setting or an unconfirmed driver.
pub fn connect_outcome(err: &OpenError) -> Option<Outcome> {
    match err {
        OpenError::Settings { .. } | OpenError::UnconfirmedDriver { .. } => None,
        OpenError::Device(device) => Some(Outcome::from_connect_error(device.kind)),
        OpenError::NotAvailable { .. } => Some(Outcome::BackendNotAvailable),
    }
}

/// The folder of saved profiles under `config_dir`.
pub fn profile_dir(config_dir: Option<&Path>) -> Option<PathBuf> {
    config_dir.map(|dir| dir.join("capture-profiles"))
}

/// The list of drivers the user confirmed, under `config_dir`.
pub fn drivers_list(config_dir: Option<&Path>) -> Option<PathBuf> {
    config_dir.map(|dir| dir.join("capture-drivers.toml"))
}

/// Records the driver at `path` with blake3 `hash` on the confirmed-drivers
/// list of `ctx`, so the `process` backend starts it from then on. Without a
/// list, or when the list cannot be written, the error is `NotConnected`.
#[cfg(feature = "process")]
pub fn confirm_driver(ctx: &OpenContext, path: PathBuf, hash: String) -> Result<(), OpenError> {
    use focusforge_capture::{CaptureError, ErrorKind};

    use crate::process::confirm::{ConfirmedDrivers, DriverIdentity};

    let identity = DriverIdentity { path, blake3: hash };
    let recorded = match ctx.confirmed_drivers {
        Some(file) => ConfirmedDrivers::new(file)
            .confirm(&identity)
            .map_err(|err| err.to_string()),
        None => Err("no per-user configuration folder to remember the driver in".to_string()),
    };
    recorded.map_err(|detail| CaptureError::new(ErrorKind::NotConnected, detail).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_dir_and_drivers_list_join_under_the_config_folder() {
        let config = Path::new("/config/focusforge");
        assert_eq!(
            profile_dir(Some(config)),
            Some(config.join("capture-profiles"))
        );
        assert_eq!(
            drivers_list(Some(config)),
            Some(config.join("capture-drivers.toml"))
        );
        assert_eq!(profile_dir(None), None);
        assert_eq!(drivers_list(None), None);
    }

    #[test]
    fn connect_outcome_maps_device_errors_and_missing_backends_and_skips_refusals() {
        use focusforge_capture::setup::Outcome;
        use focusforge_capture::{CaptureError, ErrorKind};

        let device = |kind| OpenError::Device(CaptureError::new(kind, "detail"));
        assert_eq!(
            connect_outcome(&device(ErrorKind::NotConnected)),
            Some(Outcome::DeviceNotFound)
        );
        assert_eq!(
            connect_outcome(&device(ErrorKind::Timeout)),
            Some(Outcome::DeviceNotResponding)
        );
        let missing = OpenError::NotAvailable {
            id: "nonesuch".to_string(),
            compiled: vec![],
        };
        assert_eq!(
            connect_outcome(&missing),
            Some(Outcome::BackendNotAvailable)
        );
        let settings = OpenError::Settings {
            key: "fault".to_string(),
            detail: "unknown".to_string(),
        };
        assert_eq!(connect_outcome(&settings), None);
        let unconfirmed = OpenError::UnconfirmedDriver {
            path: PathBuf::from("driver"),
            hash: "abc".to_string(),
        };
        assert_eq!(connect_outcome(&unconfirmed), None);
    }

    #[cfg(feature = "simulator")]
    fn simulator_settings() -> toml::Table {
        let frames = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames");
        let mut settings = toml::Table::new();
        settings.insert(
            "frames".to_string(),
            toml::Value::String(frames.display().to_string()),
        );
        settings
    }

    #[cfg(feature = "simulator")]
    #[test]
    fn open_rig_without_parts_returns_the_backends_rig() {
        let out = tempfile::tempdir().unwrap();
        let ctx = OpenContext {
            out_dir: out.path(),
            span_nm: None,
            confirmed_drivers: None,
        };
        let rig = open_rig("simulator", &simulator_settings(), None, None, &ctx)
            .expect("the simulator opens");
        assert!(rig.frames.is_some());
        assert!(rig.axis.capabilities().travel_nm.is_some());
    }

    #[cfg(feature = "simulator")]
    #[test]
    fn open_rig_refuses_a_rail_backend_named_as_a_part() {
        let out = tempfile::tempdir().unwrap();
        let ctx = OpenContext {
            out_dir: out.path(),
            span_nm: None,
            confirmed_drivers: None,
        };
        let part = Part {
            backend: "simulator".to_string(),
            settings: toml::Table::new(),
        };
        match open_rig("simulator", &simulator_settings(), Some(&part), None, &ctx) {
            Err(OpenError::Settings { key, detail }) => {
                assert_eq!(key, "trigger");
                assert!(detail.contains("is a rail backend"), "{detail}");
            }
            other => panic!("{:?}", other.map(|_| ())),
        }
    }

    #[cfg(feature = "process")]
    #[test]
    fn confirm_driver_records_the_identity_on_the_list() {
        use crate::process::confirm::{ConfirmedDrivers, DriverIdentity};

        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("capture-drivers.toml");
        let ctx = OpenContext {
            out_dir: dir.path(),
            span_nm: None,
            confirmed_drivers: Some(&list),
        };
        let path = dir.path().join("driver");
        confirm_driver(&ctx, path.clone(), "abc123".to_string()).expect("recorded");
        let identity = DriverIdentity {
            path,
            blake3: "abc123".to_string(),
        };
        assert!(ConfirmedDrivers::new(&list).contains(&identity).unwrap());
    }

    #[cfg(feature = "process")]
    #[test]
    fn confirm_driver_without_a_list_is_a_device_error() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = OpenContext {
            out_dir: dir.path(),
            span_nm: None,
            confirmed_drivers: None,
        };
        match confirm_driver(&ctx, dir.path().join("driver"), "abc".to_string()) {
            Err(OpenError::Device(err)) => {
                assert_eq!(err.kind, focusforge_capture::ErrorKind::NotConnected);
                assert!(
                    err.to_string()
                        .contains("no per-user configuration folder to remember the driver in"),
                    "{err}"
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[cfg(feature = "simulator")]
    #[test]
    fn command_latency_ms_holds_each_fire_at_least_that_long() {
        let out = tempfile::tempdir().unwrap();
        let ctx = OpenContext {
            out_dir: out.path(),
            span_nm: None,
            confirmed_drivers: None,
        };
        let mut settings = simulator_settings();
        settings.insert("command_latency_ms".to_string(), toml::Value::Integer(150));
        let rig = open_rig("simulator", &settings, None, None, &ctx).expect("the simulator opens");
        let started = std::time::Instant::now();
        rig.trigger.fire().expect("the simulator fires");
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(150),
            "{:?}",
            started.elapsed()
        );
    }

    #[cfg(feature = "simulator")]
    #[test]
    fn command_latency_ms_refuses_a_negative_or_non_integer_value_naming_the_key() {
        let out = tempfile::tempdir().unwrap();
        let ctx = OpenContext {
            out_dir: out.path(),
            span_nm: None,
            confirmed_drivers: None,
        };
        for value in [toml::Value::Integer(-1), toml::Value::Float(2.5)] {
            let mut settings = simulator_settings();
            settings.insert("command_latency_ms".to_string(), value.clone());
            match open_rig("simulator", &settings, None, None, &ctx) {
                Err(OpenError::Settings { key, .. }) => assert_eq!(key, "command_latency_ms"),
                other => panic!("{value}: {:?}", other.map(|_| ())),
            }
        }
    }
}
