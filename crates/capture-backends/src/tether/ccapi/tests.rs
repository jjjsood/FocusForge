// SPDX-License-Identifier: GPL-3.0-only

use std::cell::{Cell, RefCell};
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use focusforge_capture::profile::Part;
use focusforge_capture::sequencer::{
    Event, Rig, RunControl, SequenceError, Settings, positions, run,
};
use focusforge_capture::setup::Outcome;
use focusforge_capture::simulator::{SimulatorConfig, connect as connect_rail};
use focusforge_capture::{
    CaptureError, ErrorKind, FrameSource, FrameSourceCapabilities, Trigger, TriggerCapabilities,
};
use serde_json::json;
use tempfile::TempDir;

use super::scripted::{
    CAMERA_A_CERT, CAMERA_A_KEY, CAMERA_B_CERT, CAMERA_B_KEY, Controller, SHUTTER,
};
use super::tls::Fingerprint;
use super::{CcapiCamera, CcapiConfig, connect, parse_settings, self_timer, shutter_time};
use crate::{OpenContext, OpenError, PartDevices, attach_parts_with};

const MM: i64 = 1_000_000;
const SEEDED_POLL: &str = "/ccapi/ver110/event/polling";

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn table(text: &str) -> toml::Table {
    toml::from_str(text).expect("test settings are valid TOML")
}

fn http_settings(ctl: &Controller) -> toml::Table {
    table(&format!(
        "host = \"127.0.0.1\"\nhttps = false\nport = {}",
        ctl.port
    ))
}

/// The settings of `ctl` with a reconnect window short enough for a test.
fn config(ctl: &Controller) -> CcapiConfig {
    short_window(parse_settings(&http_settings(ctl)).expect("valid settings"))
}

fn short_window(mut config: CcapiConfig) -> CcapiConfig {
    config.reconnect = ms(300);
    config
}

