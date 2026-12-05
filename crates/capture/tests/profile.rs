// SPDX-License-Identifier: GPL-3.0-or-later
//! The profile file: format, round trip and refusals.

use std::fs;

use focusforge_capture::profile::{self, Part, Profile, ProfileError};
use focusforge_core::params::{ParamValue, ParamViolation};
use tempfile::TempDir;

fn sample() -> Profile {
    let settings: toml::Table = toml::from_str(
        r#"
        frames = "fixtures/frames"
        baud = 115200
        verbose = true
        [port]
        name = "/dev/ttyUSB0"
        [port.limits]
        lo = 0.5
        "#,
    )
    .unwrap();
    Profile {
        backend: "simulator".into(),
        backend_settings: settings,
        trigger: None,
        frames: None,
        mechanics: [
            ("prerun_mm".to_string(), ParamValue::Float(1.5)),
            ("fine_jog_step_um".to_string(), ParamValue::Float(4.0)),
        ]
        .into(),
    }
}

#[test]
fn profile_round_trip() {
    let dir = TempDir::new().unwrap();
    let profiles = dir.path().join("not-yet/capture-profiles");
    let written = sample();
    let path = profile::save(&profiles, "rail-1", &written).unwrap();
    assert_eq!(path, profiles.join("rail-1.toml"));
    assert_eq!(profile::load(&profiles, "rail-1").unwrap(), written);

    let text = fs::read_to_string(&path).unwrap();
    assert!(
        text.find("backend = ").unwrap() < text.find("[backend-settings]").unwrap(),
        "{text}"
    );

    profile::save(&profiles, "a_b", &written).unwrap();
    assert_eq!(profile::list(&profiles).unwrap(), ["a_b", "rail-1"]);
    profile::remove(&profiles, "a_b").unwrap();
    assert_eq!(profile::list(&profiles).unwrap(), ["rail-1"]);
    assert!(profile::list(&dir.path().join("none")).unwrap().is_empty());
}

#[test]
fn profile_rejects_bad_input() {
    let dir = TempDir::new().unwrap();
    let profiles = dir.path().join("p");

    for name in ["../x", "a/b", "", "x.toml", "sp ace"] {
        assert!(
            matches!(
                profile::load(&profiles, name),
                Err(ProfileError::InvalidName(_))
            ),
            "{name:?}"
        );
        assert!(matches!(
            profile::save(&profiles, name, &sample()),
            Err(ProfileError::InvalidName(_))
        ));
    }
    assert!(!profiles.exists(), "a bad name touches no file");

    profile::save(&profiles, "one", &sample()).unwrap();
    profile::save(&profiles, "two", &sample()).unwrap();
    match profile::load(&profiles, "three") {
        Err(ProfileError::NotFound { name, existing }) => {
            assert_eq!(name, "three");
            assert_eq!(existing, ["one", "two"]);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        profile::remove(&profiles, "three"),
        Err(ProfileError::NotFound { .. })
    ));

    let broken = profiles.join("broken.toml");
    fs::write(&broken, "backend = [").unwrap();
    match profile::load(&profiles, "broken") {
        Err(ProfileError::Parse { path, .. }) => assert_eq!(path, broken),
        other => panic!("{other:?}"),
    }

    fs::write(&broken, "backend = \"simulator\"\nstray = 1\n").unwrap();
    match profile::load(&profiles, "broken") {
        Err(ProfileError::Parse { path, detail }) => {
            assert_eq!(path, broken);
            assert!(detail.contains("stray"), "{detail}");
        }
        other => panic!("{other:?}"),
    }

    fs::write(
        &broken,
        "backend = \"simulator\"\n[mechanics]\nprerun_mm = 99.0\nnope = 1\n",
    )
    .unwrap();
    match profile::load(&profiles, "broken") {
        Err(ProfileError::Mechanics { path, violations }) => {
            assert_eq!(path, broken);
            assert!(
                violations.iter().any(
                    |v| matches!(v, ParamViolation::OutOfRange { id, .. } if id == "prerun_mm")
                )
            );
            assert!(
                violations
                    .iter()
                    .any(|v| matches!(v, ParamViolation::UnknownKey { key, .. } if key == "nope"))
            );
        }
        other => panic!("{other:?}"),
    }

    let mut bad = sample();
    bad.mechanics
        .insert("settle_s".into(), ParamValue::Float(-1.0));
    assert!(matches!(
        profile::save(&profiles, "bad", &bad),
        Err(ProfileError::Mechanics { .. })
    ));
    assert!(!profiles.join("bad.toml").exists());
}

/// The example of the CLI reference: no parts, and already in the form `save` writes.
const PARTS_FREE: &str = r#"backend = "simulator"

