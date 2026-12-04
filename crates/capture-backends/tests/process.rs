// SPDX-License-Identifier: GPL-3.0-or-later
//! The `process` backend against the reference driver: handshake, a whole
//! sequence, panic stop and every way a driver can fail.
#![cfg(all(feature = "process", feature = "simulator"))]

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use common::{Backend, driver, open_process, sim};
use focusforge_capture::second_axis::{self, Plan};
use focusforge_capture::sequencer::{
    Event, Rig, RunControl, SequenceError, Settings, Start, positions, run,
};
use focusforge_capture::setup::Outcome;
use focusforge_capture::{
    AxisCapabilities, CaptureError, ErrorKind, FrameSourceCapabilities, TriggerCapabilities,
};
use focusforge_capture_backends::process::confirm::{ConfirmedDrivers, DriverIdentity};
use focusforge_capture_backends::{OpenContext, OpenError, open};
use tempfile::TempDir;

const MM: i64 = 1_000_000;
/// A turntable whose travel starts at -90 degrees, not at 0.
const TURNTABLE: &str = "turntable_degrees = [-90, 270]";

fn connect_error(settings: &toml::Table) -> CaptureError {
    let out = TempDir::new().unwrap();
    match open_process(settings, out.path()) {
        Err(OpenError::Device(e)) => e,
        Err(other) => panic!("expected a device error, got: {other}"),
        Ok(_) => panic!("the driver should not connect"),
    }
}

#[test]
fn process_handshake() {
    let out = TempDir::new().unwrap();
    // What the driver announces is what the backend reports, field by field.
    let reference = open("simulator", &sim(""), &common::context(out.path())).unwrap();
    let rig = open_process(&driver(&[], ""), out.path()).unwrap();
    assert_eq!(rig.axis.capabilities(), reference.axis.capabilities());
    assert_eq!(rig.trigger.capabilities(), reference.trigger.capabilities());
    assert_eq!(
        rig.frames.as_ref().unwrap().capabilities(),
        reference.frames.as_ref().unwrap().capabilities()
    );
    drop(rig);

    // A driver that chooses a version the host does not speak is refused,
    // naming both sets.
    let err = connect_error(&driver(&["--offer-version", "3"], ""));
    assert_eq!(err.kind, ErrorKind::Protocol, "{err}");
    assert!(
        err.detail.contains("[1, 2]") && err.detail.contains("[3]"),
        "{err}"
    );

    // No frame source, a partial axis, an unknown field: reported as sent.
    let bare = r#"{"type":"hello","version":1,"name":"bare","later":1,"axis":{"travel_nm":[0,10],"future":true},"trigger":{"min_interval_ms":250}}"#;
    let rig = open_process(&driver(&["--hello-line", bare], ""), out.path()).unwrap();
    assert!(rig.frames.is_none());
    assert_eq!(
        rig.axis.capabilities(),
        AxisCapabilities {
            travel_nm: Some((0, 10)),
            ..AxisCapabilities::default()
        }
    );
    assert_eq!(
        rig.trigger.capabilities(),
        TriggerCapabilities {
            min_interval: Some(Duration::from_millis(250)),
            exposure_end_known: false,
        }
    );
    drop(rig);

    // A frame source announced with a field left out: that field is not reported.
    let partial = r#"{"type":"hello","version":1,"name":"p","axis":{},"trigger":{},"frame_source":{"can_request_capture":true}}"#;
    let rig = open_process(&driver(&["--hello-line", partial], ""), out.path()).unwrap();
    assert_eq!(
        rig.frames.as_ref().unwrap().capabilities(),
        FrameSourceCapabilities {
            reports_capture_time: false,
            can_request_capture: true,
        }
    );
}

fn read_log(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut record: serde_json::Value = serde_json::from_str(line).unwrap();
            record.as_object_mut().unwrap().remove("unix_ms");
            record
        })
        .collect()
}

fn series() -> (Vec<i64>, Settings) {
    let targets = positions(0, 1_250_000, 250_000).unwrap();
    let settings = Settings {
        settle: Duration::from_millis(20),
        prerun_nm: 100_000,
        post_shot: Duration::ZERO,
        frame_timeout: Duration::from_secs(5),
    };
    (targets, settings)
}