/// A started session over `ctl` landing in `dir`.
fn started(ctl: &Controller, dir: &Path) -> (Arc<dyn Trigger>, Arc<dyn FrameSource>) {
    let (trigger, frames) = connect(&config(ctl), dir).expect("the camera connects");
    frames.start().expect("the session starts");
    (trigger.expect("CCAPI serves a trigger"), frames)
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

/// The connect error of `result`, checked to be `NotConnected`.
fn connect_error(result: Result<PartDevices, OpenError>) -> String {
    match result.err().expect("the connection is refused") {
        OpenError::Device(e) => {
            assert_eq!(e.kind, ErrorKind::NotConnected, "{e}");
            assert_eq!(Outcome::from_connect_error(e.kind), Outcome::DeviceNotFound);
            e.to_string()
        }
        other => panic!("{other}"),
    }
}

/// The only writes are the shutter `POST` and the poll reset `DELETE`; no
/// request asks for a byte range or carries `continue`.
fn only_known_writes(ctl: &Controller) {
    for r in ctl.requests() {
        let path = r.target.split('?').next().unwrap_or_default();
        let known = match r.method.as_str() {
            "GET" => true,
            "POST" => path == SHUTTER,
            "DELETE" => path.ends_with("/event/polling"),
            _ => false,
        };
        assert!(known, "{} {}", r.method, r.target);
        assert!(!r.range, "a Range request: {}", r.target);
        assert!(!r.target.contains("continue"), "{}", r.target);
    }
}

#[test]
fn contract_http_fired_frames_arrive_once_in_order_and_whole() {
    for ctl in [Controller::http(), Controller::http_named("DSC_", "nef")] {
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
        assert_eq!(ctl.count("POST", SHUTTER), 3);
        only_known_writes(&ctl);
    }
}

#[test]
fn contract_a_download_slower_than_the_poll_is_delivered_whole() {
    let ctl = Controller::http_named("A7R_", "ARW");
    ctl.set(|c| c.download_delay = ms(700));
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    let early = frames.next_frame(ms(300)).unwrap_err();
    assert_eq!(early.kind, ErrorKind::NoFrameArrived, "{early}");
    let name = ctl.raw_name(1);
    assert_eq!(names(dir.path()), [format!("{name}.partial")]);
    let frame = frames.next_frame(secs(3)).unwrap();
    assert_eq!(fs::read(&frame.path).unwrap(), ctl.bytes(&name));
    assert_eq!(names(dir.path()), [name]);
}

#[test]
fn contract_a_cable_fired_frame_is_delivered() {
    let ctl = Controller::http();
    let dir = TempDir::new().unwrap();
    let (_trigger, frames) = started(&ctl, dir.path());
    ctl.cable_shots(1);
    let frame = frames.next_frame(secs(2)).unwrap();
    assert_eq!(fs::read(&frame.path).unwrap(), ctl.bytes(&ctl.raw_name(1)));
    assert_eq!(ctl.count("POST", SHUTTER), 0);
}

#[test]
fn contract_only_the_raw_of_a_raw_jpeg_pair_is_delivered() {
    let ctl = Controller::http();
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
fn contract_one_poll_listing_several_contents_delivers_each_once() {
    let ctl = Controller::http();
    let dir = TempDir::new().unwrap();
    let (_trigger, frames) = started(&ctl, dir.path());
    ctl.cable_shots(3);
    for n in 1..=3 {
        let frame = frames.next_frame(secs(2)).unwrap();
        assert_eq!(frame.path, dir.path().join(ctl.raw_name(n)));
        assert_eq!(fs::read(&frame.path).unwrap(), ctl.bytes(&ctl.raw_name(n)));
    }
    let extra = frames.next_frame(ms(150)).unwrap_err();
    assert_eq!(extra.kind, ErrorKind::NoFrameArrived, "{extra}");
}

#[test]
fn contract_stop_wakes_a_blocked_next_frame() {
    let ctl = Controller::http();
    let dir = TempDir::new().unwrap();
    let (_trigger, frames) = started(&ctl, dir.path());
    let waiting = {
        let frames = Arc::clone(&frames);
        thread::spawn(move || frames.next_frame(secs(10)))
    };
    thread::sleep(ms(100));
    frames.stop().unwrap();
    let (kind, text) = kind_of(waiting.join().unwrap());
    assert_eq!(kind, ErrorKind::Stopped, "{text}");
}

#[test]
fn contract_next_frame_before_start_is_stopped() {
    let ctl = Controller::http();
    let dir = TempDir::new().unwrap();
    let (_trigger, frames) = connect(&config(&ctl), dir.path()).unwrap();
    let (kind, text) = kind_of(frames.next_frame(ms(50)));
    assert_eq!(kind, ErrorKind::Stopped, "{text}");
}

#[test]
fn contract_an_empty_wait_is_no_frame_arrived() {
    let ctl = Controller::http();
    let dir = TempDir::new().unwrap();
    let (_trigger, frames) = started(&ctl, dir.path());
    let (kind, text) = kind_of(frames.next_frame(ms(150)));
    assert_eq!(kind, ErrorKind::NoFrameArrived, "{text}");
}

#[test]
fn contract_a_name_already_in_the_folder_lands_with_a_suffix() {
    let ctl = Controller::http();
    let dir = TempDir::new().unwrap();
    let name = ctl.raw_name(1);
    let (stem, ext) = name.rsplit_once('.').expect("a file name has an extension");
    let mine = dir.path().join(&name);
    fs::write(&mine, b"my own file").unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    let first = frames.next_frame(secs(2)).unwrap();
    assert_eq!(first.path, dir.path().join(format!("{stem}-2.{ext}")));
    assert_eq!(fs::read(&mine).unwrap(), b"my own file");
    assert_eq!(fs::read(&first.path).unwrap(), ctl.bytes(&name));
    // A second camera body numbering from 1 again lands as -3.
    let again = Controller::http();
    let (trigger, frames) = started(&again, dir.path());
    trigger.fire().unwrap();
    let second = frames.next_frame(secs(2)).unwrap();
    assert_eq!(second.path, dir.path().join(format!("{stem}-3.{ext}")));
}

/// A simulated rail whose capabilities differ from the camera's.
fn rail(dir: &Path) -> Rig {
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
    let rig = connect_rail(c).expect("the simulated rail connects");
    Rig {
        axis: rig.axis(),
        second_axis: rig.second_axis(),
        trigger: rig.trigger(),
        frames: Some(rig.frame_source()),
    }
}

fn part(ctl: &Controller) -> Part {
    Part {
        backend: "ccapi".to_string(),
        settings: http_settings(ctl),
    }
}

fn context(out: &Path) -> OpenContext<'_> {
    OpenContext {
        out_dir: out,
        span_nm: None,
        confirmed_drivers: None,
    }
}

/// Opens CCAPI sessions with a short reconnect window, counting each opening.
fn opener(
    opened: &Cell<usize>,
) -> impl Fn(&str, &toml::Table, &OpenContext) -> Result<PartDevices, OpenError> + '_ {
    move |id, settings, ctx| {
        opened.set(opened.get() + 1);
        assert_eq!(id, "ccapi");
        connect(&short_window(parse_settings(settings)?), ctx.out_dir)
    }
}

