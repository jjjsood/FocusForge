// SPDX-License-Identifier: GPL-3.0-or-later
//! An external driver program serving [`Axis`], [`Trigger`] and, when it
//! announces one, [`FrameSource`] over its stdin and stdout. Requests carry an
//! id, so a `stop` from one thread reaches the driver while another thread
//! waits for a move.

pub mod confirm;
mod description;
#[cfg(feature = "simulator")]
mod driver;
mod protocol;

#[cfg(feature = "simulator")]
pub use driver::serve_simulator;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use confirm::{ConfirmedDrivers, DriverIdentity};
use focusforge_capture::sequencer::Rig;
use focusforge_capture::{
    Axis, AxisCapabilities, CaptureError, ErrorKind, Frame, FrameSource, FrameSourceCapabilities,
    Trigger, TriggerCapabilities,
};
use protocol::{AxisSelector, DriverMessage, HostMessage, VERSIONS};

use crate::rows::{self, KindSettings};
use crate::{OpenContext, OpenError};

/// How long the end of a driver's output waits for the process to exit
/// before treating it as alive.
const EXIT_GRACE: Duration = Duration::from_millis(200);

/// Kept from the driver's stderr and `log` lines for error details.
const DIAGNOSTICS_BYTES: usize = 4096;

/// The settings the backend itself reads, in the order its parser names them.
const KEYS: [&str; 11] = [
    "command",
    "args",
    "working_dir",
    "description",
    "driver",
    "handshake_timeout_s",
    "reply_timeout_s",
    "move_timeout_s",
    "fire_timeout_s",
    "stop_timeout_s",
    "quit_grace_s",
];

#[derive(Debug, Clone)]
struct Config {
    command: String,
    args: Vec<String>,
    working_dir: Option<PathBuf>,
    /// The description file, when it is not the one beside the program.
    description: Option<PathBuf>,
    /// The driver's own settings, passed to it as `--<id>=<value>`.
    driver: toml::Table,
    handshake: Duration,
    reply: Duration,
    motion: Duration,
    fire: Duration,
    stop: Duration,
    quit_grace: Duration,
}

type Reply = Result<Option<i64>, CaptureError>;

#[derive(Default)]
struct State {
    next_id: u64,
    pending: HashMap<u64, mpsc::Sender<Reply>>,
    /// Requests that timed out; their late reply is dropped, not a violation.
    abandoned: HashSet<u64>,
    frames: VecDeque<Frame>,
    source_running: bool,
    source_epoch: u64,
    /// The first failure; every later call returns it.
    broken: Option<CaptureError>,
    /// How the driver's process ended, once its output closed.
    end: Option<String>,
    diagnostics: String,
}

/// What the reader thread and the calling threads share.
struct Link {
    state: Mutex<State>,
    frame_ready: Condvar,
    child: Mutex<Child>,
}

/// How a driver's output came to close.
enum End {
    Exited(String),
    StillRunning,
}