/// A run paused after its second shot and resumed, then a run stopped after
/// its third shot and resumed on a fresh connection. Returns both logs
/// without their timestamps and the shots the resume took.
fn sequence(backend: Backend) -> (Vec<serde_json::Value>, Vec<serde_json::Value>, usize) {
    let (targets, settings) = series();
    let simulator = sim("");

    let out = TempDir::new().unwrap();
    let rig = backend.open(&simulator, out.path());
    let control = RunControl::new(rig.axis.clone());
    let (events, seen) = mpsc::channel();
    let paused_log = thread::scope(|scope| {
        let handle = scope.spawn(|| {
            run(
                &rig,
                &targets,
                &settings,
                out.path(),
                false,
                &control,
                |event| {
                    if matches!(event, Event::Shot { done: 2, .. }) {
                        control.pause();
                    }
                    events.send(event).unwrap();
                },
            )
        });
        while seen.recv_timeout(Duration::from_secs(10)).unwrap() != Event::Paused {}
        control.resume();
        handle.join().unwrap().unwrap().log
    });
    let paused = read_log(&paused_log);

    let out = TempDir::new().unwrap();
    let rig = backend.open(&simulator, out.path());
    let control = RunControl::new(rig.axis.clone());
    let err = run(
        &rig,
        &targets,
        &settings,
        out.path(),
        false,
        &control,
        |event| {
            if matches!(event, Event::Shot { done: 3, .. }) {
                control.stop().unwrap();
            }
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, SequenceError::Stopped { done: 3, .. }),
        "{err}"
    );
    drop(rig);
    let rig = backend.open(&simulator, out.path());
    let control = RunControl::new(rig.axis.clone());
    let summary = run(
        &rig,
        &targets,
        &settings,
        out.path(),
        true,
        &control,
        |_| {},
    )
    .unwrap();
    (paused, read_log(&summary.log), summary.taken)
}

#[test]
fn process_sequence() {
    let in_process = sequence(Backend::InProcess);
    let over_process = sequence(Backend::OverProcess);
    assert_eq!(in_process, over_process);

    // A log with every shot and its frame, so equal logs say something.
    let (paused, resumed, taken) = over_process;
    assert_eq!(taken, 3);
    for log in [paused, resumed] {
        let shots: Vec<_> = log.iter().filter(|r| r["record"] == "shot").collect();
        assert_eq!(shots.len(), 6);
        assert!(shots.iter().all(|s| s["frame"].is_string()));
    }
}

