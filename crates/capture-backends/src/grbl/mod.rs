// SPDX-License-Identifier: GPL-3.0-or-later
//! A GRBL 1.1 controller over a serial line. `ok` acknowledges a buffered
//! line, so a move is done once a planner-empty dwell is acknowledged and a
//! status report shows `Idle`. Only a board confirms the nominal values here:
//! the boot time, the dwell granularity, the report precision, the real-time
//! bytes in motion, the homing origin.

mod protocol;

#[cfg(test)]
mod scripted;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use focusforge_capture::sequencer::Rig;
use focusforge_capture::{
    Axis, AxisCapabilities, CaptureError, ErrorKind, Trigger, TriggerCapabilities,
};
use protocol::{BARRIER, Machine, Reply, Status, machine, move_line, parse_reply};

use crate::OpenError;
use crate::rows::{self, KindSettings};

/// How long one serial read blocks, so a waiting move notices a stop.
const POLL: Duration = Duration::from_millis(20);

/// Real-time bytes: feed hold and soft reset.
const FEED_HOLD: u8 = b'!';
const SOFT_RESET: u8 = 0x18;

/// The controller output that carries the camera pulse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Output {
    Coolant,
    Spindle,
}

#[derive(Debug, Clone)]
pub(crate) struct Config {
    pub port: String,
    pub baud: u32,
    pub axis: char,
    pub output: Option<Output>,
    /// The camera pulse length, rounded by the controller to its dwell
    /// granularity (a nominal 50 ms).
    pub pulse_ms: u64,
    /// How long the startup banner and every short reply may take. A board that
    /// resets when the port opens boots in a nominal 2 s, which the 3 s default
    /// covers.
    pub banner_timeout: Duration,
    pub motion_timeout: Duration,
    pub home_on_connect: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: String::new(),
            baud: 115_200,
            axis: 'Z',
            output: None,
            pulse_ms: 100,
            banner_timeout: Duration::from_secs(3),
            motion_timeout: Duration::from_secs(60),
            home_on_connect: false,
        }
    }
}

type Tx = Mutex<Box<dyn Write + Send>>;

fn write_error(error: io::Error) -> CaptureError {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => CaptureError::new(
            ErrorKind::Timeout,
            format!("the controller link did not take the command in time: {error}"),
        ),
        _ => CaptureError::new(
            ErrorKind::NotConnected,
            format!("the controller link was lost: {error}"),
        ),
    }
}

fn send(tx: &Tx, bytes: &[u8]) -> Result<(), CaptureError> {
    let mut tx = tx.lock().expect("the write lock is never poisoned");
    tx.write_all(bytes)
        .and_then(|()| tx.flush())
        .map_err(write_error)
}

fn send_line(tx: &Tx, text: &str) -> Result<(), CaptureError> {
    send(tx, format!("{text}\n").as_bytes())
}

fn refused(detail: String) -> CaptureError {
    CaptureError::new(ErrorKind::RefusedMove, detail)
}

fn stopped() -> CaptureError {
    CaptureError::new(ErrorKind::Stopped, "the move was stopped")
}

/// The read half: complete lines out of a byte stream that times out.
struct Link {
    rx: Box<dyn Read + Send>,
    buf: Vec<u8>,
    axis: usize,
}

impl Link {
    /// The next non-empty line; `None` once `abort` holds with no line buffered.
    fn line(
        &mut self,
        deadline: Instant,
        what: &str,
        abort: &dyn Fn() -> bool,
    ) -> Result<Option<String>, CaptureError> {
        loop {
            if let Some(end) = self.buf.iter().position(|b| *b == b'\n') {
                let raw: Vec<u8> = self.buf.drain(..=end).collect();
                let text = String::from_utf8_lossy(&raw).trim().to_string();
                if !text.is_empty() {
                    return Ok(Some(text));
                }
                continue;
            }
            if abort() {
                return Ok(None);
            }
            if Instant::now() >= deadline {
                return Err(CaptureError::new(
                    ErrorKind::Timeout,
                    format!("no reply from the controller while waiting for {what}"),
                ));
            }
            let mut chunk = [0u8; 256];
            match self.rx.read(&mut chunk) {
                Ok(0) => {
                    return Err(CaptureError::new(
                        ErrorKind::NotConnected,
                        format!("the controller closed the link while waiting for {what}"),
                    ));
                }
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => {
                    return Err(CaptureError::new(
                        ErrorKind::NotConnected,
                        format!("the controller link was lost: {e}"),
                    ));
                }
            }
        }
    }