impl Link {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .expect("the driver state is never poisoned")
    }

    /// Records `error` unless the link already failed, ends every pending
    /// request with the failure that stands, and returns it.
    fn fail(&self, error: CaptureError) -> CaptureError {
        let mut state = self.state();
        let error = state.broken.get_or_insert(error).clone();
        for (_, reply) in state.pending.drain() {
            let _ = reply.send(Err(error.clone()));
        }
        drop(state);
        self.frame_ready.notify_all();
        error
    }

    /// Kills the driver and reaps it; harmless on one that already exited.
    ///
    /// ponytail: kills the direct child only; a wrapper's own children
    /// survive. A process group on Unix or a Job Object on Windows would reach them.
    fn kill(&self) {
        let mut child = self.child.lock().expect("the child lock is never poisoned");
        let _ = child.kill();
        let _ = child.wait();
    }

    fn violate(&self, error: CaptureError) -> CaptureError {
        let error = self.fail(error);
        self.kill();
        error
    }

    /// Waits briefly for the driver to exit after its output closed; one still
    /// running is killed.
    fn end(&self) -> End {
        let deadline = Instant::now() + EXIT_GRACE;
        loop {
            let polled = self
                .child
                .lock()
                .expect("the child lock is never poisoned")
                .try_wait();
            match polled {
                Ok(Some(status)) => return End::Exited(status.to_string()),
                Err(e) => return End::Exited(format!("status unavailable: {e}")),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                Ok(None) => break,
            }
        }
        self.kill();
        End::StillRunning
    }

    fn note(&self, text: &str) {
        let mut state = self.state();
        state.diagnostics.push_str(text);
        if state.diagnostics.len() > DIAGNOSTICS_BYTES {
            let mut cut = state.diagnostics.len() - DIAGNOSTICS_BYTES;
            while !state.diagnostics.is_char_boundary(cut) {
                cut += 1;
            }
            state.diagnostics.drain(..cut);
        }
    }

    fn with_diagnostics(&self, detail: String) -> String {
        let state = self.state();
        match state.diagnostics.trim() {
            "" => detail,
            tail => format!("{detail}; driver output: {tail}"),
        }
    }

    fn deliver(&self, id: u64, reply: Reply) -> Result<(), CaptureError> {
        let mut state = self.state();
        if let Some(waiting) = state.pending.remove(&id) {
            drop(state);
            let _ = waiting.send(reply);
            Ok(())
        } else if state.abandoned.remove(&id) {
            Ok(())
        } else {
            Err(CaptureError::new(
                ErrorKind::Protocol,
                format!("a reply with an unknown id ({id})"),
            ))
        }
    }

    /// Routes one message that is not the hello. An error is a violation.
    fn dispatch(&self, message: DriverMessage) -> Result<(), CaptureError> {
        match message {
            DriverMessage::Hello { .. } => Err(CaptureError::new(
                ErrorKind::Protocol,
                "a second hello after the handshake",
            )),
            DriverMessage::Ok { id, position_nm } => self.deliver(id, Ok(position_nm)),
            DriverMessage::Error {
                id: Some(id),
                code,
                detail,
            } => {
                let detail = format!("the driver reported {}: {detail}", code.name());
                self.deliver(id, Err(CaptureError::new(code.into(), detail)))
            }
            DriverMessage::Error {
                id: None,
                code,
                detail,
            } => Err(CaptureError::new(
                code.into(),
                format!("the driver reported {} unprompted: {detail}", code.name()),
            )),
            DriverMessage::Frame {
                path,
                captured_at_ms,
            } => {
                self.state().frames.push_back(Frame {
                    path: PathBuf::from(path),
                    captured_at: captured_at_ms.map(protocol::from_unix_ms),
                });
                self.frame_ready.notify_all();
                Ok(())
            }
            DriverMessage::Log { text } => {
                self.note(&format!("{text}\n"));
                Ok(())
            }
        }
    }

    /// The driver's output closed.
    fn closed(&self) {
        let (end, detail) = match self.end() {
            End::Exited(status) => (status.clone(), format!("the driver exited ({status})")),
            End::StillRunning => (
                "its output closed and it was killed".to_string(),
                "the driver closed its output while still running; it was killed".to_string(),
            ),
        };
        self.state().end = Some(end);
        let detail = self.with_diagnostics(detail);
        self.fail(CaptureError::new(ErrorKind::NotConnected, detail));
    }
}

