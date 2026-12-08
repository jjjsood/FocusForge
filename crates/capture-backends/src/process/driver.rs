// SPDX-License-Identifier: GPL-3.0-only
//! The reference driver: the simulator backend served over the protocol on
//! stdin and stdout. Arguments are simulator settings as `key=value`, a value
//! read as TOML when it parses and as text otherwise, and scripted faults.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use focusforge_capture::sequencer::Rig;
use focusforge_capture::{Axis, CaptureError, ErrorKind, FrameSource, Trigger};

use super::protocol::{self, AxisSelector, DriverMessage, ErrorCode, HostMessage, VERSIONS};
use crate::{OpenContext, OpenError, simulated};

/// Faults count the messages the driver has read, the hello first; once a
/// message's number reaches the count, it and every later one is mishandled.
#[derive(Default)]
struct Faults {
    /// Exit without answering.
    die_after: Option<usize>,
    /// Answer with a line that is not JSON.
    malformed_after: Option<usize>,
    /// Answer with a message type the host does not know.
    unknown_type_after: Option<usize>,
    /// Answer with the id of a request never sent.
    unknown_id_after: Option<usize>,
    /// Close stdout but keep running.
    close_stdout_after: Option<usize>,
    /// Read but never answer.
    hang_after: Option<usize>,
    /// Choose this protocol version in the hello.
    offer_version: Option<u32>,
    /// Never answer `stop`.
    hang_on_stop: bool,
    /// Answer every `move_to` with this error code.
    fail_with: Option<ErrorCode>,
    /// Answer `hello` with this line as it is.
    hello_line: Option<String>,
    /// Write the process id here before reading anything.
    pid_file: Option<PathBuf>,
    /// Append every line read here, before it is handled.
    input_log: Option<PathBuf>,
    /// Do nothing until killed.
    idle: bool,
}

enum Fault {
    Die,
    Malformed,
    UnknownType,
    UnknownId,
    CloseStdout,
    Hang,
}

impl Faults {
    fn due(&self, number: usize) -> Option<Fault> {
        let reached = |after: Option<usize>| after.is_some_and(|n| number >= n);
        [
            (self.die_after, Fault::Die),
            (self.malformed_after, Fault::Malformed),
            (self.unknown_type_after, Fault::UnknownType),
            (self.unknown_id_after, Fault::UnknownId),
            (self.close_stdout_after, Fault::CloseStdout),
            (self.hang_after, Fault::Hang),
        ]
        .into_iter()
        .find_map(|(after, fault)| reached(after).then_some(fault))
    }
}

struct Options {
    simulator: toml::Table,
    faults: Faults,
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut simulator = toml::Table::new();
    let mut faults = Faults::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let Some(flag) = arg.strip_prefix("--") else {
            let (key, value) = arg
                .split_once('=')
                .ok_or_else(|| format!("`{arg}` is neither a flag nor key=value"))?;
            let parsed = toml::from_str::<toml::Table>(&format!("v = {value}"))
                .ok()
                .and_then(|mut table| table.remove("v"))
                .unwrap_or_else(|| toml::Value::String(value.to_string()));
            simulator.insert(key.to_string(), parsed);
            continue;
        };
        if matches!(flag, "hang-on-stop" | "idle") {
            match flag {
                "hang-on-stop" => faults.hang_on_stop = true,
                _ => faults.idle = true,
            }
            continue;
        }
        let value = rest
            .next()
            .ok_or_else(|| format!("--{flag} needs a value"))?;
        let count = || {
            value
                .parse::<usize>()
                .map_err(|_| format!("--{flag} needs a whole number, found `{value}`"))
        };
        match flag {
            "die-after" => faults.die_after = Some(count()?),
            "malformed-after" => faults.malformed_after = Some(count()?),
            "unknown-type-after" => faults.unknown_type_after = Some(count()?),
            "unknown-id-after" => faults.unknown_id_after = Some(count()?),
            "close-stdout-after" => faults.close_stdout_after = Some(count()?),
            "hang-after" => faults.hang_after = Some(count()?),
            "offer-version" => {
                faults.offer_version =
                    Some(value.parse().map_err(|_| {
                        format!("--{flag} needs a version number, found `{value}`")
                    })?);
            }
            "fail-with" => {
                faults.fail_with = Some(
                    serde_json::from_value(value.clone().into())
                        .map_err(|_| format!("--{flag}: unknown error code `{value}`"))?,
                );
            }
            "hello-line" => faults.hello_line = Some(value.clone()),
            "pid-file" => faults.pid_file = Some(PathBuf::from(value)),
            "input-log" => faults.input_log = Some(PathBuf::from(value)),
            _ => return Err(format!("unknown flag --{flag}")),
        }
    }
    Ok(Options { simulator, faults })
}