    fn reply(
        &mut self,
        deadline: Instant,
        what: &str,
        abort: &dyn Fn() -> bool,
    ) -> Result<Option<Reply>, CaptureError> {
        match self.line(deadline, what, abort)? {
            Some(text) => parse_reply(&text, self.axis).map(Some),
            None => Ok(None),
        }
    }

    /// Waits for the acknowledgement of one line; `false` when `abort` ended
    /// the wait. An `error:N` or `ALARM:N` in its place is a refusal.
    fn ok(
        &mut self,
        deadline: Instant,
        what: &str,
        abort: &dyn Fn() -> bool,
    ) -> Result<bool, CaptureError> {
        loop {
            let failure = match self.reply(deadline, what, abort)? {
                None => return Ok(false),
                Some(Reply::Ok) => return Ok(true),
                Some(Reply::Error(n)) => format!("error:{n}"),
                Some(Reply::Alarm(n)) => format!("ALARM:{n}"),
                Some(Reply::Banner(_)) => "a controller restart".to_string(),
                Some(_) => continue,
            };
            if abort() {
                return Ok(false);
            }
            return Err(refused(format!("{failure} while waiting for {what}")));
        }
    }

    /// Requests a status report and returns the first one that arrives,
    /// whatever else is still queued ahead of it.
    fn status(
        &mut self,
        tx: &Tx,
        deadline: Instant,
        abort: &dyn Fn() -> bool,
    ) -> Result<Option<Status>, CaptureError> {
        send(tx, b"?")?;
        loop {
            match self.reply(deadline, "a status report", abort)? {
                None => return Ok(None),
                Some(Reply::Status(status)) => return Ok(Some(status)),
                Some(_) => {}
            }
        }
    }
}

fn alarmed(cause: &str) -> CaptureError {
    refused(format!(
        "the controller is in ALARM {cause}; run its homing cycle (`$H`) or clear the alarm \
         with the controller's own tooling, then reconnect"
    ))
}

/// Waits for the startup banner, waking a board that did not reset when the
/// port opened with one soft reset.
fn banner(link: &mut Link, tx: &Tx, config: &Config) -> Result<(), CaptureError> {
    for wake in [false, true] {
        if wake {
            send(tx, &[SOFT_RESET])?;
        }
        let deadline = Instant::now() + config.banner_timeout;
        loop {
            let text = match link.line(deadline, "the startup banner", &|| false) {
                Err(e) if e.kind == ErrorKind::Timeout => break,
                other => other?.expect("a wait without abort ends in a line or an error"),
            };
            match parse_reply(&text, link.axis) {
                Ok(Reply::Banner(version)) if version.starts_with("1.1") => return Ok(()),
                Ok(Reply::Banner(version)) => {
                    return Err(CaptureError::new(
                        ErrorKind::Protocol,
                        format!("GRBL {version} is not supported; only GRBL 1.1 is"),
                    ));
                }
                Ok(Reply::Ok | Reply::Error(_) | Reply::Alarm(_) | Reply::Message) => {}
                _ => {
                    return Err(CaptureError::new(
                        ErrorKind::Protocol,
                        format!("not a GRBL banner: `{text}`"),
                    ));
                }
            }
        }
    }
    Err(CaptureError::new(
        ErrorKind::Timeout,
        format!(
            "no GRBL banner within {:?}; check the port, the baud rate and the cable",
            config.banner_timeout
        ),
    ))
}

fn axis_index(letter: char) -> usize {
    "XYZ"
        .find(letter)
        .expect("the axis letter is one of X, Y, Z")
}

struct Shared {
    rx: Mutex<Link>,
    tx: Tx,
    /// The focus axis in nanometres, `None` until a status report restores it.
    position: Mutex<Option<i64>>,
    stop_epoch: AtomicU64,
    config: Config,
    machine: Machine,
    /// On, dwell, off and barrier lines of one pulse; `None` without an output.
    pulse: Option<[String; 4]>,
}

