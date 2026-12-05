// SPDX-License-Identifier: GPL-3.0-or-later

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use focusforge_capture::profile::Part;
use focusforge_capture::sequencer::{
    Event, Rig, RunControl, SequenceError, Settings, positions, run,
};
use focusforge_capture::setup::Outcome;
use focusforge_capture::simulator::{SimulatorConfig, connect};
use focusforge_capture::{
    AxisCapabilities, AxisUnit, CaptureError, ErrorKind, FrameSource, FrameSourceCapabilities,
    Trigger, TriggerCapabilities,
};
use tempfile::TempDir;

use super::scripted::Controller;
use super::{CameraFault, Config, bad, seconds, session};
use crate::{OpenContext, OpenError, PartDevices, attach_parts_with};

const MM: i64 = 1_000_000;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn config() -> Config {
    Config {
        fire_timeout: secs(2),
    }
}

/// The session settings a scripted part accepts: `fire_timeout_s` only.
fn parse_settings(settings: &toml::Table) -> Result<Config, OpenError> {
    let mut parsed = config();
    for (key, value) in settings {
        match key.as_str() {
            "fire_timeout_s" => parsed.fire_timeout = seconds(key, value)?,
            _ => return Err(bad(key, "unknown setting; known: fire_timeout_s")),
        }
    }
    Ok(parsed)
}

fn table(text: &str) -> toml::Table {
    toml::from_str(text).expect("test settings are valid TOML")
}