/// Parses the driver's stdout. The first message goes to `first`, the
/// handshake's; the rest are routed. Ends on the first violation or at the end
/// of the output.
fn read_loop(link: &Link, stdout: ChildStdout, first: mpsc::Sender<DriverMessage>) {
    let mut first = Some(first);
    for line in BufReader::new(stdout).lines() {
        let line = match line {
            Ok(line) => line,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                link.violate(CaptureError::new(
                    ErrorKind::Protocol,
                    "a line that is not valid UTF-8",
                ));
                return;
            }
            Err(_) => break,
        };
        let message = match protocol::parse_line::<DriverMessage>(&line) {
            Ok(message) => message,
            Err(e) => {
                link.violate(e);
                return;
            }
        };
        if let Some(handshake) = first.take() {
            let _ = handshake.send(message);
        } else if let Err(e) = link.dispatch(message) {
            link.violate(e);
            return;
        }
    }
    link.closed();
}

fn read_stderr(link: &Link, stderr: ChildStderr) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        link.note(&String::from_utf8_lossy(&line));
        line.clear();
    }
}

/// How long a request whose write failed waits for the reader to say why.
const WRITE_FAILURE_GRACE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, PartialEq, Eq)]
enum OnTimeout {
    /// The driver may still answer; the answer is dropped.
    Abandon,
    /// The driver is killed and the link is broken.
    Kill,
}

struct Host {
    link: Arc<Link>,
    stdin: Mutex<Option<ChildStdin>>,
    config: Config,
}

impl Host {
    fn stdin_within(
        &self,
        patience: Option<Duration>,
    ) -> Option<MutexGuard<'_, Option<ChildStdin>>> {
        let Some(patience) = patience else {
            return Some(self.stdin.lock().expect("the stdin lock is never poisoned"));
        };
        let deadline = Instant::now() + patience;
        loop {
            match self.stdin.try_lock() {
                Ok(guard) => return Some(guard),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(TryLockError::WouldBlock) => return None,
                Err(TryLockError::Poisoned(_)) => panic!("the stdin lock is never poisoned"),
            }
        }
    }

    /// Writes one line. With `patience`, a writer stuck behind another one
    /// gives up with a timeout instead of waiting.
    fn write(&self, message: &HostMessage, patience: Option<Duration>) -> Result<(), CaptureError> {
        let line = protocol::encode(message);
        let Some(mut stdin) = self.stdin_within(patience) else {
            return Err(CaptureError::new(
                ErrorKind::Timeout,
                "the driver's input is blocked",
            ));
        };
        let Some(pipe) = stdin.as_mut() else {
            return Err(CaptureError::new(
                ErrorKind::NotConnected,
                "the driver's input is closed",
            ));
        };
        pipe.write_all(line.as_bytes())
            .and_then(|()| pipe.flush())
            .map_err(|e| {
                CaptureError::new(
                    ErrorKind::NotConnected,
                    format!("the driver's input closed: {e}"),
                )
            })
    }

    /// Sends the request `build` makes and waits up to `timeout` for its reply.
    fn call(
        &self,
        what: &str,
        timeout: Duration,
        on_timeout: OnTimeout,
        build: impl FnOnce(u64) -> HostMessage,
    ) -> Reply {
        let (reply, answer) = mpsc::channel();
        let id = {
            let mut state = self.link.state();
            if let Some(broken) = &state.broken {
                return Err(broken.clone());
            }
            let id = state.next_id;
            state.next_id += 1;
            state.pending.insert(id, reply);
            id
        };
        let deadline = Instant::now() + timeout;
        let patience = (on_timeout == OnTimeout::Kill).then_some(timeout);
        let sent = self.write(&build(id), patience);
        let wait = match &sent {
            Ok(()) => deadline.saturating_duration_since(Instant::now()),
            Err(e) if e.kind == ErrorKind::Timeout => Duration::ZERO,
            // The reader reports a dead driver better than a broken pipe does.
            Err(_) => WRITE_FAILURE_GRACE.min(timeout),
        };
        match answer.recv_timeout(wait) {
            Ok(reply) => reply,
            Err(RecvTimeoutError::Disconnected) => Err(self
                .link
                .state()
                .broken
                .clone()
                .expect("a pending request ends only with a reply or a failure")),
            Err(RecvTimeoutError::Timeout) => {
                self.link.state().pending.remove(&id);
                match (sent, on_timeout) {
                    (Err(e), _) => Err(self.link.violate(e)),
                    (Ok(()), OnTimeout::Abandon) => {
                        self.link.state().abandoned.insert(id);
                        Err(CaptureError::new(
                            ErrorKind::Timeout,
                            format!("no reply to {what} within {timeout:?}"),
                        ))
                    }
                    (Ok(()), OnTimeout::Kill) => {
                        let detail = format!(
                            "the driver did not acknowledge {what} within {timeout:?}; it was killed"
                        );
                        self.link
                            .violate(CaptureError::new(ErrorKind::NotConnected, detail.clone()));
                        Err(CaptureError::new(ErrorKind::Timeout, detail))
                    }
                }
            }
        }
    }

    fn call_ok(
        &self,
        what: &str,
        timeout: Duration,
        build: impl FnOnce(u64) -> HostMessage,
    ) -> Result<(), CaptureError> {
        self.call(what, timeout, OnTimeout::Abandon, build)
            .map(drop)
    }
}