/// Connects over a read and a write half of one link: banner, `$I`, `$$`, a
/// first status report. Nothing is written to the controller's settings and
/// no alarm is unlocked with `$X`.
pub(crate) fn connect(
    rx: Box<dyn Read + Send>,
    tx: Box<dyn Write + Send>,
    config: &Config,
) -> Result<Rig, CaptureError> {
    let axis = axis_index(config.axis);
    let mut link = Link {
        rx,
        buf: Vec::new(),
        axis,
    };
    let tx: Tx = Mutex::new(tx);
    banner(&mut link, &tx, config)?;
    let reply_by = || Instant::now() + config.banner_timeout;
    let never = || false;
    send_line(&tx, "$I")?;
    link.ok(reply_by(), "the build info", &never)?;
    send_line(&tx, "$$")?;
    let mut settings = BTreeMap::new();
    let deadline = reply_by();
    loop {
        match link.reply(deadline, "the settings", &never)? {
            Some(Reply::Setting(n, v)) => {
                settings.insert(n, v);
            }
            Some(Reply::Ok) => break,
            Some(Reply::Error(n)) => return Err(refused(format!("error:{n} in reply to `$$`"))),
            _ => {}
        }
    }
    let machine = machine(&settings, axis)?;
    let pulse = match config.output {
        None => None,
        Some(Output::Coolant) => Some(("M8".to_string(), "M9")),
        Some(Output::Spindle) => {
            if machine.laser {
                return Err(CaptureError::new(
                    ErrorKind::Unsupported,
                    "the controller is in laser mode (`$32=1`), where the spindle output cannot \
                     carry a pulse; use the coolant output",
                ));
            }
            let max = machine.spindle_max.ok_or_else(|| {
                CaptureError::new(
                    ErrorKind::Protocol,
                    "the controller reports no usable `$30`",
                )
            })?;
            Some((format!("M3 S{max}"), "M5"))
        }
    }
    .map(|(on, off)| {
        let dwell = format!("G4 P{}", config.pulse_ms as f64 / 1000.0);
        [on, dwell, off.to_string(), BARRIER.to_string()]
    });

    let mut status = link
        .status(&tx, reply_by(), &never)?
        .expect("a wait without abort ends in a report or an error");
    if status.state == "Alarm" && config.home_on_connect && machine.homing() {
        send_line(&tx, "$H")?;
        link.ok(
            Instant::now() + config.motion_timeout,
            "the homing cycle",
            &never,
        )?;
        status = link
            .status(&tx, reply_by(), &never)?
            .expect("a wait without abort ends in a report or an error");
    }
    if status.state == "Alarm" {
        return Err(alarmed("at connect"));
    }
    let shared = Arc::new(Shared {
        rx: Mutex::new(link),
        tx,
        position: Mutex::new(Some(status.position_nm)),
        stop_epoch: AtomicU64::new(0),
        config: config.clone(),
        machine,
        pulse,
    });
    Ok(Rig {
        axis: Arc::new(ReadAxis(Arc::clone(&shared))),
        second_axis: None,
        trigger: Arc::new(PulseTrigger(shared)),
        frames: None,
    })
}

impl Shared {
    fn link(&self) -> MutexGuard<'_, Link> {
        self.rx.lock().expect("the read lock is never poisoned")
    }

    fn cached(&self) -> MutexGuard<'_, Option<i64>> {
        self.position
            .lock()
            .expect("the position lock is never poisoned")
    }

    fn epoch(&self) -> u64 {
        self.stop_epoch.load(Ordering::SeqCst)
    }

    /// A stop written after `epoch` was taken ends every wait that holds it.
    fn aborted(&self, epoch: u64) -> bool {
        self.epoch() != epoch
    }

    fn reply_by(&self) -> Instant {
        Instant::now() + self.config.banner_timeout
    }

    /// Stores a position unless a stop came after `epoch`.
    fn remember(&self, epoch: u64, position_nm: i64) {
        let mut cached = self.cached();
        if !self.aborted(epoch) {
            *cached = Some(position_nm);
        }
    }

    /// The position from a fresh status report; refused while the controller
    /// is in `Alarm`.
    fn refresh(&self, link: &mut Link, epoch: u64) -> Result<i64, CaptureError> {
        let status = link
            .status(&self.tx, self.reply_by(), &|| self.aborted(epoch))?
            .ok_or_else(stopped)?;
        if status.state == "Alarm" {
            return Err(alarmed("and its position is unknown"));
        }
        self.remember(epoch, status.position_nm);
        Ok(status.position_nm)
    }

    /// After a stop: reads to the banner the reset prints, so the link stays
    /// in step, then reports the move as stopped.
    fn after_stop(&self, link: &mut Link) -> CaptureError {
        let deadline = self.reply_by();
        while let Ok(Some(reply)) = link.reply(deadline, "the reset banner", &|| false) {
            if matches!(reply, Reply::Banner(_)) {
                break;
            }
        }
        stopped()
    }

    fn travel(&self, link: &mut Link, epoch: u64, target_nm: i64) -> Result<(), CaptureError> {
        if self.cached().is_none() {
            self.refresh(link, epoch)?;
        }
        let abort = || self.aborted(epoch);
        let deadline = Instant::now() + self.config.motion_timeout;
        send_line(&self.tx, &move_line(self.config.axis, target_nm))?;
        send_line(&self.tx, BARRIER)?;
        for what in ["the move", "the end of the move"] {
            if !link.ok(deadline, what, &abort)? {
                return Err(self.after_stop(link));
            }
        }
        let status = link
            .status(&self.tx, self.reply_by(), &abort)?
            .ok_or_else(|| self.after_stop(link))?;
        if status.state != "Idle" {
            return Err(refused(format!(
                "the controller reports {} after the move",
                status.state
            )));
        }
        if status.position_nm.abs_diff(target_nm) > self.machine.tolerance_nm() {
            return Err(refused(format!(
                "the axis stands at {} nm after a move to {target_nm} nm",
                status.position_nm
            )));
        }
        self.remember(epoch, status.position_nm);
        Ok(())
    }
}