/// A started session over `ctl` landing in `dir`.
fn started(ctl: &Controller, dir: &Path) -> (Arc<dyn Trigger>, Arc<dyn FrameSource>) {
    let (trigger, frames) = session(ctl.camera(), &config(), dir);
    frames.start().expect("the session starts");
    (trigger, frames)
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("the folder exists")
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn kind_of(result: Result<impl std::fmt::Debug, CaptureError>) -> (ErrorKind, String) {
    let err = result.expect_err("the call fails");
    (err.kind, err.to_string())
}

#[test]
fn contract_usb_fired_frames_arrive_once_in_order_and_whole() {
    for ctl in [Controller::canon(), Controller::named("DSC_", "nef")] {
        let dir = TempDir::new().unwrap();
        let (trigger, frames) = started(&ctl, dir.path());
        for _ in 0..3 {
            trigger.fire().unwrap();
        }
        for n in 1..=3 {
            let frame = frames.next_frame(secs(2)).unwrap();
            let name = ctl.raw_name(n);
            assert_eq!(frame.path, dir.path().join(&name));
            assert_eq!(fs::read(&frame.path).unwrap(), ctl.bytes(&name), "{name}");
            assert_eq!(frame.captured_at, None);
        }
        let extra = frames.next_frame(ms(150)).unwrap_err();
        assert_eq!(extra.kind, ErrorKind::NoFrameArrived, "{extra}");
        let expected: Vec<String> = (1..=3).map(|n| ctl.raw_name(n)).collect();
        assert_eq!(names(dir.path()), expected);
        assert_eq!(ctl.usb_fires(), 3);
    }
}

#[test]
fn contract_a_download_slower_than_the_event_slice_is_delivered_whole() {
    let ctl = Controller::named("A7R_", "ARW");
    ctl.set(|c| c.download_delay = ms(400));
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    let early = frames.next_frame(ms(150)).unwrap_err();
    assert_eq!(early.kind, ErrorKind::NoFrameArrived, "{early}");
    let name = ctl.raw_name(1);
    assert_eq!(names(dir.path()), [format!("{name}.partial")]);
    let frame = frames.next_frame(secs(3)).unwrap();
    assert_eq!(fs::read(&frame.path).unwrap(), ctl.bytes(&name));
    assert_eq!(names(dir.path()), [name]);
}

#[test]
fn contract_a_cable_fired_frame_is_delivered() {
    let ctl = Controller::canon();
    let dir = TempDir::new().unwrap();
    let (_trigger, frames) = started(&ctl, dir.path());
    ctl.cable_shot();
    let frame = frames.next_frame(secs(2)).unwrap();
    assert_eq!(fs::read(&frame.path).unwrap(), ctl.bytes(&ctl.raw_name(1)));
    assert_eq!(ctl.usb_fires(), 0);
}

#[test]
fn contract_only_the_raw_of_a_raw_jpeg_pair_is_delivered() {
    let ctl = Controller::canon();
    ctl.set(|c| c.jpeg_ext = Some("JPG".to_string()));
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    trigger.fire().unwrap();
    for n in 1..=2 {
        let frame = frames.next_frame(secs(2)).unwrap();
        assert_eq!(frame.path, dir.path().join(ctl.raw_name(n)));
    }
    let extra = frames.next_frame(ms(150)).unwrap_err();
    assert_eq!(extra.kind, ErrorKind::NoFrameArrived, "{extra}");
    assert_eq!(names(dir.path()), [ctl.raw_name(1), ctl.raw_name(2)]);
}

#[test]
fn contract_stop_wakes_a_blocked_next_frame() {
    let ctl = Controller::canon();
    let dir = TempDir::new().unwrap();
    let (_trigger, frames) = started(&ctl, dir.path());
    let waiter = {
        let frames = frames.clone();
        thread::spawn(move || {
            let began = Instant::now();
            (frames.next_frame(secs(10)), began.elapsed())
        })
    };
    thread::sleep(ms(60));
    frames.stop().unwrap();
    let (result, waited) = waiter.join().unwrap();
    assert_eq!(result.unwrap_err().kind, ErrorKind::Stopped);
    assert!(waited < secs(3), "{waited:?}");
    assert_eq!(
        frames.next_frame(ms(50)).unwrap_err().kind,
        ErrorKind::Stopped
    );
}

#[test]
fn contract_next_frame_before_start_is_stopped() {
    let ctl = Controller::canon();
    let dir = TempDir::new().unwrap();
    let (_trigger, frames) = session(ctl.camera(), &config(), dir.path());
    assert_eq!(
        frames.next_frame(ms(50)).unwrap_err().kind,
        ErrorKind::Stopped
    );
}

#[test]
fn contract_an_empty_wait_is_no_frame_arrived() {
    let ctl = Controller::canon();
    let dir = TempDir::new().unwrap();
    let (_trigger, frames) = started(&ctl, dir.path());
    let began = Instant::now();
    let err = frames.next_frame(ms(120)).unwrap_err();
    assert_eq!(err.kind, ErrorKind::NoFrameArrived, "{err}");
    assert!(began.elapsed() >= ms(100));
}

#[test]
fn contract_a_name_already_in_the_folder_lands_with_a_suffix() {
    let ctl = Controller::canon();
    let dir = TempDir::new().unwrap();
    let mine = dir.path().join("IMG_0001.CR3");
    fs::write(&mine, b"my own file").unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    let first = frames.next_frame(secs(2)).unwrap();
    assert_eq!(first.path, dir.path().join("IMG_0001-2.CR3"));
    assert_eq!(fs::read(&mine).unwrap(), b"my own file");
    assert_eq!(fs::read(&first.path).unwrap(), ctl.bytes("IMG_0001.CR3"));
    // A second camera body numbering from 1 again lands as -3.
    let again = Controller::canon();
    let (trigger, frames) = started(&again, dir.path());
    trigger.fire().unwrap();
    let second = frames.next_frame(secs(2)).unwrap();
    assert_eq!(second.path, dir.path().join("IMG_0001-3.CR3"));
}

/// A simulated rail whose capabilities differ from the camera's.
fn rail(dir: &Path, turntable: bool) -> Rig {
    let frames = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames");
    let mut c = SimulatorConfig::new(frames, dir.join("rail"));
    c.axis.travel_nm = Some((-10 * MM, 100 * MM));
    c.axis.min_step_nm = Some(1_000);
    c.trigger = TriggerCapabilities {
        min_interval: Some(ms(40)),
        exposure_end_known: true,
    };
    c.frame_source = FrameSourceCapabilities {
        reports_capture_time: true,
        can_request_capture: false,
    };
    if turntable {
        c.second_axis = Some(AxisCapabilities {
            unit: AxisUnit::Named("degrees".to_string()),
            travel_nm: Some((0, 360)),
            ..AxisCapabilities::default()
        });
    }
    let rig = connect(c).expect("the simulated rail connects");
    Rig {
        axis: rig.axis(),
        second_axis: rig.second_axis(),
        trigger: rig.trigger(),
        frames: Some(rig.frame_source()),
    }
}

fn part(text: &str) -> Part {
    Part {
        backend: "ccapi".to_string(),
        settings: table(text),
    }
}

fn context(out: &Path) -> OpenContext<'_> {
    OpenContext {
        out_dir: out,
        span_nm: None,
        confirmed_drivers: None,
    }
}