#[test]
fn compose_equal_parts_open_one_session_serving_both() {
    let dir = TempDir::new().unwrap();
    let shots = dir.path().join("shots");
    let ctl = Controller::http();
    let opened = Cell::new(0);
    let part = part(&ctl);
    let rig = attach_parts_with(
        rail(dir.path()),
        Some(&part),
        Some(&part),
        &context(&shots),
        &opener(&opened),
    )
    .unwrap();
    assert_eq!(opened.get(), 1);
    let frames = rig.frames.as_ref().expect("a frame source");
    frames.start().unwrap();
    rig.trigger.fire().unwrap();
    let frame = frames.next_frame(secs(2)).unwrap();
    assert!(frame.path.starts_with(&shots), "{}", frame.path.display());
    assert_eq!(ctl.count("POST", SHUTTER), 1);
}

#[test]
fn compose_a_frames_part_alone_keeps_the_rails_trigger() {
    let dir = TempDir::new().unwrap();
    let rail = rail(dir.path());
    let ctl = Controller::http();
    let opened = Cell::new(0);
    let rig = attach_parts_with(
        rail.clone(),
        None,
        Some(&part(&ctl)),
        &context(&dir.path().join("shots")),
        &opener(&opened),
    )
    .unwrap();
    assert!(Arc::ptr_eq(&rig.trigger, &rail.trigger));
    let frames = rig.frames.as_ref().unwrap();
    frames.start().unwrap();
    for n in 1..=2 {
        rig.trigger.fire().unwrap();
        ctl.cable_shots(1);
        let frame = frames.next_frame(secs(2)).unwrap();
        assert!(frame.path.ends_with(ctl.raw_name(n)));
    }
    assert_eq!(ctl.count("POST", SHUTTER), 0);
}

#[test]
fn compose_names_the_field_of_a_bad_setting() {
    let dir = TempDir::new().unwrap();
    let ctl = Controller::http();
    let opened = Cell::new(0);
    let refused = |trigger: Option<&Part>, frames: Option<&Part>| {
        let err = attach_parts_with(
            rail(dir.path()),
            trigger,
            frames,
            &context(&dir.path().join("shots")),
            &opener(&opened),
        )
        .err()
        .expect("the setting is refused");
        match err {
            OpenError::Settings { key, detail } => (key, detail),
            other => panic!("{other}"),
        }
    };
    let mut late = part(&ctl);
    late.settings.insert("fire_timeout_s".into(), 0.into());
    assert_eq!(
        refused(Some(&late), None),
        (
            "trigger.fire_timeout_s".to_string(),
            "expected a finite number of seconds above zero".to_string()
        )
    );
    let portless = Part {
        backend: "ccapi".to_string(),
        settings: table("host = \"cam\"\nhttps = false\nport = 0"),
    };
    assert_eq!(
        refused(None, Some(&portless)),
        (
            "frames.port".to_string(),
            "expected a whole number from 1 to 65535".to_string()
        )
    );
}