#[cfg(target_os = "linux")]
fn assert_gone(pid: u32) {
    let began = Instant::now();
    while Path::new(&format!("/proc/{pid}")).exists() {
        assert!(
            began.elapsed() < Duration::from_secs(3),
            "driver pid {pid} outlived the backend"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(not(target_os = "linux"))]
fn assert_gone(_pid: u32) {}

fn pid_of(file: &Path) -> u32 {
    std::fs::read_to_string(file)
        .expect("the driver wrote its pid before it answered hello")
        .trim()
        .parse()
        .unwrap()
}

#[test]
fn process_panic_stop_kills_a_driver_that_does_not_answer() {
    let out = TempDir::new().unwrap();
    let pid_file = out.path().join("driver.pid");
    let settings = driver(
        &["--hang-on-stop", "--pid-file", pid_file.to_str().unwrap()],
        "stop_timeout_s = 0.3",
    );
    let rig = open_process(&settings, out.path()).unwrap();
    let pid = pid_of(&pid_file);
    let axis = rig.axis.clone();
    // A long move is in flight when the stop comes.
    let mover = thread::spawn(move || axis.move_to(90 * MM));
    thread::sleep(Duration::from_millis(150));

    let began = Instant::now();
    let stop = rig.axis.stop();
    let took = began.elapsed();
    assert!(
        took < Duration::from_millis(300) + Duration::from_secs(1),
        "{took:?}"
    );
    assert!(took >= Duration::from_millis(250), "{took:?}");
    assert_eq!(stop.unwrap_err().kind, ErrorKind::Timeout);
    assert_eq!(
        mover.join().unwrap().unwrap_err().kind,
        ErrorKind::NotConnected
    );
    assert_gone(pid);

    // Nothing is assumed about where the axis stands: every call fails.
    assert_eq!(
        rig.axis.position().unwrap_err().kind,
        ErrorKind::NotConnected
    );
    assert_eq!(
        rig.axis.move_to(0).unwrap_err().kind,
        ErrorKind::NotConnected
    );
    // A new open starts a new driver.
    let again = open_process(&driver(&[], ""), out.path()).unwrap();
    assert_eq!(again.axis.position().unwrap(), -10 * MM);
}

#[test]
fn process_panic_stop_that_is_acknowledged_keeps_the_driver() {
    let out = TempDir::new().unwrap();
    let rig = open_process(&driver(&[], ""), out.path()).unwrap();
    let axis = rig.axis.clone();
    let mover = thread::spawn(move || axis.move_to(90 * MM));
    thread::sleep(Duration::from_millis(60));
    rig.axis.stop().unwrap();
    assert_eq!(mover.join().unwrap().unwrap_err().kind, ErrorKind::Stopped);
    rig.axis.move_to(-5 * MM).unwrap();
    assert_eq!(rig.axis.position().unwrap(), -5 * MM);
}

#[test]
fn process_panic_stop_leaves_no_driver_after_a_drop_or_a_crash() {
    for (flags, crashes) in [(&[][..], false), (&["--die-after", "1"][..], true)] {
        let out = TempDir::new().unwrap();
        let pid_file = out.path().join("driver.pid");
        let mut args = flags.to_vec();
        args.extend(["--pid-file", pid_file.to_str().unwrap()]);
        let rig = open_process(&driver(&args, "quit_grace_s = 0.5"), out.path()).unwrap();
        let pid = pid_of(&pid_file);
        if crashes {
            let err = rig.axis.position().unwrap_err();
            assert_eq!(err.kind, ErrorKind::NotConnected, "{err}");
        }
        drop(rig);
        assert_gone(pid);
    }
}

struct Case {
    name: String,
    needle: String,
    detail: String,
}

fn check(
    cases: &mut Vec<Case>,
    name: &str,
    needle: &str,
    kind: ErrorKind,
    outcome: Outcome,
    error: CaptureError,
) {
    assert_eq!(error.kind, kind, "{name}: {error}");
    assert_eq!(
        if matches!(outcome, Outcome::DeviceNotFound) {
            Outcome::from_connect_error(error.kind)
        } else {
            Outcome::from_error(error.kind)
        },
        outcome,
        "{name}"
    );
    cases.push(Case {
        name: name.into(),
        needle: needle.into(),
        detail: error.detail,
    });
}

/// The error of the first call after opening a driver started with `flags`.
fn call_error(
    flags: &[&str],
    extra: &str,
    call: impl FnOnce(&focusforge_capture::sequencer::Rig) -> CaptureError,
) -> CaptureError {
    let out = TempDir::new().unwrap();
    let rig = open_process(&driver(flags, extra), out.path())
        .unwrap_or_else(|e| panic!("{flags:?} should connect: {e}"));
    call(&rig)
}

#[test]
fn process_errors() {
    use ErrorKind::{NotConnected, Protocol, Timeout};
    const FAST: &str = "handshake_timeout_s = 0.3\nreply_timeout_s = 0.3\nquit_grace_s = 0.5";
    let mut cases = Vec::new();
    let position = |rig: &focusforge_capture::sequencer::Rig| rig.axis.position().unwrap_err();

    check(
        &mut cases,
        "command that does not exist",
        "not found",
        NotConnected,
        Outcome::DeviceNotFound,
        connect_error(&table_with_command("/nonexistent/driver")),
    );
    #[cfg(unix)]
    {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("driver");
        std::fs::write(&file, "not a program").unwrap();
        check(
            &mut cases,
            "non-executable file",
            "not executable",
            NotConnected,
            Outcome::DeviceNotFound,
            connect_error(&table_with_command(file.to_str().unwrap())),
        );
    }
    check(
        &mut cases,
        "exits before hello",
        "before answering hello",
        NotConnected,
        Outcome::DeviceNotFound,
        connect_error(&driver(&["--die-after", "0"], FAST)),
    );
    check(
        &mut cases,
        "handshake timeout",
        "did not answer hello",
        Timeout,
        Outcome::DeviceNotResponding,
        connect_error(&driver(&["--hang-after", "0"], FAST)),
    );
    check(
        &mut cases,
        "no common version",
        "no common protocol version",
        Protocol,
        Outcome::DriverProtocolError,
        connect_error(&driver(&["--offer-version", "3"], FAST)),
    );
    check(
        &mut cases,
        "exits mid-request",
        "driver exited",
        NotConnected,
        Outcome::DeviceNotResponding,
        call_error(&["--die-after", "1"], FAST, position),
    );
    #[cfg(unix)]
    check(
        &mut cases,
        "closes stdout mid-request",
        "closed its output",
        NotConnected,
        Outcome::DeviceNotResponding,
        call_error(&["--close-stdout-after", "1"], FAST, position),
    );
    check(
        &mut cases,
        "line that is not JSON",
        "not valid JSON",
        Protocol,
        Outcome::DriverProtocolError,
        call_error(&["--malformed-after", "1"], FAST, position),
    );
    check(
        &mut cases,
        "unknown message type",
        "not a known message",
        Protocol,
        Outcome::DriverProtocolError,
        call_error(&["--unknown-type-after", "1"], FAST, position),
    );
    check(
        &mut cases,
        "reply with an unknown id",
        "unknown id",
        Protocol,
        Outcome::DriverProtocolError,
        call_error(&["--unknown-id-after", "1"], FAST, position),
    );
    check(
        &mut cases,
        "reply timeout",
        "no reply",
        Timeout,
        Outcome::DeviceNotResponding,
        call_error(&["--hang-after", "1"], FAST, position),
    );
    for kind in [
        ErrorKind::NotConnected,
        ErrorKind::Timeout,
        ErrorKind::RefusedMove,
        ErrorKind::OutOfTravel,
        ErrorKind::TriggerFailed,
        ErrorKind::NoFrameArrived,
        ErrorKind::Stopped,
        ErrorKind::Unsupported,
        ErrorKind::Protocol,
    ] {
        let code = match kind {
            ErrorKind::NotConnected => "not_connected",
            ErrorKind::Timeout => "timeout",
            ErrorKind::RefusedMove => "refused_move",
            ErrorKind::OutOfTravel => "out_of_travel",
            ErrorKind::TriggerFailed => "trigger_failed",
            ErrorKind::NoFrameArrived => "no_frame_arrived",
            ErrorKind::Stopped => "stopped",
            ErrorKind::Unsupported => "unsupported",
            ErrorKind::Protocol => "protocol",
            ErrorKind::FrameNotStored => unreachable!("not in the list above"),
        };
        let error = call_error(&["--fail-with", code], FAST, |rig| {
            rig.axis.move_to(-9 * MM).unwrap_err()
        });
        let needle = format!("driver reported {code}");
        check(
            &mut cases,
            &format!("error reply {code}"),
            &needle,
            kind,
            Outcome::from_error(kind),
            error,
        );
    }

    for case in &cases {
        assert!(
            case.detail.contains(&case.needle),
            "{}: `{}` missing from: {}",
            case.name,
            case.needle,
            case.detail
        );
        for other in cases.iter().filter(|o| o.name != case.name) {
            assert!(
                !other.detail.contains(&case.needle),
                "`{}` ({}) also appears in {}: {}",
                case.needle,
                case.name,
                other.name,
                other.detail
            );
        }
    }
}

fn table_with_command(command: &str) -> toml::Table {
    let mut settings = toml::Table::new();
    settings.insert("command".into(), command.into());
    settings
}

#[test]
fn process_errors_in_settings_name_the_key() {
    let out = TempDir::new().unwrap();
    let key_of = |settings: &toml::Table| match open_process(settings, out.path()) {
        Err(OpenError::Settings { key, .. }) => key,
        Err(other) => panic!("expected a settings error, got: {other}"),
        Ok(_) => panic!("the settings should be refused"),
    };
    let mut unknown = table_with_command(common::DRIVER);
    unknown.insert("speed".into(), 1.into());
    assert_eq!(key_of(&unknown), "speed");
    assert_eq!(key_of(&toml::Table::new()), "command");
    for bad in [
        "reply_timeout_s = 0",
        "move_timeout_s = \"soon\"",
        "args = \"a b\"",
        "args = [1]",
    ] {
        let mut settings = table_with_command(common::DRIVER);
        settings.extend(common::table(bad));
        assert_eq!(key_of(&settings), bad.split(' ').next().unwrap(), "{bad}");
    }
}

#[test]
fn process_timeouts_come_from_the_settings() {
    // A move that outlasts a short move timeout fails as a timeout.
    let out = TempDir::new().unwrap();
    let settings = driver(&[], "move_timeout_s = 0.2");
    let rig = open_process(&settings, out.path()).unwrap();
    let began = Instant::now();
    let err = rig.axis.move_to(90 * MM).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Timeout, "{err}");
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
}

/// Opens the `process` backend against the list in `list`, if any.
fn open_listed(settings: &toml::Table, out: &Path, list: Option<&Path>) -> Result<Rig, OpenError> {
    let ctx = OpenContext {
        confirmed_drivers: list,
        ..common::context(out)
    };
    open("process", settings, &ctx)
}

fn unconfirmed(result: Result<Rig, OpenError>) -> (PathBuf, String) {
    match result {
        Err(OpenError::UnconfirmedDriver { path, hash }) => (path, hash),
        Err(other) => panic!("expected an unconfirmed driver, got: {other}"),
        Ok(_) => panic!("an unconfirmed driver must not open"),
    }
}

#[test]
fn confirm_refuses_an_unconfirmed_driver_before_starting_it() {
    let out = TempDir::new().unwrap();
    let list = out.path().join("drivers.toml");
    let pid_file = out.path().join("driver.pid");
    let settings = driver(&["--pid-file", pid_file.to_str().unwrap()], "");

    // Neither an empty list nor no list at all lets a driver start.
    for known in [Some(list.as_path()), None] {
        let (path, hash) = unconfirmed(open_listed(&settings, out.path(), known));
        assert_eq!(path, std::fs::canonicalize(common::DRIVER).unwrap());
        assert_eq!(hash.len(), 64, "{hash}");
        assert!(!pid_file.exists(), "a driver was started");
    }

    let err = open_listed(&settings, out.path(), Some(&list))
        .err()
        .unwrap();
    let message = err.to_string();
    let resolved = std::fs::canonicalize(common::DRIVER).unwrap();
    assert!(
        message.contains(resolved.to_str().unwrap()) && message.contains("confirmed"),
        "{message}"
    );

    // Once confirmed it opens.
    let identity = DriverIdentity::of(common::DRIVER, None).unwrap();
    ConfirmedDrivers::new(&list).confirm(&identity).unwrap();
    let rig = open_listed(&settings, out.path(), Some(&list)).expect("a confirmed driver opens");
    assert!(pid_file.exists());
    drop(rig);
}

#[test]
fn confirm_a_changed_byte_makes_the_driver_unconfirmed() {
    let out = TempDir::new().unwrap();
    let list = out.path().join("drivers.toml");
    let copy = out.path().join("driver-copy");
    std::fs::copy(common::DRIVER, &copy).unwrap();
    let mut settings = driver(&[], "");
    settings.insert("command".into(), copy.to_str().unwrap().into());

    let identity = DriverIdentity::of(copy.to_str().unwrap(), None).unwrap();
    ConfirmedDrivers::new(&list).confirm(&identity).unwrap();
    drop(open_listed(&settings, out.path(), Some(&list)).expect("the copy was confirmed"));

    // The same bytes under another name were never confirmed.
    let moved = out.path().join("driver-moved");
    std::fs::copy(&copy, &moved).unwrap();
    settings.insert("command".into(), moved.to_str().unwrap().into());
    let (_, hash) = unconfirmed(open_listed(&settings, out.path(), Some(&list)));
    assert_eq!(hash, identity.blake3);

    // One more byte at the confirmed path is a different driver.
    std::fs::OpenOptions::new()
        .append(true)
        .open(&copy)
        .unwrap()
        .write_all(b"\0")
        .unwrap();
    settings.insert("command".into(), copy.to_str().unwrap().into());
    let (path, changed) = unconfirmed(open_listed(&settings, out.path(), Some(&list)));
    assert_eq!(path, identity.path);
    assert_ne!(changed, identity.blake3);
}

/// Opens the reference driver on a turntable, with `flags` and `extra` as
/// for [`driver`].
fn turntable_rig(flags: &[&str], extra: &str, out: &Path) -> Rig {
    let settings = common::driver_table(&sim(TURNTABLE), flags, extra);
    open_process(&settings, out).expect("the turntable driver opens")
}

/// The JSON lines the driver read, in order.
fn input_of(log: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(log)
        .expect("the driver logged its input")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn process_version() {
    let out = TempDir::new().unwrap();
    let log = out.path().join("input.ndjson");
    let log_arg = log.to_str().unwrap();

    // The host offers 1 and 2; a driver offered both takes the second axis.
    let rig = turntable_rig(&["--input-log", log_arg], "", out.path());
    assert!(rig.second_axis.is_some());
    let hello = &input_of(&log)[0];
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["versions"], serde_json::json!([1, 2]));
    drop(rig);

    // A driver that chooses version 1 is served on the focus axis alone,
    // and nothing the host sends addresses another axis.
    std::fs::remove_file(&log).unwrap();
    let rig = turntable_rig(
        &["--offer-version", "1", "--input-log", log_arg],
        "",
        out.path(),
    );
    assert!(rig.second_axis.is_none());
    rig.axis.move_to(-9 * MM).unwrap();
    assert_eq!(rig.axis.position().unwrap(), -9 * MM);
    rig.axis.stop().unwrap();
    let sent = input_of(&log);
    let requests = sent.iter().filter(|m| m["type"] != "hello").count();
    assert_eq!(requests, 3, "{sent:?}");
    assert!(sent.iter().all(|m| m.get("axis").is_none()), "{sent:?}");
    drop(rig);

    // A version 1 hello is read as version 1, a second axis in it included.
    let v1 = r#"{"type":"hello","version":1,"name":"v1","axis":{},"second_axis":{"unit":"degrees"},"trigger":{}}"#;
    let rig = turntable_rig(&["--hello-line", v1], "", out.path());
    assert!(rig.second_axis.is_none());
    drop(rig);

    // A version outside the host's list is refused, naming both sets.
    let settings = common::driver_table(&sim(TURNTABLE), &["--offer-version", "3"], "");
    let err = connect_error(&settings);
    assert_eq!(err.kind, ErrorKind::Protocol, "{err}");
    assert!(
        err.detail.contains("[1, 2]") && err.detail.contains("[3]"),
        "{err}"
    );

    // A version 2 driver that announces no second axis gives the rig none.
    let rig = open_process(&driver(&[], ""), out.path()).unwrap();
    assert!(rig.second_axis.is_none());
}

const CODES: [(ErrorKind, &str); 9] = [
    (ErrorKind::NotConnected, "not_connected"),
    (ErrorKind::Timeout, "timeout"),
    (ErrorKind::RefusedMove, "refused_move"),
    (ErrorKind::OutOfTravel, "out_of_travel"),
    (ErrorKind::TriggerFailed, "trigger_failed"),
    (ErrorKind::NoFrameArrived, "no_frame_arrived"),
    (ErrorKind::Stopped, "stopped"),
    (ErrorKind::Unsupported, "unsupported"),
    (ErrorKind::Protocol, "protocol"),
];

#[test]
fn process_second_axis() {
    // Every error code on a second-axis move arrives as its own kind.
    for (kind, code) in CODES {
        let out = TempDir::new().unwrap();
        let rig = turntable_rig(
            &["--fail-with", code],
            "reply_timeout_s = 0.3\nquit_grace_s = 0.5",
            out.path(),
        );
        let err = rig.second_axis.unwrap().move_to(0).unwrap_err();
        assert_eq!(err.kind, kind, "{code}: {err}");
        assert!(
            err.detail.contains(&format!("driver reported {code}")),
            "{code}: {err}"
        );
    }

    // A driver that announces an axis it cannot serve answers unsupported.
    let out = TempDir::new().unwrap();
    let hello = r#"{"type":"hello","version":2,"name":"liar","axis":{},"second_axis":{"unit":"degrees"},"trigger":{}}"#;
    let rig = open_process(&driver(&["--hello-line", hello], ""), out.path()).unwrap();
    let second = rig
        .second_axis
        .clone()
        .expect("the announced axis is a proxy");
    for err in [
        second.move_to(0).unwrap_err(),
        second.position().unwrap_err(),
        second.stop().unwrap_err(),
    ] {
        assert_eq!(err.kind, ErrorKind::Unsupported, "{err}");
        assert!(
            err.detail.contains("this driver has no second axis"),
            "{err}"
        );
    }
    assert_eq!(rig.axis.position().unwrap(), -10 * MM);
    drop(rig);

    // An unacknowledged stop of the second axis kills the driver and leaves
    // both positions unknown.
    let pid_file = out.path().join("driver.pid");
    let rig = turntable_rig(
        &["--hang-on-stop", "--pid-file", pid_file.to_str().unwrap()],
        "stop_timeout_s = 0.3",
        out.path(),
    );
    let pid = pid_of(&pid_file);
    let second = rig.second_axis.clone().unwrap();
    let mover = {
        let second = second.clone();
        thread::spawn(move || second.move_to(270))
    };
    thread::sleep(Duration::from_millis(150));
    let began = Instant::now();
    let stop = second.stop();
    let took = began.elapsed();
    assert!(
        took >= Duration::from_millis(250) && took < Duration::from_millis(1300),
        "{took:?}"
    );
    assert_eq!(stop.unwrap_err().kind, ErrorKind::Timeout);
    assert_eq!(
        mover.join().unwrap().unwrap_err().kind,
        ErrorKind::NotConnected
    );
    assert_gone(pid);
    assert_eq!(second.position().unwrap_err().kind, ErrorKind::NotConnected);
    assert_eq!(
        rig.axis.position().unwrap_err().kind,
        ErrorKind::NotConnected
    );
    let again = turntable_rig(&[], "", out.path());
    assert_eq!(again.second_axis.unwrap().position().unwrap(), -90);
}

/// The position folders a plan wrote: name, file names, and the capture log
/// without its timestamps.
type Stacks = Vec<(String, Vec<String>, Vec<serde_json::Value>)>;

fn per_position_stacks(backend: Backend) -> Stacks {
    let (targets, settings) = series();
    let out = TempDir::new().unwrap();
    let rig = backend.open(&sim(TURNTABLE), out.path());
    let control = RunControl::for_rig(&rig);
    let plan = Plan {
        start: 0,
        step: 90,
        count: 2,
    };
    let stacks = second_axis::run(
        &rig,
        Some(&plan),
        &targets,
        &settings,
        0,
        out.path(),
        Start::Fresh,
        &control,
        |_| {},
    )
    .expect("both positions are shot");
    stacks
        .iter()
        .map(|stack| {
            let name = stack.folder.file_name().unwrap().to_string_lossy();
            let mut files: Vec<String> = std::fs::read_dir(&stack.folder)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            files.sort();
            (
                name.into_owned(),
                files,
                read_log(&stack.outcome.summary.log),
            )
        })
        .collect()
}

#[test]
fn process_second_axis_run() {
    let in_process = per_position_stacks(Backend::InProcess);
    let over_process = per_position_stacks(Backend::OverProcess);
    assert_eq!(in_process, over_process);
    let names: Vec<&str> = over_process.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(names, ["position-0-0-degrees", "position-1-90-degrees"]);
    for (_, files, log) in &over_process {
        assert!(files.iter().filter(|f| f.ends_with(".tif")).count() >= 6);
        assert!(log.iter().any(|r| r["record"] == "shot"));
    }

    // A panic stop reaches the turntable through the run's control.
    let out = TempDir::new().unwrap();
    let rig = turntable_rig(&[], "", out.path());
    let second = rig.second_axis.clone().unwrap();
    let mover = thread::spawn(move || second.move_to(270));
    thread::sleep(Duration::from_millis(60));
    RunControl::for_rig(&rig).stop().unwrap();
    assert_eq!(mover.join().unwrap().unwrap_err().kind, ErrorKind::Stopped);
}