/// Opens scripted sessions over `ctl`, counting each opening.
fn opener<'a>(
    ctl: &'a Controller,
    opened: &'a Cell<usize>,
) -> impl Fn(&str, &toml::Table, &OpenContext) -> Result<PartDevices, OpenError> + 'a {
    move |id, settings, ctx| {
        opened.set(opened.get() + 1);
        assert_eq!(id, "ccapi");
        let config = parse_settings(settings)?;
        let (trigger, frames) = session(ctl.camera(), &config, ctx.out_dir);
        Ok((Some(trigger), frames))
    }
}

#[test]
fn compose_equal_parts_open_one_session_serving_both() {
    let dir = TempDir::new().unwrap();
    let shots = dir.path().join("shots");
    let ctl = Controller::canon();
    let opened = Cell::new(0);
    let part = part("fire_timeout_s = 3");
    let rig = attach_parts_with(
        rail(dir.path(), false),
        Some(&part),
        Some(&part),
        &context(&shots),
        &opener(&ctl, &opened),
    )
    .unwrap();
    assert_eq!(opened.get(), 1);
    let frames = rig.frames.as_ref().expect("a frame source");
    frames.start().unwrap();
    rig.trigger.fire().unwrap();
    let frame = frames.next_frame(secs(2)).unwrap();
    assert!(frame.path.starts_with(&shots), "{}", frame.path.display());
    assert_eq!(ctl.usb_fires(), 1);
}

#[test]
fn compose_keeps_the_rails_axes() {
    let dir = TempDir::new().unwrap();
    let rail = rail(dir.path(), true);
    let ctl = Controller::canon();
    let opened = Cell::new(0);
    let part = part("");
    let rig = attach_parts_with(
        rail.clone(),
        Some(&part),
        Some(&part),
        &context(&dir.path().join("shots")),
        &opener(&ctl, &opened),
    )
    .unwrap();
    assert!(Arc::ptr_eq(&rig.axis, &rail.axis));
    let second = rig.second_axis.as_ref().expect("the turntable stays");
    assert!(Arc::ptr_eq(second, rail.second_axis.as_ref().unwrap()));
    assert_eq!(
        second.capabilities().unit,
        AxisUnit::Named("degrees".into())
    );
    assert!(!Arc::ptr_eq(&rig.trigger, &rail.trigger));
}

#[test]
fn compose_a_frames_part_alone_keeps_the_rails_trigger() {
    let dir = TempDir::new().unwrap();
    let rail = rail(dir.path(), false);
    let ctl = Controller::canon();
    let opened = Cell::new(0);
    let rig = attach_parts_with(
        rail.clone(),
        None,
        Some(&part("")),
        &context(&dir.path().join("shots")),
        &opener(&ctl, &opened),
    )
    .unwrap();
    assert!(Arc::ptr_eq(&rig.trigger, &rail.trigger));
    assert!(!Arc::ptr_eq(
        rig.frames.as_ref().unwrap(),
        rail.frames.as_ref().unwrap()
    ));
}