#[test]
fn capabilities_with_a_frames_part_only_are_the_rails_for_the_trigger() {
    let dir = TempDir::new().unwrap();
    let rail = rail(dir.path());
    let ctl = Controller::http();
    let opened = Cell::new(0);
    let rig = attach_parts_with(
        rail.clone(),
        None,
        Some(&part(&ctl)),
        &context(&dir.path().join("shots")),
        &opener(&opened),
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
    ctl.cable_shots(1);
    let frame = frames.next_frame(secs(2)).unwrap();
    assert!(frame.path.ends_with(ctl.raw_name(1)));
    assert_eq!(ctl.count("POST", SHUTTER), 0);
}

#[test]
fn capabilities_come_from_the_query() {
    let dir = TempDir::new().unwrap();
    let rail = rail(dir.path());
    let ctl = Controller::http();
    let opened = Cell::new(0);
    let part = part(&ctl);
    let rig = attach_parts_with(
        rail.clone(),
        Some(&part),
        Some(&part),
        &context(&dir.path().join("shots")),
        &opener(&opened),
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

const NOTHING: &str = "nothing answers at";
const NOT_A_CAMERA: &str = "enable Camera Control API";
const LOGIN: &str = "turn user authentication off";
const BUSY: &str = "camera is busy";
const TIMEOUT: &str = "did not take the shot within";
const GONE: &str = "went away";
const CHANGED: &str = "certificate changed";
const UNTRUSTED: &str = "not trusted yet";
const HANDSHAKE: &str = "TLS handshake";
const ALL: [&str; 9] = [
    NOTHING,
    NOT_A_CAMERA,
    LOGIN,
    BUSY,
    TIMEOUT,
    GONE,
    CHANGED,
    UNTRUSTED,
    HANDSHAKE,
];

fn assert_own_phrase(rows: &[(String, &str)]) {
    for (text, own) in rows {
        for phrase in ALL {
            assert_eq!(
                text.contains(phrase),
                phrase == *own,
                "{phrase:?} in {text:?}"
            );
        }
    }
}

fn nothing_listening() -> String {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let settings = table(&format!(
        "host = \"127.0.0.1\"\nhttps = false\nport = {port}"
    ));
    let dir = TempDir::new().unwrap();
    let config = short_window(parse_settings(&settings).unwrap());
    connect_error(connect(&config, dir.path()))
}

fn not_a_camera() -> String {
    let ctl = Controller::http();
    ctl.set(|c| c.not_a_camera = true);
    let dir = TempDir::new().unwrap();
    connect_error(connect(&config(&ctl), dir.path()))
}

fn login() -> String {
    let ctl = Controller::http();
    ctl.set(|c| c.login_required = true);
    let dir = TempDir::new().unwrap();
    connect_error(connect(&config(&ctl), dir.path()))
}

fn busy() -> String {
    let ctl = Controller::http();
    ctl.set(|c| c.busy_fire = Some(1));
    let dir = TempDir::new().unwrap();
    let (trigger, _frames) = started(&ctl, dir.path());
    let (kind, text) = kind_of(trigger.fire());
    assert_eq!(kind, ErrorKind::TriggerFailed, "{text}");
    assert_eq!(Outcome::from_error(kind), Outcome::TriggerFailed);
    trigger.fire().expect("a busy camera is not a lost one");
    text
}

fn slow_fire() -> String {
    let ctl = Controller::http();
    ctl.set(|c| c.fire_delay = ms(500));
    let dir = TempDir::new().unwrap();
    let settings = table(&format!(
        "host = \"127.0.0.1\"\nhttps = false\nport = {}\nfire_timeout_s = 0.2",
        ctl.port
    ));
    let (trigger, frames) = connect(
        &short_window(parse_settings(&settings).unwrap()),
        dir.path(),
    )
    .unwrap();
    frames.start().unwrap();
    let (kind, text) = kind_of(trigger.as_ref().unwrap().fire());
    assert_eq!(kind, ErrorKind::Timeout, "{text}");
    assert_eq!(Outcome::from_error(kind), Outcome::DeviceNotResponding);
    text
}

fn lost_between_fire_and_download() -> String {
    let ctl = Controller::http();
    ctl.set(|c| c.drop_mid_download = true);
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    let (kind, text) = kind_of(frames.next_frame(secs(5)));
    assert_eq!(kind, ErrorKind::NotConnected, "{text}");
    assert_eq!(Outcome::from_error(kind), Outcome::DeviceNotResponding);
    let (again, _) = kind_of(frames.next_frame(ms(50)));
    assert_eq!(again, ErrorKind::NotConnected, "the loss is sticky");
    assert_eq!(kind_of(trigger.fire()).0, ErrorKind::NotConnected);
    assert!(names(dir.path()).is_empty(), "{:?}", names(dir.path()));
    text
}

#[test]
fn errors_each_boundary_row_has_a_phrase_no_other_row_shares() {
    assert_own_phrase(&[
        (nothing_listening(), NOTHING),
        (not_a_camera(), NOT_A_CAMERA),
        (login(), LOGIN),
        (busy(), BUSY),
        (slow_fire(), TIMEOUT),
        (lost_between_fire_and_download(), GONE),
    ]);
}

#[test]
fn errors_settings_are_checked_by_key() {
    let config = parse_settings(&table("host = \"cam.local\"")).unwrap();
    assert_eq!(
        config,
        CcapiConfig {
            host: "cam.local".to_string(),
            https: true,
            port: 443,
            certificate: None,
            fire_timeout: secs(10),
            reconnect: secs(20),
        }
    );
    let config = parse_settings(&table(
        "host = \"10.0.0.2\"\nhttps = false\nfire_timeout_s = 0.25",
    ))
    .unwrap();
    assert_eq!((config.https, config.port), (false, 8080));
    assert_eq!(config.fire_timeout, ms(250));
    let pin = Fingerprint::of(CAMERA_A_CERT).to_string();
    for (text, key) in [
        ("", "host"),
        ("host = 5", "host"),
        ("colour = 1", "colour"),
        ("port = \"80\"", "port"),
        ("port = 0", "port"),
        ("port = 70000", "port"),
        ("https = \"yes\"", "https"),
        ("fire_timeout_s = \"fast\"", "fire_timeout_s"),
        ("fire_timeout_s = 0", "fire_timeout_s"),
        ("fire_timeout_s = -1", "fire_timeout_s"),
        ("certificate = \"sha256:12ab\"", "certificate"),
        ("certificate = \"7e6cf3d9\"", "certificate"),
        (
            &format!("https = false\ncertificate = \"{pin}\""),
            "certificate",
        ),
    ] {
        let text = if key == "host" {
            text.to_string()
        } else {
            format!("host = \"cam\"\n{text}")
        };
        match parse_settings(&table(&text)) {
            Err(OpenError::Settings { key: named, .. }) => assert_eq!(named, key, "{text}"),
            other => panic!("{text}: {other:?}"),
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
    let rail = rail(dir.path());
    let targets = positions(0, 4 * MM, MM).unwrap();
    assert_eq!(targets.len(), 5);
    let logged: RefCell<Vec<(usize, Option<String>)>> = RefCell::new(Vec::new());
    let on = |event: Event| {
        if let Event::Shot { record, .. } = event {
            logged.borrow_mut().push((record.index, record.frame));
        }
    };

    let ctl = Controller::http();
    ctl.set(|c| c.drop_at_fire = Some(3));
    let opened = Cell::new(0);
    let part = part(&ctl);
    let rig = attach_parts_with(
        rail.clone(),
        Some(&part),
        Some(&part),
        &context(&shots),
        &opener(&opened),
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
        matches!(&err, SequenceError::Device { source, .. } if source.kind == ErrorKind::NotConnected),
        "{err}"
    );
    assert_eq!(logged.borrow().len(), 2);
    drop(rig);

    // A fresh camera numbers its files from 1 again.
    let fresh = Controller::http();
    let part = self::part(&fresh);
    let rig = attach_parts_with(
        rail,
        Some(&part),
        Some(&part),
        &context(&shots),
        &opener(&opened),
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
}

fn https_config(ctl: &Controller, certificate: Option<&str>) -> CcapiConfig {
    let mut text = format!("host = \"127.0.0.1\"\nport = {}", ctl.port);
    if let Some(pin) = certificate {
        text.push_str(&format!("\ncertificate = \"{pin}\""));
    }
    short_window(parse_settings(&table(&text)).expect("valid settings"))
}

/// `sha256:` and the hex digits of `fingerprint`, upper case, in `:`-separated
/// pairs.
fn spelled_out(fingerprint: &str) -> String {
    let hex = fingerprint.strip_prefix("sha256:").unwrap().to_uppercase();
    let pairs: Vec<&str> = (0..hex.len()).step_by(2).map(|i| &hex[i..i + 2]).collect();
    format!("SHA256:{}", pairs.join(":"))
}

#[test]
fn tls_the_fingerprint_is_the_certificates_sha256() {
    assert_eq!(
        Fingerprint::of(CAMERA_A_CERT).to_string(),
        "sha256:7e6cf3d922043b746aaea4f233dc67ee53f61afb04ac5d9b96a78c8d8875af46"
    );
}

#[test]
fn tls_a_pinned_camera_delivers_a_fired_frame_in_either_spelling() {
    let pin = Fingerprint::of(CAMERA_A_CERT).to_string();
    for certificate in [pin.clone(), spelled_out(&pin)] {
        let ctl = Controller::https(CAMERA_A_CERT, CAMERA_A_KEY);
        let dir = TempDir::new().unwrap();
        let (trigger, frames) =
            connect(&https_config(&ctl, Some(&certificate)), dir.path()).unwrap();
        frames.start().unwrap();
        trigger.as_ref().unwrap().fire().unwrap();
        let frame = frames.next_frame(secs(2)).unwrap();
        assert_eq!(fs::read(&frame.path).unwrap(), ctl.bytes(&ctl.raw_name(1)));
    }
}

fn changed() -> String {
    let ctl = Controller::https(CAMERA_B_CERT, CAMERA_B_KEY);
    let pin = Fingerprint::of(CAMERA_A_CERT).to_string();
    let dir = TempDir::new().unwrap();
    let text = connect_error(connect(&https_config(&ctl, Some(&pin)), dir.path()));
    assert!(text.contains(&pin), "{text}");
    assert!(
        text.contains(&Fingerprint::of(CAMERA_B_CERT).to_string()),
        "{text}"
    );
    assert!(ctl.requests().is_empty(), "{:?}", ctl.requests());
    text
}

fn untrusted() -> String {
    let ctl = Controller::https(CAMERA_A_CERT, CAMERA_A_KEY);
    let dir = TempDir::new().unwrap();
    let text = connect_error(connect(&https_config(&ctl, None), dir.path()));
    assert!(
        text.contains(&Fingerprint::of(CAMERA_A_CERT).to_string()),
        "{text}"
    );
    assert!(text.contains("`certificate`"), "{text}");
    assert!(ctl.requests().is_empty(), "{:?}", ctl.requests());
    text
}

fn signed_with_another_key() -> String {
    let ctl = Controller::https(CAMERA_A_CERT, CAMERA_B_KEY);
    let pin = Fingerprint::of(CAMERA_A_CERT).to_string();
    let dir = TempDir::new().unwrap();
    let text = connect_error(connect(&https_config(&ctl, Some(&pin)), dir.path()));
    assert!(ctl.requests().is_empty(), "{:?}", ctl.requests());
    text
}

#[test]
fn tls_each_refusal_has_a_phrase_no_boundary_row_shares() {
    assert_own_phrase(&[
        (changed(), CHANGED),
        (untrusted(), UNTRUSTED),
        (signed_with_another_key(), HANDSHAKE),
    ]);
}

fn polls(ctl: &Controller) -> Vec<String> {
    ctl.requests()
        .into_iter()
        .filter(|r| r.method == "GET" && r.target.contains("/event/polling"))
        .map(|r| r.target)
        .collect()
}

#[test]
fn versions_the_seeded_map_is_used_without_an_api_list() {
    let ctl = Controller::http();
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    frames.next_frame(secs(2)).unwrap();
    assert_eq!(ctl.count("GET", "/ccapi/ver100/deviceinformation"), 1);
    assert_eq!(ctl.count("POST", SHUTTER), 1);
    let polls = polls(&ctl);
    assert!(!polls.is_empty());
    for target in polls {
        assert_eq!(target, format!("{SEEDED_POLL}?timeout=immediately"));
    }
    only_known_writes(&ctl);
}

#[test]
fn versions_an_advertised_polling_version_is_used() {
    let ctl = Controller::http();
    let base = format!("http://127.0.0.1:{}", ctl.port);
    ctl.set(|c| {
        c.polling_version = "ver120".to_string();
        c.api_list = Some(json!({
            "ver100": [
                {"path": format!("{base}/ccapi/ver100/deviceinformation"), "get": true},
                {"path": format!("{base}/ccapi/ver100/event/polling"), "get": true},
                {"path": format!("{base}{SHUTTER}"), "post": true}
            ],
            "ver120": [{"url": "/ccapi/ver120/event/polling", "get": true}]
        }));
    });
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    frames.next_frame(secs(2)).unwrap();
    let polls = polls(&ctl);
    assert!(!polls.is_empty());
    for target in polls {
        assert!(
            target.starts_with("/ccapi/ver120/event/polling"),
            "{target}"
        );
    }
}

#[test]
fn versions_a_content_path_is_fetched_verbatim() {
    let ctl = Controller::http();
    ctl.set(|c| c.folder = "/ccapi/ver140/contents/card2/DCIM/105_1128".to_string());
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    let frame = frames.next_frame(secs(2)).unwrap();
    assert_eq!(fs::read(&frame.path).unwrap(), ctl.bytes(&ctl.raw_name(1)));
    assert_eq!(ctl.count("GET", &ctl.path(&ctl.raw_name(1))), 1);
}

#[test]
fn poll_reset_already_started_sends_one_delete_then_frames_arrive() {
    let ctl = Controller::http();
    ctl.set(|c| c.already_started = 1);
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    assert_eq!(ctl.count("DELETE", SEEDED_POLL), 1);
    trigger.fire().unwrap();
    frames.next_frame(secs(2)).unwrap();
    assert_eq!(ctl.count("DELETE", SEEDED_POLL), 1);
    only_known_writes(&ctl);
}

#[test]
fn poll_reset_a_held_session_is_named_after_one_delete() {
    let ctl = Controller::http();
    ctl.set(|c| c.already_started = 5);
    let dir = TempDir::new().unwrap();
    let text = connect_error(connect(&config(&ctl), dir.path()));
    assert!(
        text.contains("another client holds the camera's event session"),
        "{text}"
    );
    assert_eq!(ctl.count("DELETE", SEEDED_POLL), 1);
}

#[test]
fn poll_reset_a_session_held_mid_run_is_named_after_one_delete() {
    let ctl = Controller::http();
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    frames.next_frame(secs(2)).unwrap();
    ctl.set(|c| c.already_started = usize::MAX);
    let (kind, text) = kind_of(frames.next_frame(secs(2)));
    assert_eq!(kind, ErrorKind::NotConnected, "{text}");
    assert!(
        text.contains("another client holds the camera's event session"),
        "{text}"
    );
    let (kind, text) = kind_of(trigger.fire());
    assert_eq!(kind, ErrorKind::NotConnected, "sticky: {text}");
    assert_eq!(ctl.count("DELETE", SEEDED_POLL), 1);
}

#[test]
fn poll_reset_a_second_held_episode_after_frames_is_reset_again() {
    let ctl = Controller::http();
    ctl.set(|c| c.already_started = 1);
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    frames.next_frame(secs(2)).unwrap();
    ctl.set(|c| c.already_started = 1);
    for n in 2..=3 {
        trigger.fire().unwrap();
        let frame = frames.next_frame(secs(2)).unwrap();
        assert_eq!(fs::read(&frame.path).unwrap(), ctl.bytes(&ctl.raw_name(n)));
    }
    assert_eq!(ctl.count("DELETE", SEEDED_POLL), 2);
    only_known_writes(&ctl);
}

#[test]
fn poll_reset_a_short_drop_loses_no_later_frame() {
    let ctl = Controller::http();
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    frames.next_frame(secs(2)).unwrap();
    ctl.offline_for(ms(150));
    thread::sleep(ms(400));
    for n in 2..=3 {
        trigger.fire().unwrap();
        let frame = frames.next_frame(secs(2)).unwrap();
        assert_eq!(fs::read(&frame.path).unwrap(), ctl.bytes(&ctl.raw_name(n)));
    }
    only_known_writes(&ctl);
}

#[test]
fn download_a_body_cut_short_once_is_fetched_again_whole() {
    let ctl = Controller::http();
    ctl.set(|c| c.cut_short = 1);
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    let frame = frames.next_frame(secs(2)).unwrap();
    let name = ctl.raw_name(1);
    assert_eq!(fs::read(&frame.path).unwrap(), ctl.bytes(&name));
    assert_eq!(ctl.count("GET", &ctl.path(&name)), 2);
    assert_eq!(names(dir.path()), [name]);
    only_known_writes(&ctl);
}

#[test]
fn download_a_size_that_never_matches_is_not_delivered() {
    let ctl = Controller::http();
    ctl.set(|c| c.info_size_error = 7);
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    let (kind, text) = kind_of(frames.next_frame(ms(1500)));
    assert_eq!(kind, ErrorKind::NoFrameArrived, "{text}");
    let name = ctl.raw_name(1);
    let expected = ctl.bytes(&name).len() + 7;
    assert!(text.contains(&name), "{text}");
    assert!(text.contains(&format!("{expected} bytes")), "{text}");
    assert!(names(dir.path()).is_empty(), "{:?}", names(dir.path()));
    only_known_writes(&ctl);
}

#[test]
fn download_files_of_one_byte_and_over_a_mebibyte_arrive_whole() {
    for size in [1, 1_100_000] {
        let ctl = Controller::http();
        ctl.set(|c| c.file_size = Some(size));
        let dir = TempDir::new().unwrap();
        let (trigger, frames) = started(&ctl, dir.path());
        trigger.fire().unwrap();
        let frame = frames.next_frame(secs(5)).unwrap();
        let bytes = fs::read(&frame.path).unwrap();
        assert_eq!(bytes.len(), size);
        assert_eq!(bytes, ctl.bytes(&ctl.raw_name(1)));
    }
}

#[test]
fn exposure_fire_waits_out_the_shutter_time() {
    let ctl = Controller::http();
    ctl.set(|c| {
        c.tv = "0\"8".to_string();
        c.drive = "single".to_string();
    });
    let dir = TempDir::new().unwrap();
    let (trigger, _frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    let returned = Instant::now();
    assert!(returned >= ctl.fire_answered() + ms(800));
}

#[test]
fn exposure_the_camera_reports_shutter_time_plus_self_timer() {
    let ctl = Controller::http();
    ctl.set(|c| c.tv = "1/250".to_string());
    let camera = CcapiCamera::connect(&config(&ctl)).unwrap();
    assert_eq!(camera.exposure_time(), Duration::from_secs_f64(1.0 / 250.0));
    let ctl = Controller::http();
    ctl.set(|c| {
        c.tv = "0\"5".to_string();
        c.drive = "self_2sec".to_string();
    });
    let camera = CcapiCamera::connect(&config(&ctl)).unwrap();
    assert_eq!(camera.exposure_time(), ms(2500));
}

#[test]
fn exposure_a_tv_change_between_fires_is_honoured() {
    let ctl = Controller::http();
    ctl.set(|c| c.tv = "1/250".to_string());
    let dir = TempDir::new().unwrap();
    let (trigger, frames) = started(&ctl, dir.path());
    trigger.fire().unwrap();
    frames.next_frame(secs(2)).unwrap();
    ctl.set_tv("0\"6");
    thread::sleep(ms(300));
    trigger.fire().unwrap();
    assert!(Instant::now() >= ctl.fire_answered() + ms(600));
}

#[test]
fn exposure_tv_and_drive_parse() {
    for (tv, seconds) in [
        ("15\"", 15.0),
        ("3\"2", 3.2),
        ("0\"5", 0.5),
        ("1/8000", 1.0 / 8000.0),
        ("1/250", 1.0 / 250.0),
        ("bulb", 0.0),
        ("", 0.0),
        ("1/0", 0.0),
    ] {
        assert_eq!(shutter_time(tv), Duration::from_secs_f64(seconds), "{tv}");
    }
    for (drive, delay) in [
        ("self_2sec", secs(2)),
        ("self_10sec", secs(10)),
        ("self_continuous", secs(10)),
        ("single", Duration::ZERO),
        ("highspeed", Duration::ZERO),
    ] {
        assert_eq!(self_timer(drive), delay, "{drive}");
    }
}