/// The driver's stdout; a line is written whole.
struct Out(Mutex<io::Stdout>);

impl Out {
    fn raw(&self, text: &str) {
        let mut stdout = self.0.lock().expect("the stdout lock is never poisoned");
        let _ = stdout
            .write_all(text.as_bytes())
            .and_then(|()| stdout.flush());
    }

    fn send(&self, message: &DriverMessage) {
        self.raw(&protocol::encode(message));
    }
}

struct Device {
    axis: Arc<dyn Axis>,
    second_axis: Option<Arc<dyn Axis>>,
    trigger: Arc<dyn Trigger>,
    frames: Option<Arc<dyn FrameSource>>,
    out: Arc<Out>,
    forwarding: AtomicBool,
    faults: Arc<Faults>,
}

type Outcome = Result<Option<i64>, CaptureError>;

impl Device {
    fn reply(&self, id: u64, outcome: Outcome) {
        self.out.send(&match outcome {
            Ok(position_nm) => DriverMessage::Ok { id, position_nm },
            Err(e) => DriverMessage::Error {
                id: Some(id),
                code: e.kind.into(),
                detail: e.detail,
            },
        });
    }

    /// The axis a request addresses.
    fn axis_for(&self, selector: Option<AxisSelector>) -> Result<&Arc<dyn Axis>, CaptureError> {
        match selector {
            None => Ok(&self.axis),
            Some(AxisSelector::Second) => self.second_axis.as_ref().ok_or_else(|| {
                CaptureError::new(ErrorKind::Unsupported, "this driver has no second axis")
            }),
        }
    }

    /// Hands each frame the source delivers to the host until stopped.
    fn forward_frames(self: &Arc<Self>, source: Arc<dyn FrameSource>) {
        if self.forwarding.swap(true, Ordering::SeqCst) {
            return;
        }
        let device = Arc::clone(self);
        thread::spawn(move || {
            while device.forwarding.load(Ordering::SeqCst) {
                match source.next_frame(Duration::from_millis(50)) {
                    Ok(frame) => device.out.send(&DriverMessage::Frame {
                        path: frame.path.to_string_lossy().into_owned(),
                        captured_at_ms: frame.captured_at.map(protocol::to_unix_ms),
                    }),
                    Err(e) if e.kind == ErrorKind::NoFrameArrived => {}
                    Err(e) if e.kind == ErrorKind::Stopped => break,
                    Err(e) => {
                        device.out.send(&DriverMessage::Error {
                            id: None,
                            code: e.kind.into(),
                            detail: e.detail,
                        });
                        break;
                    }
                }
            }
        });
    }