#[test]
fn compose_names_the_field_of_a_bad_setting() {
    let dir = TempDir::new().unwrap();
    let ctl = Controller::canon();
    let opened = Cell::new(0);
    let attach = |trigger: Option<&Part>, frames: Option<&Part>| {
        attach_parts_with(
            rail(dir.path(), false),
            trigger,
            frames,
            &context(&dir.path().join("shots")),
            &opener(&ctl, &opened),
        )
        .err()
        .expect("the setting is refused")
    };
    let err = attach(Some(&part("fire_timeout_s = 0")), None);
    assert!(
        matches!(&err, OpenError::Settings { key, .. } if key == "trigger.fire_timeout_s"),
        "{err}"
    );
    let err = attach(None, Some(&part("port = 5")));
    assert!(
        matches!(&err, OpenError::Settings { key, .. } if key == "frames.port"),
        "{err}"
    );
}

#[test]
fn capabilities_come_from_the_query() {
    let dir = TempDir::new().unwrap();
    let rail = rail(dir.path(), false);
    let ctl = Controller::canon();
    let opened = Cell::new(0);
    let part = part("");
    let rig = attach_parts_with(
        rail.clone(),
        Some(&part),
        Some(&part),
        &context(&dir.path().join("shots")),
        &opener(&ctl, &opened),
    )
    .unwrap();
    assert_eq!(rig.axis.capabilities(), rail.axis.capabilities());
    assert_eq!(
        rig.trigger.capabilities(),
        TriggerCapabilities {
            min_interval: None,
            exposure_end_known: false
        }
    );
    assert_eq!(
        rig.frames.as_ref().unwrap().capabilities(),
        FrameSourceCapabilities {
            reports_capture_time: false,
            can_request_capture: true
        }
    );
}

#[test]
fn capabilities_with_a_frames_part_only_are_the_rails_for_the_trigger() {
    let dir = TempDir::new().unwrap();
    let rail = rail(dir.path(), false);
    let ctl = Controller::canon();
    let opened = Cell::new(0);
    let rig = attach_parts_with(
        rail.clone(),
        None,
        Some(&part("")),
        &context(&dir.path().join("shots")),
        &opener(&ctl, &opened),
    )
    .unwrap();
    assert_eq!(rig.trigger.capabilities(), rail.trigger.capabilities());
    assert!(rig.trigger.capabilities().exposure_end_known);
    let frames = rig.frames.as_ref().unwrap();
    assert_eq!(
        frames.capabilities(),
        FrameSourceCapabilities {
            reports_capture_time: false,
            can_request_capture: true
        }
    );
    // The rail fires; the body's frame arrives through the cable shot it saw.
    frames.start().unwrap();
    rig.trigger.fire().unwrap();
    ctl.cable_shot();
    let frame = frames.next_frame(secs(2)).unwrap();
    assert!(frame.path.ends_with(ctl.raw_name(1)));
    assert_eq!(ctl.usb_fires(), 0);
}

const GONE: &str = "went away";
const TIMEOUT: &str = "did not take the shot within";
const BUSY: &str = "camera is busy";
const ALL: [&str; 3] = [GONE, TIMEOUT, BUSY];

fn gone() -> String {
    let ctl = Controller::canon();
    ctl.set(|c| c.download_fault = Some((1, CameraFault::Gone("usb unplugged".into()))));
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    let (kind, text) = kind_of(frames.next_frame(secs(2)));
    assert_eq!(kind, ErrorKind::NotConnected, "{text}");
    assert_eq!(Outcome::from_error(kind), Outcome::DeviceNotResponding);
    assert!(text.contains("usb unplugged"), "{text}");
    assert_eq!(
        names(dir.path()),
        Vec::<String>::new(),
        "no .partial is left"
    );
    for call in [kind_of(trigger.fire()), kind_of(frames.next_frame(ms(50)))] {
        assert_eq!(call.0, ErrorKind::NotConnected, "sticky: {}", call.1);
    }
    text
}

fn timeout() -> String {
    let ctl = Controller::canon();
    ctl.set(|c| c.fire_delay = ms(500));
    let dir = TempDir::new().unwrap();
    let config = parse_settings(&table("fire_timeout_s = 0.2")).unwrap();
    let (trigger, _frames) = session(ctl.camera(), &config, dir.path());
    let began = Instant::now();
    let (kind, text) = kind_of(trigger.fire());
    let waited = began.elapsed();
    assert_eq!(kind, ErrorKind::Timeout, "{text}");
    assert_eq!(Outcome::from_error(kind), Outcome::DeviceNotResponding);
    assert!(waited >= ms(200) && waited < ms(450), "{waited:?}");
    text
}