/// An axis the controller reports on: positions come from status reports. A
/// stop is a feed hold then a soft reset, which leaves the position unknown
/// until the next report.
struct ReadAxis(Arc<Shared>);

impl Axis for ReadAxis {
    fn capabilities(&self) -> AxisCapabilities {
        self.0.machine.capabilities()
    }

    fn move_to(&self, target_nm: i64) -> Result<(), CaptureError> {
        let shared = &*self.0;
        let mut link = shared.link();
        let epoch = shared.epoch();
        let result = shared.travel(&mut link, epoch, target_nm);
        if result.is_err() {
            *shared.cached() = None;
        }
        result
    }

    fn position(&self) -> Result<i64, CaptureError> {
        let shared = &*self.0;
        let known = *shared.cached();
        if let Some(position_nm) = known {
            return Ok(position_nm);
        }
        let mut link = shared.link();
        let epoch = shared.epoch();
        shared.refresh(&mut link, epoch)
    }

    fn stop(&self) -> Result<(), CaptureError> {
        let shared = &*self.0;
        {
            let mut cached = shared.cached();
            *cached = None;
            shared.stop_epoch.fetch_add(1, Ordering::SeqCst);
        }
        let hold = send(&shared.tx, &[FEED_HOLD]);
        let reset = send(&shared.tx, &[SOFT_RESET]);
        hold.and(reset)
    }
}

/// A camera pulse on a controller output. A dwell is timed by the controller in
/// steps of a nominal 50 ms, so the pulse is the configured length rounded to
/// that granularity.
struct PulseTrigger(Arc<Shared>);

impl Trigger for PulseTrigger {
    fn capabilities(&self) -> TriggerCapabilities {
        TriggerCapabilities::default()
    }