impl Drop for Host {
    /// Asks the driver to quit and closes its input; a driver still running
    /// after the grace period is killed.
    fn drop(&mut self) {
        let _ = self.write(&HostMessage::Quit, Some(Duration::from_millis(100)));
        self.stdin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let deadline = Instant::now() + self.config.quit_grace;
        loop {
            let exited = self
                .link
                .child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .try_wait()
                .map_or(true, |status| status.is_some());
            if exited {
                return;
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        self.link.kill();
    }
}

/// One axis of the driver; `selector` is what its requests carry, `None` for
/// the focus axis.
struct ProxyAxis {
    host: Arc<Host>,
    caps: AxisCapabilities,
    selector: Option<AxisSelector>,
}

impl Axis for ProxyAxis {
    fn capabilities(&self) -> AxisCapabilities {
        self.caps.clone()
    }

    fn move_to(&self, target_nm: i64) -> Result<(), CaptureError> {
        let host = &*self.host;
        host.call_ok("move_to", host.config.motion, |id| HostMessage::MoveTo {
            id,
            target_nm,
            axis: self.selector,
        })
    }

    fn position(&self) -> Result<i64, CaptureError> {
        let host = &*self.host;
        host.call("position", host.config.reply, OnTimeout::Abandon, |id| {
            HostMessage::Position {
                id,
                axis: self.selector,
            }
        })?
        .ok_or_else(|| {
            host.link.violate(CaptureError::new(
                ErrorKind::Protocol,
                "a position reply without position_nm",
            ))
        })
    }

    /// Waits at most the stop timeout for the driver's acknowledgement, then
    /// kills the driver; after that every call fails as not connected.
    fn stop(&self) -> Result<(), CaptureError> {
        let host = &*self.host;
        host.call("stop", host.config.stop, OnTimeout::Kill, |id| {
            HostMessage::Stop {
                id,
                axis: self.selector,
            }
        })
        .map(drop)
    }
}

struct ProxyTrigger {
    host: Arc<Host>,
    caps: TriggerCapabilities,
}

impl Trigger for ProxyTrigger {
    fn capabilities(&self) -> TriggerCapabilities {
        self.caps.clone()
    }

    fn fire(&self) -> Result<(), CaptureError> {
        let host = &*self.host;
        host.call_ok("fire", host.config.fire, |id| HostMessage::Fire { id })
    }
}

struct ProxyFrames {
    host: Arc<Host>,
    caps: FrameSourceCapabilities,
}

impl FrameSource for ProxyFrames {
    fn capabilities(&self) -> FrameSourceCapabilities {
        self.caps.clone()
    }

    fn start(&self) -> Result<(), CaptureError> {
        let host = &*self.host;
        host.call_ok("frames_start", host.config.reply, |id| {
            HostMessage::FramesStart { id }
        })?;
        let mut state = host.link.state();
        state.frames.clear();
        state.source_running = true;
        Ok(())
    }

    fn stop(&self) -> Result<(), CaptureError> {
        let host = &*self.host;
        {
            let mut state = host.link.state();
            state.source_running = false;
            state.source_epoch += 1;
            state.frames.clear();
        }
        host.link.frame_ready.notify_all();
        host.call_ok("frames_stop", host.config.reply, |id| {
            HostMessage::FramesStop { id }
        })
    }

    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        let deadline = Instant::now() + timeout;
        let link = &self.host.link;
        let mut state = link.state();
        let epoch = state.source_epoch;
        loop {
            if let Some(broken) = &state.broken {
                return Err(broken.clone());
            }
            if !state.source_running || state.source_epoch != epoch {
                return Err(CaptureError::new(
                    ErrorKind::Stopped,
                    "the frame source is not running",
                ));
            }
            if let Some(frame) = state.frames.pop_front() {
                return Ok(frame);
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return Err(CaptureError::new(
                    ErrorKind::NoFrameArrived,
                    format!("no frame within {timeout:?}"),
                ));
            };
            state = link
                .frame_ready
                .wait_timeout(state, left)
                .expect("the driver state is never poisoned")
                .0;
        }
    }
}

fn bad(key: &str, detail: impl Into<String>) -> OpenError {
    OpenError::Settings {
        key: key.to_string(),
        detail: detail.into(),
    }
}

fn text<'a>(key: &str, value: &'a toml::Value) -> Result<&'a str, OpenError> {
    value
        .as_str()
        .ok_or_else(|| bad(key, format!("expected text, found {}", value.type_str())))
}