    fn handle(self: &Arc<Self>, request: HostMessage) {
        let unsupported =
            || CaptureError::new(ErrorKind::Unsupported, "this driver has no frame source");
        match request {
            HostMessage::MoveTo {
                id,
                target_nm,
                axis,
            } => {
                let outcome = match self.faults.fail_with {
                    Some(code) => Err(CaptureError::new(code.into(), "scripted failure")),
                    None => self
                        .axis_for(axis)
                        .and_then(|axis| axis.move_to(target_nm))
                        .map(|()| None),
                };
                self.reply(id, outcome);
            }
            HostMessage::Position { id, axis } => self.reply(
                id,
                self.axis_for(axis)
                    .and_then(|axis| axis.position())
                    .map(Some),
            ),
            HostMessage::Stop { id, axis } => {
                if !self.faults.hang_on_stop {
                    let outcome = self.axis_for(axis).and_then(|axis| axis.stop());
                    self.reply(id, outcome.map(|()| None));
                }
            }
            HostMessage::Fire { id } => self.reply(id, self.trigger.fire().map(|()| None)),
            HostMessage::FramesStart { id } => {
                let outcome = match &self.frames {
                    Some(source) => source.start().map(|()| {
                        self.forward_frames(Arc::clone(source));
                        None
                    }),
                    None => Err(unsupported()),
                };
                self.reply(id, outcome);
            }
            HostMessage::FramesStop { id } => {
                self.forwarding.store(false, Ordering::SeqCst);
                let outcome = match &self.frames {
                    Some(source) => source.stop().map(|()| None),
                    None => Err(unsupported()),
                };
                self.reply(id, outcome);
            }
            HostMessage::Hello { .. } | HostMessage::Quit => {}
        }
    }
}

#[cfg(unix)]
fn close_stdout_and_idle() -> ! {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let error = match std::env::current_exe() {
        Ok(exe) => Command::new(exe)
            .args(std::env::args_os().skip(1))
            .arg("--idle")
            .stdout(Stdio::null())
            .exec(),
        Err(e) => e,
    };
    eprintln!("cannot close stdout: {error}");
    std::process::exit(3)
}

#[cfg(not(unix))]
fn close_stdout_and_idle() -> ! {
    std::process::exit(0)
}

/// Mishandles a message as `fault` says; `request_id` is the id it carried.
fn misbehave(fault: Fault, out: &Out, request_id: u64) {
    match fault {
        Fault::Die => std::process::exit(1),
        Fault::Malformed => out.raw("this is not json\n"),
        Fault::UnknownType => out.raw("{\"type\":\"teleport\"}\n"),
        Fault::UnknownId => out.send(&DriverMessage::Ok {
            id: request_id + 1_000,
            position_nm: None,
        }),
        Fault::CloseStdout => close_stdout_and_idle(),
        Fault::Hang => {}
    }
}

/// The id a request carries, for the faults that answer wrongly.
fn id_of(line: &str) -> u64 {
    protocol::parse_line::<HostMessage>(line).map_or(0, |request| match request {
        HostMessage::MoveTo { id, .. }
        | HostMessage::Position { id, .. }
        | HostMessage::Stop { id, .. }
        | HostMessage::Fire { id }
        | HostMessage::FramesStart { id }
        | HostMessage::FramesStop { id } => id,
        HostMessage::Hello { .. } | HostMessage::Quit => 0,
    })
}

/// Opens the simulator for the hello and answers it. `None` when the host
/// was sent an error instead.
fn answer_hello(
    simulator: &toml::Table,
    faults: &Faults,
    out: &Out,
    versions: &[u32],
    ctx: &OpenContext,
) -> Result<Option<Rig>, String> {
    let common = VERSIONS.into_iter().rev().find(|v| versions.contains(v));
    let Some(version) = faults.offer_version.or(common) else {
        out.send(&DriverMessage::Error {
            id: None,
            code: ErrorCode::Protocol,
            detail: format!("this driver speaks {VERSIONS:?}, the host {versions:?}"),
        });
        return Ok(None);
    };
    let mut rig = match simulated::open(simulator, ctx) {
        Ok(rig) => rig,
        Err(OpenError::Device(e)) => {
            out.send(&DriverMessage::Error {
                id: None,
                code: e.kind.into(),
                detail: e.detail,
            });
            return Ok(None);
        }
        Err(e) => return Err(e.to_string()),
    };
    // Version 1 has no second axis to announce or to address.
    if version < 2 {
        rig.second_axis = None;
    }
    match &faults.hello_line {
        Some(line) => out.raw(&format!("{line}\n")),
        None => out.send(&DriverMessage::Hello {
            version,
            name: "focusforge simulator driver".into(),
            axis: (&rig.axis.capabilities()).into(),
            second_axis: rig
                .second_axis
                .as_ref()
                .map(|axis| (&axis.capabilities()).into()),
            trigger: (&rig.trigger.capabilities()).into(),
            frame_source: rig
                .frames
                .as_ref()
                .map(|source| (&source.capabilities()).into()),
        }),
    }
    Ok(Some(rig))
}