    fn fire(&self) -> Result<(), CaptureError> {
        let shared = &*self.0;
        let Some(lines) = &shared.pulse else {
            return Err(CaptureError::new(
                ErrorKind::Unsupported,
                "no trigger output is configured; set `trigger_output` to coolant or spindle",
            ));
        };
        let mut link = shared.link();
        let epoch = shared.epoch();
        let abort = || shared.aborted(epoch);
        let deadline = Instant::now()
            + shared.config.motion_timeout
            + Duration::from_millis(shared.config.pulse_ms);
        for text in lines {
            send_line(&shared.tx, text)?;
        }
        for _ in lines {
            let acknowledged =
                link.ok(deadline, "the trigger pulse", &abort)
                    .map_err(|mut e| {
                        if e.kind == ErrorKind::RefusedMove {
                            e.kind = ErrorKind::TriggerFailed;
                        }
                        e
                    })?;
            if !acknowledged {
                return Err(shared.after_stop(&mut link));
            }
        }
        Ok(())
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

fn whole(key: &str, value: &toml::Value) -> Result<u64, OpenError> {
    value
        .as_integer()
        .and_then(|n| u64::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| bad(key, "expected a whole number above zero"))
}

fn seconds(key: &str, value: &toml::Value) -> Result<Duration, OpenError> {
    value
        .as_float()
        .or_else(|| value.as_integer().map(|i| i as f64))
        .filter(|n| *n > 0.0)
        .and_then(|n| Duration::try_from_secs_f64(n).ok())
        .ok_or_else(|| bad(key, "expected a finite number of seconds above zero"))
}

pub(crate) fn parse_settings(settings: &toml::Table) -> Result<Config, OpenError> {
    let mut config = Config::default();
    let mut port = None;
    for (key, value) in settings {
        match key.as_str() {
            "port" => port = Some(text(key, value)?.to_string()),
            "baud" => {
                config.baud = u32::try_from(whole(key, value)?)
                    .map_err(|_| bad(key, "expected a baud rate below 2^32"))?;
            }
            "axis" => {
                config.axis = match text(key, value)? {
                    "X" => 'X',
                    "Y" => 'Y',
                    "Z" => 'Z',
                    other => return Err(bad(key, format!("expected X, Y or Z, found `{other}`"))),
                };
            }
            "trigger_output" => {
                config.output = match text(key, value)? {
                    "coolant" => Some(Output::Coolant),
                    "spindle" => Some(Output::Spindle),
                    "none" => None,
                    other => {
                        return Err(bad(
                            key,
                            format!("expected coolant, spindle or none, found `{other}`"),
                        ));
                    }
                };
            }
            "pulse_ms" => config.pulse_ms = whole(key, value)?,
            "banner_timeout_s" => config.banner_timeout = seconds(key, value)?,
            "motion_timeout_s" => config.motion_timeout = seconds(key, value)?,
            "home_on_connect" => {
                config.home_on_connect = value.as_bool().ok_or_else(|| {
                    bad(
                        key,
                        format!("expected true or false, found {}", value.type_str()),
                    )
                })?;
            }
            _ => {
                return Err(bad(
                    key,
                    "unknown setting; known: port, baud, axis, trigger_output, pulse_ms, \
                     banner_timeout_s, motion_timeout_s, home_on_connect",
                ));
            }
        }
    }
    config.port = port
        .filter(|port| !port.is_empty())
        .ok_or_else(|| bad("port", "required: the serial device of the controller"))?;
    Ok(config)
}

/// The GRBL rows: the controller's own keys, and the rail's trigger keys.
pub(crate) fn settings() -> KindSettings {
    let defaults = Config::default();
    let mut kind = KindSettings::new("GRBL");
    kind.settings = vec![
        rows::device(
            "port",
            "Port",
            "The serial device of the controller.",
            false,
        ),
        rows::whole(
            "baud",
            "Baud rate",
            "The serial speed of the controller.",
            (1, i64::from(u32::MAX)),
            i64::from(defaults.baud),
        ),
        rows::choice(
            "axis",
            "Axis",
            "The controller axis the rail moves.",
            &[("X", "X"), ("Y", "Y"), ("Z", "Z")],
            &defaults.axis.to_string(),
        ),
        rows::advanced(rows::seconds(
            "banner_timeout_s",
            "Max wait for reply",
            "How long the startup banner and every short reply may take.",
            defaults.banner_timeout,
        )),
        rows::advanced(rows::seconds(
            "motion_timeout_s",
            "Max wait for move",
            "How long a move may take.",
            defaults.motion_timeout,
        )),
        rows::advanced(rows::flag(
            "home_on_connect",
            "Home when connecting",
            "Sends the homing command when the controller reports homing enabled.",
            defaults.home_on_connect,
        )),
    ];
    kind.trigger = vec![
        rows::choice(
            "trigger_output",
            "Shutter output",
            "The controller output that pulses the camera; none leaves it unset.",
            &[
                ("none", "None"),
                ("coolant", "Coolant"),
                ("spindle", "Spindle"),
            ],
            match defaults.output {
                None => "none",
                Some(Output::Coolant) => "coolant",
                Some(Output::Spindle) => "spindle",
            },
        ),
        rows::whole(
            "pulse_ms",
            "Shutter pulse (ms)",
            "The camera pulse length, rounded by the controller to its dwell granularity.",
            (1, 60_000),
            i64::try_from(defaults.pulse_ms).expect("a small pulse length"),
        ),
    ];
    kind
}

/// Opens the controller on a serial port. Settings: `port` (required), `baud`
/// (115200), `axis` (X, Y or Z; Z), `trigger_output` (coolant or spindle; none),
/// `pulse_ms` (100), `banner_timeout_s` (3: covers the nominal 2 s boot a board
/// makes when the port opens; also the limit for a short reply),
/// `motion_timeout_s` (60) and `home_on_connect` (false; sends `$H` only when
/// the controller reports homing enabled).
pub(crate) fn open(settings: &toml::Table) -> Result<Rig, OpenError> {
    let config = parse_settings(settings)?;
    let unopened = |what: &str, e: serialport::Error| {
        CaptureError::new(
            ErrorKind::NotConnected,
            format!("cannot {what} the controller at {}: {e}", config.port),
        )
    };
    let port = serialport::new(&config.port, config.baud)
        .data_bits(serialport::DataBits::Eight)
        .parity(serialport::Parity::None)
        .stop_bits(serialport::StopBits::One)
        .flow_control(serialport::FlowControl::None)
        .timeout(POLL)
        .open()
        .map_err(|e| unopened("open", e))?;
    let writer = port.try_clone().map_err(|e| unopened("share", e))?;
    Ok(connect(port, writer, &config)?)
}