[backend-settings]
frames = "fixtures/mantis-512/frames"

[mechanics]
frame_timeout_s = 5.0
prerun_mm = 1.5
"#;

fn part(backend: &str, settings: &str) -> Part {
    Part {
        backend: backend.into(),
        settings: toml::from_str(settings).unwrap(),
    }
}

#[test]
fn set_frames_setting_changes_only_that_key() {
    let dir = TempDir::new().unwrap();
    let mut before = sample();
    before.trigger = Some(part("nonesuch", "port = \"usb:001,004\""));
    before.frames = Some(part("folder", "dir = \"/srv/drop\"\ntolerance_s = 2.5"));
    profile::save(dir.path(), "rig", &before).unwrap();

    let file =
        profile::set_frames_setting(dir.path(), "rig", "clock_offset_s", 3600.412.into()).unwrap();
    assert_eq!(file, profile::path(dir.path(), "rig").unwrap());

    let mut expected = before.clone();
    expected
        .frames
        .as_mut()
        .unwrap()
        .settings
        .insert("clock_offset_s".into(), 3600.412.into());
    assert_eq!(profile::load(dir.path(), "rig").unwrap(), expected);

    // A second write replaces the value and still touches nothing else.
    profile::set_frames_setting(dir.path(), "rig", "clock_offset_s", (-3599.5).into()).unwrap();
    expected
        .frames
        .as_mut()
        .unwrap()
        .settings
        .insert("clock_offset_s".into(), (-3599.5).into());
    assert_eq!(profile::load(dir.path(), "rig").unwrap(), expected);

    profile::save(dir.path(), "plain", &sample()).unwrap();
    let before_text = fs::read_to_string(profile::path(dir.path(), "plain").unwrap()).unwrap();
    let err =
        profile::set_frames_setting(dir.path(), "plain", "clock_offset_s", 1.0.into()).unwrap_err();
    assert!(matches!(err, ProfileError::NoFramesPart { .. }), "{err:?}");
    assert!(err.to_string().contains("no frames part"), "{err}");
    let after_text = fs::read_to_string(profile::path(dir.path(), "plain").unwrap()).unwrap();
    assert_eq!(before_text, after_text);

    let err = profile::set_frames_setting(dir.path(), "missing", "clock_offset_s", 1.0.into())
        .unwrap_err();
    assert!(matches!(err, ProfileError::NotFound { .. }), "{err:?}");
}

#[test]
fn profile_parts_round_trip() {
    let dir = TempDir::new().unwrap();
    let mut written = sample();
    written.trigger = Some(part(
        "nonesuch",
        "port = \"usb:001,004\"\n[limits]\nlo = 0.5",
    ));
    written.frames = Some(part("nonesuch", ""));
    let path = profile::save(dir.path(), "rig", &written).unwrap();
    assert_eq!(profile::load(dir.path(), "rig").unwrap(), written);

    let text = fs::read_to_string(&path).unwrap();
    let backend = text.find("backend = ").unwrap();
    for table in [
        "[backend-settings]",
        "[trigger]",
        "[trigger.settings]",
        "[frames]",
        "[mechanics]",
    ] {
        assert!(backend < text.find(table).unwrap(), "{table}: {text}");
    }
    assert!(!text.contains("[frames.settings]"), "{text}");
}

#[test]
fn profile_without_parts_saves_back_byte_identical() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("plain.toml"), PARTS_FREE).unwrap();
    let loaded = profile::load(dir.path(), "plain").unwrap();
    assert!(loaded.trigger.is_none() && loaded.frames.is_none());
    let out = dir.path().join("out");
    let path = profile::save(&out, "plain", &loaded).unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), PARTS_FREE);

    let path = profile::save(&out, "sample", &sample()).unwrap();
    let text = fs::read_to_string(path).unwrap();
    assert!(
        !text.contains("trigger") && !text.contains("frames."),
        "{text}"
    );
}

#[test]
fn profile_part_refuses_an_unknown_key_and_a_missing_backend() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("p.toml");
    for (text, key) in [
        (
            "backend = \"simulator\"\n[trigger]\nbackend = \"x\"\nstray = 1\n",
            "stray",
        ),
        (
            "backend = \"simulator\"\n[frames]\nbackend = \"x\"\nport = \"usb\"\n",
            "port",
        ),
        (
            "backend = \"simulator\"\n[frames]\n[frames.settings]\nport = \"usb\"\n",
            "backend",
        ),
    ] {
        fs::write(&file, text).unwrap();
        match profile::load(dir.path(), "p") {
            Err(ProfileError::Parse { path, detail }) => {
                assert_eq!(path, file);
                assert!(detail.contains(key), "{key}: {detail}");
            }
            other => panic!("{text}: {other:?}"),
        }
    }
}