fn serve(args: &[String]) -> Result<(), String> {
    let Options { simulator, faults } = parse_args(args)?;
    if faults.idle {
        loop {
            thread::sleep(Duration::from_secs(3600));
        }
    }
    if let Some(path) = &faults.pid_file {
        std::fs::write(path, std::process::id().to_string())
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let faults = Arc::new(faults);
    let out = Arc::new(Out(Mutex::new(io::stdout())));
    let mut input_log = faults
        .input_log
        .as_ref()
        .map(|path| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|e| format!("{}: {e}", path.display()))
        })
        .transpose()?;
    let mut device: Option<Arc<Device>> = None;
    for (number, line) in io::stdin().lock().lines().enumerate() {
        let line = line.map_err(|e| format!("stdin: {e}"))?;
        if let Some(log) = &mut input_log {
            writeln!(log, "{line}").map_err(|e| format!("input log: {e}"))?;
        }
        if let Some(fault) = faults.due(number) {
            misbehave(fault, &out, id_of(&line));
            continue;
        }
        let request = protocol::parse_line::<HostMessage>(&line).map_err(|e| e.to_string())?;
        match (request, &device) {
            (
                HostMessage::Hello {
                    versions,
                    out_dir,
                    span_nm,
                },
                None,
            ) => {
                let ctx = OpenContext {
                    out_dir: Path::new(&out_dir),
                    span_nm,
                    confirmed_drivers: None,
                };
                let Some(rig) = answer_hello(&simulator, &faults, &out, &versions, &ctx)? else {
                    return Ok(());
                };
                device = Some(Arc::new(Device {
                    axis: rig.axis,
                    second_axis: rig.second_axis,
                    trigger: rig.trigger,
                    frames: rig.frames,
                    out: Arc::clone(&out),
                    forwarding: AtomicBool::new(false),
                    faults: Arc::clone(&faults),
                }));
            }
            (HostMessage::Hello { .. }, Some(_)) => return Err("a second hello".to_string()),
            (HostMessage::Quit, _) => break,
            (request, Some(device)) => {
                let device = Arc::clone(device);
                thread::spawn(move || device.handle(request));
            }
            (_, None) => return Err("a request before the hello".to_string()),
        }
    }
    if let Some(device) = device {
        device.forwarding.store(false, Ordering::SeqCst);
        let _ = device.axis.stop();
        if let Some(second) = &device.second_axis {
            let _ = second.stop();
        }
    }
    Ok(())
}

/// Serves the simulator on stdin and stdout until the host quits or closes
/// the input. Exits with 2 and a message on stderr when its arguments or the
/// host's messages are unusable.
pub fn serve_simulator(args: &[String]) -> ExitCode {
    match serve(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("simulator driver: {message}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fail_with(code: &str) -> Result<Option<ErrorCode>, String> {
        let args = ["--fail-with".to_string(), code.to_string()];
        parse_args(&args).map(|options| options.faults.fail_with)
    }

    #[test]
    fn fail_with_takes_exactly_the_wire_names_of_the_error_codes() {
        for (name, code) in [
            ("not_connected", ErrorCode::NotConnected),
            ("timeout", ErrorCode::Timeout),
            ("refused_move", ErrorCode::RefusedMove),
            ("out_of_travel", ErrorCode::OutOfTravel),
            ("trigger_failed", ErrorCode::TriggerFailed),
            ("no_frame_arrived", ErrorCode::NoFrameArrived),
            ("stopped", ErrorCode::Stopped),
            ("unsupported", ErrorCode::Unsupported),
            ("protocol", ErrorCode::Protocol),
        ] {
            assert_eq!(fail_with(name), Ok(Some(code)), "{name}");
        }
        for other in ["NotConnected", ""] {
            assert_eq!(
                fail_with(other),
                Err(format!("--fail-with: unknown error code `{other}`"))
            );
        }
    }
}