fn seconds(key: &str, value: &toml::Value) -> Result<Duration, OpenError> {
    value
        .as_float()
        .or_else(|| value.as_integer().map(|i| i as f64))
        .filter(|n| *n > 0.0)
        .and_then(|n| Duration::try_from_secs_f64(n).ok())
        .ok_or_else(|| bad(key, "expected a finite number of seconds above zero"))
}

impl Default for Config {
    fn default() -> Self {
        Self {
            command: String::new(),
            args: Vec::new(),
            working_dir: None,
            description: None,
            driver: toml::Table::new(),
            handshake: Duration::from_secs(5),
            reply: Duration::from_secs(5),
            motion: Duration::from_secs(120),
            fire: Duration::from_secs(30),
            stop: Duration::from_secs(2),
            quit_grace: Duration::from_secs(1),
        }
    }
}

fn parse_settings(settings: &toml::Table) -> Result<Config, OpenError> {
    let mut config = Config::default();
    let mut command = None;
    for (key, value) in settings {
        match key.as_str() {
            "command" => {
                let name = text(key, value)?;
                if name.is_empty() {
                    return Err(bad(key, "expected the driver program, not an empty text"));
                }
                command = Some(name.to_string());
            }
            "args" => {
                let items = value.as_array().ok_or_else(|| {
                    bad(
                        key,
                        format!("expected an array of text, found {}", value.type_str()),
                    )
                })?;
                config.args = items
                    .iter()
                    .map(|item| text(key, item).map(str::to_string))
                    .collect::<Result<_, _>>()?;
            }
            "working_dir" => config.working_dir = Some(PathBuf::from(text(key, value)?)),
            "description" => config.description = Some(PathBuf::from(text(key, value)?)),
            "driver" => {
                let table = value.as_table().ok_or_else(|| {
                    bad(key, format!("expected a table, found {}", value.type_str()))
                })?;
                if let Some((entry, other)) = table.iter().find(|(_, v)| {
                    !matches!(
                        v,
                        toml::Value::String(_)
                            | toml::Value::Integer(_)
                            | toml::Value::Float(_)
                            | toml::Value::Boolean(_)
                    )
                }) {
                    return Err(bad(
                        key,
                        format!(
                            "`{entry}` expected text, a number or true or false, found {}",
                            other.type_str()
                        ),
                    ));
                }
                config.driver = table.clone();
            }
            "handshake_timeout_s" => config.handshake = seconds(key, value)?,
            "reply_timeout_s" => config.reply = seconds(key, value)?,
            "move_timeout_s" => config.motion = seconds(key, value)?,
            "fire_timeout_s" => config.fire = seconds(key, value)?,
            "stop_timeout_s" => config.stop = seconds(key, value)?,
            "quit_grace_s" => config.quit_grace = seconds(key, value)?,
            _ => {
                return Err(bad(
                    key,
                    format!("unknown setting; known: {}", KEYS.join(", ")),
                ));
            }
        }
    }
    config.command =
        command.ok_or_else(|| bad("command", "required: the driver program to run"))?;
    Ok(config)
}