fn busy() -> String {
    let ctl = Controller::canon();
    ctl.set(|c| c.trigger_fault = Some((1, CameraFault::Busy("PTP device".into()))));
    let dir = TempDir::new().unwrap();
    let (trigger, _frames) = started(&ctl, dir.path());
    let (kind, text) = kind_of(trigger.fire());
    assert_eq!(kind, ErrorKind::TriggerFailed, "{text}");
    assert_eq!(Outcome::from_error(kind), Outcome::TriggerFailed);
    trigger.fire().expect("a busy camera is not a lost one");
    text
}

#[test]
fn errors_each_boundary_row_has_a_phrase_no_other_row_shares() {
    let rows = [(gone(), GONE), (timeout(), TIMEOUT), (busy(), BUSY)];
    for (text, own) in rows {
        for phrase in ALL {
            assert_eq!(
                text.contains(phrase),
                phrase == own,
                "{phrase:?} in {text:?}"
            );
        }
    }
}

fn run_settings() -> Settings {
    Settings {
        settle: Duration::ZERO,
        prerun_nm: 0,
        post_shot: Duration::ZERO,
        frame_timeout: secs(2),
    }
}

#[test]
fn sequence_resumes_after_a_disconnect() {
    let dir = TempDir::new().unwrap();
    let shots = dir.path().join("shots");
    let log_dir: PathBuf = dir.path().join("out");
    let rail = rail(dir.path(), false);
    let targets = positions(0, 4 * MM, MM).unwrap();
    assert_eq!(targets.len(), 5);
    let part = part("");
    let logged: RefCell<Vec<(usize, Option<String>)>> = RefCell::new(Vec::new());
    let on = |event: Event| {
        if let Event::Shot { record, .. } = event {
            logged.borrow_mut().push((record.index, record.frame));
        }
    };

    let ctl = Controller::canon();
    ctl.set(|c| c.trigger_fault = Some((3, CameraFault::Gone("usb unplugged".into()))));
    let opened = Cell::new(0);
    let rig = attach_parts_with(
        rail.clone(),
        Some(&part),
        Some(&part),
        &context(&shots),
        &opener(&ctl, &opened),
    )
    .unwrap();
    let err = run(
        &rig,
        &targets,
        &run_settings(),
        &log_dir,
        false,
        &RunControl::for_rig(&rig),
        &on,
    )
    .unwrap_err();
    assert!(
        matches!(&err, SequenceError::Device { .. })
            && err.device_kind() == Some(ErrorKind::NotConnected),
        "{err}"
    );
    assert_eq!(logged.borrow().len(), 2);
    drop(rig);

    // A fresh camera numbers its files from 1 again.
    let fresh = Controller::canon();
    let rig = attach_parts_with(
        rail,
        Some(&part),
        Some(&part),
        &context(&shots),
        &opener(&fresh, &opened),
    )
    .unwrap();
    let summary = run(
        &rig,
        &targets,
        &run_settings(),
        &log_dir,
        true,
        &RunControl::for_rig(&rig),
        &on,
    )
    .unwrap();
    assert_eq!(summary.taken, 3);
    let logged = logged.into_inner();
    let indices: Vec<usize> = logged.iter().map(|(i, _)| *i).collect();
    assert_eq!(indices, [0, 1, 2, 3, 4]);
    let mut frames: Vec<String> = logged.iter().map(|(_, f)| f.clone().unwrap()).collect();
    frames.sort();
    frames.dedup();
    assert_eq!(frames.len(), 5, "{frames:?}");
    assert_eq!(names(&shots), frames);
    let log = fs::read_to_string(&summary.log).unwrap();
    assert_eq!(log.matches("\"record\":\"shot\"").count(), 5, "{log}");
}