/// The arguments the driver starts with: `args`, then one `--<id>=<value>`
/// per `driver` entry, sorted by id.
fn launch_args(config: &Config) -> Vec<String> {
    let mut args = config.args.clone();
    for (id, value) in &config.driver {
        let value = match value {
            toml::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        args.push(format!("--{id}={value}"));
    }
    args
}

fn search_path() -> Option<std::ffi::OsString> {
    std::env::var_os("PATH")
}

/// The description file of the program `config` names, if there is one.
fn read_description(
    config: &Config,
    search_path: Option<&std::ffi::OsStr>,
) -> Result<Option<description::DriverDescription>, OpenError> {
    description::read(
        &config.command,
        config.working_dir.as_deref(),
        config.description.as_deref(),
        search_path,
    )
}

/// Runs the parser over `settings`, then checks the `driver` values against
/// the driver's description file.
pub(crate) fn check_settings(settings: &toml::Table) -> Result<(), OpenError> {
    check_in(settings, search_path().as_deref())
}

fn check_in(
    settings: &toml::Table,
    search_path: Option<&std::ffi::OsStr>,
) -> Result<(), OpenError> {
    check_driver_values(&parse_settings(settings)?, search_path)
}

fn check_driver_values(
    config: &Config,
    search_path: Option<&std::ffi::OsStr>,
) -> Result<(), OpenError> {
    match read_description(config, search_path)? {
        Some(file) => description::check_driver(&file, &config.driver),
        None => Ok(()),
    }
}

/// The `process` rows, then the rows of the driver's description file.
pub(crate) fn settings(current: &toml::Table) -> KindSettings {
    settings_in(current, search_path().as_deref())
}

fn settings_in(current: &toml::Table, search_path: Option<&std::ffi::OsStr>) -> KindSettings {
    let defaults = Config::default();
    let mut kind = KindSettings::new("External driver");
    kind.settings = vec![
        rows::text(
            "command",
            "Driver program",
            "The driver program to run.",
            true,
            "",
        ),
        rows::advanced(rows::folder(
            "working_dir",
            "Working folder",
            "The folder the driver starts in.",
            false,
            "",
        )),
        rows::advanced(rows::seconds(
            "handshake_timeout_s",
            "Max wait for start",
            "How long the driver may take to answer hello.",
            defaults.handshake,
        )),
        rows::advanced(rows::seconds(
            "reply_timeout_s",
            "Max wait for reply",
            "How long a position or frame source request may take.",
            defaults.reply,
        )),
        rows::advanced(rows::seconds(
            "move_timeout_s",
            "Max wait for move",
            "How long a move may take.",
            defaults.motion,
        )),
        rows::advanced(rows::seconds(
            "stop_timeout_s",
            "Max wait for stop",
            "How long a stop may take to be acknowledged.",
            defaults.stop,
        )),
        rows::advanced(rows::seconds(
            "quit_grace_s",
            "Max wait to quit",
            "How long the driver may take to exit after quit.",
            defaults.quit_grace,
        )),
    ];
    kind.trigger = vec![rows::advanced(rows::seconds(
        "fire_timeout_s",
        "Max wait for shot",
        "How long a shot may take.",
        defaults.fire,
    ))];
    let leniently = |key: &str| current.get(key).and_then(toml::Value::as_str);
    let located = Config {
        command: leniently("command").unwrap_or_default().to_string(),
        working_dir: leniently("working_dir").map(PathBuf::from),
        description: leniently("description").map(PathBuf::from),
        ..Config::default()
    };
    match read_description(&located, search_path) {
        Ok(Some(file)) => {
            if !file.name.is_empty() {
                kind.name = file.name;
            }
            kind.settings.extend(file.settings);
        }
        Ok(None) => {}
        Err(problem) => kind.problem = Some(problem),
    }
    kind
}

fn spawn_error(config: &Config, e: &io::Error) -> CaptureError {
    let command = &config.command;
    let detail = match e.kind() {
        io::ErrorKind::NotFound => match &config.working_dir {
            Some(dir) => format!(
                "the driver command `{command}` was not found (working directory {})",
                dir.display()
            ),
            None => format!("the driver command `{command}` was not found"),
        },
        io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput => {
            format!("the driver command `{command}` is not executable ({e})")
        }
        _ => format!("the driver command `{command}` cannot be started ({e})"),
    };
    CaptureError::new(ErrorKind::NotConnected, detail)
}

/// The driver's answer to `hello`, as capabilities.
struct Announced {
    axis: AxisCapabilities,
    /// Kept only when the chosen version has a second axis.
    second_axis: Option<AxisCapabilities>,
    trigger: TriggerCapabilities,
    frames: Option<FrameSourceCapabilities>,
}

fn handshake(
    host: &Host,
    first: &mpsc::Receiver<DriverMessage>,
    ctx: &OpenContext,
) -> Result<Announced, CaptureError> {
    let hello = HostMessage::Hello {
        versions: VERSIONS.to_vec(),
        out_dir: ctx.out_dir.to_string_lossy().into_owned(),
        span_nm: ctx.span_nm,
    };
    // A driver that is already gone shows as the end of its output below.
    let _ = host.write(&hello, None);
    let timeout = host.config.handshake;
    match first.recv_timeout(timeout) {
        Ok(DriverMessage::Hello {
            version,
            axis,
            second_axis,
            trigger,
            frame_source,
            ..
        }) => {
            if !VERSIONS.contains(&version) {
                return Err(CaptureError::new(
                    ErrorKind::Protocol,
                    format!(
                        "no common protocol version: the host speaks {VERSIONS:?}, the driver chose [{version}]"
                    ),
                ));
            }
            Ok(Announced {
                axis: axis.into(),
                second_axis: second_axis.filter(|_| version >= 2).map(Into::into),
                trigger: trigger.into(),
                frames: frame_source.map(Into::into),
            })
        }
        Ok(DriverMessage::Error { code, detail, .. }) => Err(CaptureError::new(
            code.into(),
            format!("the driver reported {}: {detail}", code.name()),
        )),
        Ok(_) => Err(CaptureError::new(
            ErrorKind::Protocol,
            "the first message was not a hello",
        )),
        Err(RecvTimeoutError::Timeout) => Err(CaptureError::new(
            ErrorKind::Timeout,
            format!("the driver did not answer hello within {timeout:?}"),
        )),
        Err(RecvTimeoutError::Disconnected) => {
            let (broken, end) = {
                let state = host.link.state();
                (state.broken.clone(), state.end.clone())
            };
            match (broken, end) {
                (Some(e), _) if e.kind == ErrorKind::Protocol => Err(e),
                (_, Some(end)) => Err(CaptureError::new(
                    ErrorKind::NotConnected,
                    host.link.with_diagnostics(format!(
                        "the driver stopped before answering hello ({end})"
                    )),
                )),
                _ => Err(CaptureError::new(
                    ErrorKind::NotConnected,
                    "the driver stopped before answering hello",
                )),
            }
        }
    }
}

/// Starts `program`, the file the confirmation vouched for, and connects.
fn connect(config: &Config, program: &Path, ctx: &OpenContext) -> Result<Rig, CaptureError> {
    let mut command = Command::new(program);
    command
        .args(launch_args(config))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = &config.working_dir {
        command.current_dir(dir);
    }
    let mut child = command.spawn().map_err(|e| spawn_error(config, &e))?;
    let stdin = child.stdin.take().expect("stdin is piped");
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let link = Arc::new(Link {
        state: Mutex::new(State::default()),
        frame_ready: Condvar::new(),
        child: Mutex::new(child),
    });
    let host = Arc::new(Host {
        link: Arc::clone(&link),
        stdin: Mutex::new(Some(stdin)),
        config: config.clone(),
    });
    let (first_tx, first_rx) = mpsc::channel();
    {
        let link = Arc::clone(&link);
        thread::Builder::new()
            .name("driver-stdout".into())
            .spawn(move || read_loop(&link, stdout, first_tx))
            .expect("the OS starts a thread");
    }
    {
        let link = Arc::clone(&link);
        thread::Builder::new()
            .name("driver-stderr".into())
            .spawn(move || read_stderr(&link, stderr))
            .expect("the OS starts a thread");
    }
    let announced = match handshake(&host, &first_rx, ctx) {
        Ok(announced) => announced,
        Err(e) => {
            link.kill();
            return Err(e);
        }
    };
    Ok(Rig {
        axis: Arc::new(ProxyAxis {
            host: Arc::clone(&host),
            caps: announced.axis,
            selector: None,
        }),
        second_axis: announced.second_axis.map(|caps| {
            Arc::new(ProxyAxis {
                host: Arc::clone(&host),
                caps,
                selector: Some(AxisSelector::Second),
            }) as Arc<dyn Axis>
        }),
        trigger: Arc::new(ProxyTrigger {
            host: Arc::clone(&host),
            caps: announced.trigger,
        }),
        frames: announced.frames.map(|caps| {
            Arc::new(ProxyFrames {
                host: Arc::clone(&host),
                caps,
            }) as Arc<dyn FrameSource>
        }),
    })
}

/// Runs the driver named by the settings and connects to it. Settings: `command`
/// (required), `args` (array of text), `working_dir`, `description` (the
/// driver's description file, when it is not `<command>.settings.json`),
/// `driver` (a table of the driver's own settings, passed as `--<id>=<value>`
/// after `args`; checked against the description file when there is one), and
/// timeouts in seconds with defaults: `handshake_timeout_s` (5),
/// `reply_timeout_s` (5, position and frame source), `move_timeout_s` (120),
/// `fire_timeout_s` (30), `stop_timeout_s` (2, for a stop acknowledgement) and
/// `quit_grace_s` (1, for an exit after `quit`); a driver that misses either of
/// the last two is killed.
pub(crate) fn open(settings: &toml::Table, ctx: &OpenContext) -> Result<Rig, OpenError> {
    let config = parse_settings(settings)?;
    check_driver_values(&config, search_path().as_deref())?;
    let identity = DriverIdentity::of(&config.command, config.working_dir.as_deref())
        .map_err(|e| spawn_error(&config, &e))?;
    let confirmed = match ctx.confirmed_drivers {
        Some(list) => ConfirmedDrivers::new(list)
            .contains(&identity)
            .map_err(|e| CaptureError::new(ErrorKind::NotConnected, e.to_string()))?,
        None => false,
    };
    if !confirmed {
        return Err(OpenError::UnconfirmedDriver {
            path: identity.path,
            hash: identity.blake3,
        });
    }
    Ok(connect(&config, &identity.path, ctx)?)
}
