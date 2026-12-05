// SPDX-License-Identifier: GPL-3.0-or-later
//! The WeMacro rail over a byte link: one 12-byte frame per command, a 3-byte
//! status frame (`5A A5 F5`, `F6`, `F7`) when a move, a stop or a shot ends, and
//! a position counted from the pulses sent. The values below are measured on a
//! rail; nominal, and marked so, are only the minimum step, the travel ends and
//! the release of a camera through the rail.

mod bluetooth;
mod protocol;

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use focusforge_capture::sequencer::Rig;
use focusforge_capture::{
    AxisCapabilities, CaptureError, ErrorKind, Provenance, TriggerCapabilities,
};
use protocol::{FIRE, STOP, Scale, Status, StatusReader, move_frame};

use crate::rows::{self, KindSettings};
use crate::{DeviceList, OpenError, devices};

/// Line settings: 9600 baud, 8 data bits, no parity, one stop bit, no flow
/// control.
const BAUD: u32 = 9600;

/// How long one write may block before it fails as a timeout, and how long a
/// read waits before the status reader checks its rig; 12 bytes at 9600 baud
/// take about 12.5 ms.
const WRITE_TIMEOUT: Duration = Duration::from_millis(250);

/// The controller's USB bridge (vendor, product): an FTDI FT232R. A controller
/// behind another bridge needs `port` set.
const USB_ID: (u16, u16) = (0x0403, 0x6001);

/// Pulses per millimetre of travel: a 1 mm move measures within ±0.01 mm.
const DEFAULT_PULSES_PER_MM: f64 = 6400.0;

/// Speed in millimetres per second that the move watchdog is based on. At the
/// controller's stored settings the rail moves about 0.23 mm/s, so a move ends
/// on its status well before the watchdog.
const DEFAULT_SPEED_MM_S: f64 = 0.211;

/// Calibration of one rail.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Config {
    pub scale: Scale,
    pub speed_mm_s: f64,
    /// How long a status may lag behind the moment it is due.
    pub grace: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            scale: Scale {
                pulses_per_mm: DEFAULT_PULSES_PER_MM,
            },
            speed_mm_s: DEFAULT_SPEED_MM_S,
            grace: Duration::from_secs(2),
        }
    }
}

impl Config {
    /// At 6400 pulses per mm: a step of 156 250 pm, no step below 157 nm (one
    /// pulse, nominally the smallest reliable step), speed fixed at
    /// `speed_mm_s`, no travel limits (the rail's ends are unreported; nominal)
    /// and no backlash, no burst, position counted.
    fn axis_capabilities(&self) -> AxisCapabilities {
        let speed = (self.speed_mm_s * 1e6).round() as u64;
        AxisCapabilities {
            resolution_pm: Some((1e9 / self.scale.pulses_per_mm).round() as u64),
            min_step_nm: Some((1e6 / self.scale.pulses_per_mm).ceil() as u64),
            speed_range_nm_per_s: Some((speed, speed)),
            provenance: Provenance::Counted,
            ..AxisCapabilities::default()
        }
    }

    fn pulses_per_s(&self) -> f64 {
        self.speed_mm_s * self.scale.pulses_per_mm
    }
}

struct State {
    /// Pulses from where the carriage stood at connect.
    pulses: i64,
    stop_epoch: u64,
    reader: StatusReader,
    /// Statuses received since the last command was written.
    statuses: VecDeque<Status>,
    /// Why the read side ended, once it has.
    lost: Option<String>,
}

struct Shared {
    link: Mutex<Box<dyn Write + Send>>,
    /// Held for a whole move or fire, so a command waits for the previous one's
    /// status: the controller appends a move sent during a move.
    motion: Mutex<()>,
    state: Mutex<State>,
    changed: Condvar,
    config: Config,
}

fn lost_link(detail: &str) -> CaptureError {
    CaptureError::new(
        ErrorKind::NotConnected,
        format!("the controller link was lost: {detail}"),
    )
}

fn link_error(error: io::Error) -> CaptureError {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => CaptureError::new(
            ErrorKind::Timeout,
            format!("the controller link did not take the command in time: {error}"),
        ),
        _ => lost_link(&error.to_string()),
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("the state lock is never poisoned")
    }

    fn link(&self) -> MutexGuard<'_, Box<dyn Write + Send>> {
        self.link.lock().expect("the link lock is never poisoned")
    }

    fn motion(&self) -> MutexGuard<'_, ()> {
        self.motion
            .lock()
            .expect("the motion lock is never poisoned")
    }

    /// Waits until `done` holds, the read side is lost or `deadline` passes.
    fn wait_until<'a>(
        &'a self,
        mut state: MutexGuard<'a, State>,
        deadline: Instant,
        done: impl Fn(&State) -> bool,
    ) -> MutexGuard<'a, State> {
        loop {
            let now = Instant::now();
            if done(&state) || state.lost.is_some() || now >= deadline {
                return state;
            }
            state = self
                .changed
                .wait_timeout(state, deadline - now)
                .expect("the state lock is never poisoned")
                .0;
        }
    }

    /// Writes one frame and returns the stop epoch right after it left, so a
    /// stop written later is the only thing that changes it. Statuses received
    /// before the frame are discarded, so none of them ends this command.
    fn command(&self, frame: &[u8; 12]) -> Result<u64, CaptureError> {
        let mut link = self.link();
        {
            let mut state = self.state();
            if let Some(lost) = &state.lost {
                return Err(lost_link(lost));
            }
            state.statuses.clear();
        }
        link.write_all(frame)
            .and_then(|()| link.flush())
            .map_err(link_error)?;
        Ok(self.state().stop_epoch)
    }
}

/// Connects over `link`, writing nothing: the controller needs no handshake,
/// and the carriage's place at this moment is position 0. The transport hands
/// what it receives from the controller to the returned feed.
pub(crate) fn connect(link: Box<dyn Write + Send>, config: Config) -> (Rig, StatusFeed) {
    let shared = Arc::new(Shared {
        link: Mutex::new(link),
        motion: Mutex::new(()),
        state: Mutex::new(State {
            pulses: 0,
            stop_epoch: 0,
            reader: StatusReader::default(),
            statuses: VecDeque::new(),
            lost: None,
        }),
        changed: Condvar::new(),
        config,
    });
    let feed = StatusFeed(Arc::downgrade(&shared));
    let rig = Rig {
        axis: Arc::new(CountedAxis(Arc::clone(&shared))),
        second_axis: None,
        trigger: Arc::new(RequestTrigger(shared)),
        frames: None,
    };
    (rig, feed)
}

/// Where a transport hands the bytes it receives from the controller.
#[derive(Clone)]
pub(crate) struct StatusFeed(Weak<Shared>);

impl StatusFeed {
    /// Reads `bytes` into the rig's statuses; false once the rig is gone.
    pub(crate) fn receive(&self, bytes: &[u8]) -> bool {
        let Some(shared) = self.0.upgrade() else {
            return false;
        };
        let mut state = shared.state();
        for &byte in bytes {
            if let Some(status) = state.reader.push(byte) {
                state.statuses.push_back(status);
            }
        }
        drop(state);
        shared.changed.notify_all();
        true
    }

    /// Ends the read side: every waiting and later command fails as a lost link.
    pub(crate) fn lost(&self, error: io::Error) {
        if let Some(shared) = self.0.upgrade() {
            shared.state().lost.get_or_insert(error.to_string());
            shared.changed.notify_all();
        }
    }
}

/// Reads the controller's bytes into `feed` until the link ends or the rig is
/// dropped. A read that times out only checks that the rig still exists.
pub(crate) fn pump(mut reader: impl Read, feed: StatusFeed) {
    let mut buf = [0; 64];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return feed.lost(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                if !feed.receive(&buf[..n]) {
                    return;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                if !feed.receive(&[]) {
                    return;
                }
            }
            Err(e) => return feed.lost(e),
        }
    }
}

/// A rail that takes relative moves only: one frame per move, ended by `F5`
/// (forward) or `F6` (backward), position the sum of the pulses commanded. A
/// stop breaks a move off with `F6` and leaves a time-proportional estimate. A
/// move sent during a move is appended, an unplugged controller finishes its
/// move, and a truncated frame is dropped, so its move ends in the watchdog.
struct CountedAxis(Arc<Shared>);

impl focusforge_capture::Axis for CountedAxis {
    fn capabilities(&self) -> AxisCapabilities {
        self.0.config.axis_capabilities()
    }

    fn move_to(&self, target_nm: i64) -> Result<(), CaptureError> {
        let shared = &*self.0;
        let _motion = shared.motion();
        let (from, target) = (
            shared.state().pulses,
            shared.config.scale.nm_to_pulses(target_nm),
        );
        let delta = target - from;
        if delta == 0 {
            return Ok(());
        }
        let frame = move_frame(delta)
            .map_err(|e| CaptureError::new(ErrorKind::RefusedMove, e.to_string()))?;
        let epoch = shared.command(&frame)?;
        let began = Instant::now();
        let distance = delta.unsigned_abs();
        let travel = Duration::from_secs_f64(distance as f64 / shared.config.pulses_per_s());
        let watchdog = travel.mul_f64(1.5) + shared.config.grace;
        let done = if delta > 0 {
            Status::ForwardDone
        } else {
            Status::BackwardDone
        };
        // `F6` to a forward move means a stop broke it off.
        let broken_off = |s: &State| {
            s.stop_epoch != epoch || (delta > 0 && s.statuses.contains(&Status::BackwardDone))
        };
        let mut state = shared.wait_until(shared.state(), began + watchdog, |s| {
            broken_off(s) || s.statuses.contains(&done)
        });
        if let Some(lost) = &state.lost {
            return Err(lost_link(lost));
        }
        if broken_off(&state) {
            let deadline = Instant::now() + shared.config.grace;
            state = shared.wait_until(state, deadline, |s| {
                s.statuses.contains(&Status::BackwardDone)
            });
            let moved = ((began.elapsed().as_secs_f64() * shared.config.pulses_per_s()) as u64)
                .min(distance);
            state.pulses = from + delta.signum() * moved as i64;
            return Err(CaptureError::new(
                ErrorKind::Stopped,
                "the move was stopped",
            ));
        }
        if state.statuses.contains(&done) {
            state.pulses = target;
            return Ok(());
        }
        drop(state);
        // A rail still moving would append the next move to this one.
        let mut link = shared.link();
        let _ = link.write_all(&STOP).and_then(|()| link.flush());
        Err(CaptureError::new(
            ErrorKind::Timeout,
            format!(
                "the controller did not report the end of the move within {:.1} s",
                watchdog.as_secs_f64()
            ),
        ))
    }

    fn position(&self) -> Result<i64, CaptureError> {
        Ok(self.0.config.scale.pulses_to_nm(self.0.state().pulses))
    }

    fn stop(&self) -> Result<(), CaptureError> {
        let shared = &*self.0;
        let mut link = shared.link();
        let sent = link.write_all(&STOP).and_then(|()| link.flush());
        // A stop that never reached the controller still ends the wait.
        shared.state().stop_epoch += 1;
        shared.changed.notify_all();
        sent.map_err(link_error)
    }
}

/// Fires the camera through the controller's shutter port: the controller
/// confirms each request with `F7` and reports no exposure end. That a camera
/// on the port releases once per request is nominal.
struct RequestTrigger(Arc<Shared>);

impl focusforge_capture::Trigger for RequestTrigger {
    fn capabilities(&self) -> TriggerCapabilities {
        TriggerCapabilities {
            min_interval: None,
            exposure_end_known: false,
        }
    }

    fn fire(&self) -> Result<(), CaptureError> {
        let shared = &*self.0;
        let _motion = shared.motion();
        let epoch = shared.command(&FIRE)?;
        let deadline = Instant::now() + shared.config.grace;
        let state = shared.wait_until(shared.state(), deadline, |s| {
            s.statuses.contains(&Status::ShotTaken) || s.stop_epoch != epoch
        });
        if let Some(lost) = &state.lost {
            Err(lost_link(lost))
        } else if state.statuses.contains(&Status::ShotTaken) {
            Ok(())
        } else if state.stop_epoch != epoch {
            Err(CaptureError::new(
                ErrorKind::Stopped,
                "the fire was stopped",
            ))
        } else {
            Err(CaptureError::new(
                ErrorKind::TriggerFailed,
                "the controller did not confirm the shot",
            ))
        }
    }
}

fn bad(key: &str, detail: impl Into<String>) -> OpenError {
    OpenError::Settings {
        key: key.to_string(),
        detail: detail.into(),
    }
}

fn positive(key: &str, value: &toml::Value) -> Result<f64, OpenError> {
    value
        .as_float()
        .or_else(|| value.as_integer().map(|i| i as f64))
        .filter(|n| n.is_finite() && *n > 0.0)
        .ok_or_else(|| bad(key, "expected a finite number above zero"))
}

/// How the controller is reached and, optionally, which one.
#[derive(Debug, PartialEq)]
enum Link {
    Usb { port: Option<String> },
    Bluetooth { device: Option<String> },
}

fn text(key: &str, value: &toml::Value) -> Result<String, OpenError> {
    value
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| bad(key, format!("expected text, found {}", value.type_str())))
}

/// A device the user named: text that is not empty, since only an absent key
/// leaves the choice to the backend.
fn device_text(key: &str, value: &toml::Value, default: &str) -> Result<String, OpenError> {
    let name = text(key, value)?;
    if name.is_empty() {
        return Err(bad(key, format!("empty; leave it out to use {default}")));
    }
    Ok(name)
}

fn parse_settings(settings: &toml::Table) -> Result<(Link, Config), OpenError> {
    let (mut port, mut device, mut bluetooth) = (None, None, false);
    let mut config = Config::default();
    for (key, value) in settings {
        match key.as_str() {
            "port" => port = Some(device_text(key, value, "the one FTDI FT232R bridge")?),
            "device" => device = Some(device_text(key, value, "the one named HC-08")?),
            "transport" => {
                bluetooth = match text(key, value)?.as_str() {
                    "usb" => false,
                    "bluetooth" => true,
                    other => {
                        return Err(bad(
                            key,
                            format!("unknown transport `{other}`; known: usb, bluetooth"),
                        ));
                    }
                }
            }
            "pulses_per_mm" => config.scale.pulses_per_mm = positive(key, value)?,
            "speed_mm_s" => config.speed_mm_s = positive(key, value)?,
            _ => {
                return Err(bad(
                    key,
                    "unknown setting; known: transport, port, device, pulses_per_mm, speed_mm_s",
                ));
            }
        }
    }
    let link = match (bluetooth, port, device) {
        (false, port, None) => Link::Usb { port },
        (false, _, Some(_)) => {
            return Err(bad(
                "device",
                "a Bluetooth address; set `transport = \"bluetooth\"` to use it",
            ));
        }
        (true, None, device) => Link::Bluetooth { device },
        (true, Some(_), _) => {
            return Err(bad(
                "port",
                "a USB serial device; the Bluetooth transport takes `device` instead",
            ));
        }
    };
    Ok((link, config))
}

pub(crate) fn check_settings(settings: &toml::Table) -> Result<(), OpenError> {
    parse_settings(settings).map(drop)
}

/// The WeMacro rows; the link key shown follows `transport` in `current`.
pub(crate) fn settings(current: &toml::Table) -> KindSettings {
    let defaults = Config::default();
    let mut kind = KindSettings::new("WeMacro");
    kind.settings.push(rows::choice(
        "transport",
        "Connection",
        "How the controller is reached.",
        &[("usb", "USB"), ("bluetooth", "Bluetooth")],
        "usb",
    ));
    kind.settings
        .push(if rows::names(current, "transport", "bluetooth") {
            rows::device(
                "device",
                "Device",
                "The controller's Bluetooth address; empty uses the one named HC-08.",
                true,
            )
        } else {
            rows::device(
                "port",
                "Port",
                "The serial device of the controller; empty uses the one FTDI FT232R bridge.",
                true,
            )
        });
    kind.settings.push(rows::real(
        "pulses_per_mm",
        "Motor steps per mm",
        "Pulses per millimetre of travel.",
        (1.0, 1_000_000.0, 1.0),
        defaults.scale.pulses_per_mm,
    ));
    kind.settings.push(rows::real(
        "speed_mm_s",
        "Speed (mm/s)",
        "The speed the move watchdog is based on.",
        (0.001, 100.0, 0.001),
        defaults.speed_mm_s,
    ));
    kind
}

/// The one candidate among `(port name, vendor ID, product ID)` triples.
pub(crate) fn pick_port(ports: &[(String, u16, u16)]) -> Result<String, OpenError> {
    let mut found = ports
        .iter()
        .filter(|(_, vid, pid)| (*vid, *pid) == USB_ID)
        .map(|(name, ..)| name.as_str());
    match (found.next(), found.next()) {
        (None, _) => Err(CaptureError::new(
            ErrorKind::NotConnected,
            "no WeMacro controller found on USB; plug it in or set `port` to its serial device",
        )
        .into()),
        (Some(only), None) => Ok(only.to_string()),
        (Some(first), Some(second)) => {
            let all: Vec<_> = [first, second].into_iter().chain(found).collect();
            Err(bad(
                "port",
                format!(
                    "several controllers found ({}); set `port` to one of them",
                    all.join(", ")
                ),
            ))
        }
    }
}

/// The USB serial ports, the controller's marked.
pub(crate) fn list_usb() -> Result<DeviceList, OpenError> {
    Ok(devices::usb_listing(
        &devices::usb_ports()?,
        Some(&pick_port),
    ))
}

/// The Bluetooth peripherals in range, the controller marked; `stop` ends the
/// search early.
pub(crate) fn list_bluetooth(stop: &AtomicBool) -> Result<DeviceList, OpenError> {
    bluetooth::list(stop)
}

/// Opens the controller: over USB a serial port, over Bluetooth a GATT
/// characteristic, both carrying the same frames. Settings: `transport`
/// (`usb`, the default, or `bluetooth`), `port` (USB: the serial device;
/// absent, the one FTDI FT232R bridge is used), `device`
/// (Bluetooth: the controller's address; absent, the one named `HC-08` is
/// used), `pulses_per_mm` and `speed_mm_s`.
pub(crate) fn open(settings: &toml::Table) -> Result<Rig, OpenError> {
    match parse_settings(settings)? {
        (Link::Usb { port }, config) => open_usb(port, config),
        (Link::Bluetooth { device }, config) => bluetooth::open(device.as_deref(), config),
    }
}

fn open_usb(port: Option<String>, config: Config) -> Result<Rig, OpenError> {
    let port = match port {
        Some(port) => port,
        None => pick_port(&devices::triples(&devices::usb_ports()?))?,
    };
    let cannot_open = |e: &dyn std::fmt::Display| {
        CaptureError::new(
            ErrorKind::NotConnected,
            format!("cannot open the controller at {port}: {e}"),
        )
    };
    let link = serialport::new(&port, BAUD)
        .data_bits(serialport::DataBits::Eight)
        .parity(serialport::Parity::None)
        .stop_bits(serialport::StopBits::One)
        .flow_control(serialport::FlowControl::None)
        .timeout(WRITE_TIMEOUT)
        .open()
        .map_err(|e| cannot_open(&e))?;
    let reader = link.try_clone().map_err(|e| cannot_open(&e))?;
    let (rig, feed) = connect(link, config);
    std::thread::Builder::new()
        .name("wemacro-status".into())
        .spawn(move || pump(reader, feed))
        .map_err(|e| cannot_open(&e))?;
    Ok(rig)
}

#[cfg(test)]
mod scripted {
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use focusforge_capture::sequencer::Rig;

    use super::protocol::Scale;
    use super::{Config, StatusFeed, connect};

    /// 6400 pulses per mm at `speed_mm_s`, with a 50 ms grace.
    pub(super) fn config(speed_mm_s: f64) -> Config {
        Config {
            scale: Scale {
                pulses_per_mm: 6400.0,
            },
            speed_mm_s,
            grace: Duration::from_millis(50),
        }
    }

    #[derive(Default)]
    struct RailState {
        feed: Option<StatusFeed>,
        unparsed: Vec<u8>,
        /// Opcodes of the moves not answered yet.
        held: Vec<u8>,
        hold_moves: bool,
        mute: bool,
        noise: Vec<u8>,
    }

    impl RailState {
        fn answer(&self, code: u8) {
            if self.mute {
                return;
            }
            if let Some(feed) = &self.feed {
                feed.receive(&self.noise);
                feed.receive(&[0x5A, 0xA5, code]);
            }
        }
    }

    /// Answers the frames written to it the way the rail does: `F5` to a
    /// forward move, `F6` to a backward one, `F7` to a fire, and `F6` to a stop
    /// while a move is unanswered. Clones share it.
    #[derive(Clone, Default)]
    pub(super) struct Rail(Arc<Mutex<RailState>>);

    impl Rail {
        pub(super) fn attach(&self, feed: StatusFeed) {
            self.0.lock().unwrap().feed = Some(feed);
        }

        /// Takes bytes as the controller receives them, in any chunking.
        pub(super) fn written(&self, bytes: &[u8]) {
            let mut rail = self.0.lock().unwrap();
            rail.unparsed.extend_from_slice(bytes);
            while rail.unparsed.len() >= 12 {
                let op = rail.unparsed[2];
                rail.unparsed.drain(..12);
                match op {
                    0x40 | 0x41 if rail.hold_moves => rail.held.push(op),
                    0x40 => rail.answer(0xF5),
                    0x41 => rail.answer(0xF6),
                    0x04 => rail.answer(0xF7),
                    0x20 if !rail.held.is_empty() => {
                        rail.held.clear();
                        rail.answer(0xF6);
                    }
                    _ => {}
                }
            }
        }

        /// Moves stay unanswered until a stop or [`Rail::release`].
        pub(super) fn hold_moves(&self) {
            self.0.lock().unwrap().hold_moves = true;
        }

        /// Answers the held moves and answers later ones at once.
        pub(super) fn release(&self) {
            let mut rail = self.0.lock().unwrap();
            rail.hold_moves = false;
            for op in std::mem::take(&mut rail.held) {
                rail.answer(if op == 0x40 { 0xF5 } else { 0xF6 });
            }
        }

        /// Nothing is answered.
        pub(super) fn mute(&self) {
            self.0.lock().unwrap().mute = true;
        }

        /// `bytes` arrive before every answer.
        pub(super) fn noise(&self, bytes: &[u8]) {
            self.0.lock().unwrap().noise = bytes.to_vec();
        }

        /// `bytes` arrive from the controller now, answered or not.
        pub(super) fn receive(&self, bytes: &[u8]) {
            let rail = self.0.lock().unwrap();
            rail.feed.as_ref().expect("attached").receive(bytes);
        }

        /// The read side of the link ends.
        pub(super) fn lose_read(&self) {
            let rail = self.0.lock().unwrap();
            let feed = rail.feed.as_ref().expect("attached");
            feed.lost(io::ErrorKind::BrokenPipe.into());
        }
    }

    #[derive(Default)]
    struct Inner {
        bytes: Vec<u8>,
        writes: usize,
        fail_write: Option<(usize, io::ErrorKind)>,
    }

    /// A link that records what is written, fails on demand and passes what it
    /// takes to its rail; clones share it.
    #[derive(Clone, Default)]
    pub(super) struct Wire {
        inner: Arc<Mutex<Inner>>,
        pub(super) rail: Rail,
    }

    impl Wire {
        pub(super) fn link(&self) -> Box<dyn Write + Send> {
            Box::new(self.clone())
        }

        /// A rig over this link whose statuses come from its rail.
        pub(super) fn connect(&self, config: Config) -> Rig {
            let (rig, feed) = connect(self.link(), config);
            self.rail.attach(feed);
            rig
        }

        pub(super) fn bytes(&self) -> Vec<u8> {
            self.inner.lock().unwrap().bytes.clone()
        }

        pub(super) fn frames(&self) -> Vec<[u8; 12]> {
            self.bytes()
                .chunks(12)
                .map(|c| c.try_into().expect("whole frames"))
                .collect()
        }

        /// Returns once `n` frames are on the wire.
        pub(super) fn await_frames(&self, n: usize) {
            while self.bytes().len() < 12 * n {
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        /// The `nth` write call (1-based) fails with `kind` and records nothing.
        pub(super) fn fail_write(&self, nth: usize, kind: io::ErrorKind) {
            self.inner.lock().unwrap().fail_write = Some((nth, kind));
        }
    }

    impl Write for Wire {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            {
                let mut inner = self.inner.lock().unwrap();
                inner.writes += 1;
                if let Some((nth, kind)) = inner.fail_write
                    && nth == inner.writes
                {
                    return Err(kind.into());
                }
                inner.bytes.extend_from_slice(buf);
            }
            self.rail.written(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod session {
    use super::scripted::{self, Wire};
    use super::*;

    fn rig(wire: &Wire, pulses_per_mm: f64) -> Rig {
        wire.connect(Config {
            scale: Scale { pulses_per_mm },
            ..scripted::config(1000.0)
        })
    }

    fn scripted_session(pulses_per_mm: f64, pulses: i64) -> (Vec<[u8; 12]>, Vec<i64>) {
        let wire = Wire::default();
        let rig = rig(&wire, pulses_per_mm);
        let _ = (rig.axis.capabilities(), rig.trigger.capabilities());
        assert!(wire.bytes().is_empty(), "connect writes nothing");
        let mut reported = Vec::new();
        rig.axis.move_to(1_000_000).unwrap();
        reported.push(rig.axis.position().unwrap());
        rig.trigger.fire().unwrap();
        rig.axis.move_to(0).unwrap();
        reported.push(rig.axis.position().unwrap());
        rig.trigger.fire().unwrap();
        rig.axis.stop().unwrap();
        let expected = vec![
            move_frame(pulses).unwrap(),
            FIRE,
            move_frame(-pulses).unwrap(),
            FIRE,
            STOP,
        ];
        assert_eq!(wire.frames(), expected);
        (wire.frames(), reported)
    }

    #[test]
    fn a_session_writes_move_fire_back_fire_stop_at_6400() {
        let (_, reported) = scripted_session(6400.0, 6400);
        assert_eq!(reported, [1_000_000, 0]);
    }

    #[test]
    fn a_session_writes_6000_pulse_frames_at_6000() {
        let (frames, reported) = scripted_session(6000.0, 6000);
        assert_eq!(frames[0][7..10], [0x00, 0x17, 0x70]);
        assert_eq!(reported, [1_000_000, 0]);
    }

    #[test]
    fn a_target_reports_the_pulse_it_reached() {
        for (pulses_per_mm, reported) in [(6400.0, 938), (6000.0, 1_000)] {
            let wire = Wire::default();
            let rig = rig(&wire, pulses_per_mm);
            rig.axis.move_to(1_000).unwrap();
            assert_eq!(rig.axis.position().unwrap(), reported, "{pulses_per_mm}");
            assert_eq!(wire.frames().len(), 1);
            assert_eq!(wire.frames()[0][7..10], [0, 0, 6]);
        }
    }

    #[test]
    fn a_zero_pulse_move_writes_nothing() {
        let wire = Wire::default();
        let rig = rig(&wire, 6400.0);
        rig.axis.move_to(0).unwrap();
        rig.axis.move_to(50).unwrap();
        assert!(wire.bytes().is_empty());
        assert_eq!(rig.axis.position().unwrap(), 0);
    }

    #[test]
    fn a_move_beyond_one_command_is_refused_before_any_byte() {
        let wire = Wire::default();
        let rig = rig(&wire, 6400.0);
        let err = rig.axis.move_to(3_000_000_000).unwrap_err();
        assert_eq!(err.kind, ErrorKind::RefusedMove);
        assert!(wire.bytes().is_empty());
        assert_eq!(rig.axis.position().unwrap(), 0);
    }
}

#[cfg(test)]
mod sequence {
    use super::scripted::{self, Wire};
    use super::*;
    use focusforge_capture::sequencer::{self, Event, RunControl, Settings};

    /// The moves and fires the sequencer should produce, as frames.
    fn expected_stream(moves_nm: &[Option<i64>]) -> Vec<[u8; 12]> {
        let scale = Scale {
            pulses_per_mm: 6400.0,
        };
        moves_nm
            .iter()
            .map(|m| m.map_or(FIRE, |nm| move_frame(scale.nm_to_pulses(nm)).unwrap()))
            .collect()
    }

    fn run_over_wire(targets: &[i64]) -> (Vec<[u8; 12]>, Vec<(i64, i64)>) {
        let wire = Wire::default();
        let rig = wire.connect(scripted::config(1000.0));
        let out = tempfile::tempdir().unwrap();
        let settings = Settings {
            settle: Duration::ZERO,
            prerun_nm: 500_000,
            post_shot: Duration::ZERO,
            frame_timeout: Duration::ZERO,
        };
        let control = RunControl::new(Arc::clone(&rig.axis));
        let mut shots = Vec::new();
        let summary = sequencer::run(&rig, targets, &settings, out.path(), false, &control, |e| {
            if let Event::Shot { record, .. } = e {
                shots.push((record.target_nm, record.reported_nm));
            }
        })
        .expect("the run completes");
        assert_eq!(summary.taken, 5);
        let log = std::fs::read_to_string(&summary.log).unwrap();
        assert_eq!(log.matches("counted").count(), 5, "{log}");
        (wire.frames(), shots)
    }

    #[test]
    fn an_ascending_run_sends_prerun_return_then_move_and_fire_per_target() {
        let targets = [0, 100_000, 200_000, 300_000, 400_000];
        let (frames, shots) = run_over_wire(&targets);
        let step = Some(100_000);
        // From 0: the prerun to -0.5 mm, the return to 0, then 0.1 mm per shot.
        let expected = expected_stream(&[
            Some(-500_000),
            Some(500_000),
            None,
            step,
            None,
            step,
            None,
            step,
            None,
            step,
            None,
        ]);
        assert_eq!(frames, expected);
        for (shot, target) in shots.iter().zip(targets) {
            assert_eq!(*shot, (target, target));
        }
        assert_eq!(shots.len(), 5);
    }

    #[test]
    fn a_descending_run_sends_prerun_return_then_move_and_fire_per_target() {
        let targets = [400_000, 300_000, 200_000, 100_000, 0];
        let (frames, shots) = run_over_wire(&targets);
        let step = Some(-100_000);
        // From 0: the prerun to 0.9 mm, the return to 0.4 mm, then -0.1 mm per shot.
        let expected = expected_stream(&[
            Some(900_000),
            Some(-500_000),
            None,
            step,
            None,
            step,
            None,
            step,
            None,
            step,
            None,
        ]);
        assert_eq!(frames, expected);
        for (shot, target) in shots.iter().zip(targets) {
            assert_eq!(*shot, (target, target));
        }
        assert_eq!(shots.len(), 5);
    }
}

#[cfg(test)]
mod errors {
    use super::scripted::{self, Wire};
    use super::*;

    fn rig(wire: &Wire, speed_mm_s: f64) -> Rig {
        wire.connect(scripted::config(speed_mm_s))
    }

    fn port(name: &str, vid: u16, pid: u16) -> (String, u16, u16) {
        (name.to_string(), vid, pid)
    }

    #[test]
    fn discovery_with_no_ports_or_a_foreign_one_finds_no_controller() {
        for ports in [
            vec![],
            vec![port("/dev/ttyUSB1", 0x10C4, 0xEA60)],
            vec![port("/dev/ttyUSB1", 0x1A86, 0x7523)],
        ] {
            let err = pick_port(&ports).unwrap_err();
            assert!(
                matches!(&err, OpenError::Device(e) if e.kind == ErrorKind::NotConnected),
                "{err}"
            );
            assert!(
                err.to_string().contains("no WeMacro controller found"),
                "{err}"
            );
        }
    }

    #[test]
    fn discovery_picks_the_ftdi_bridge_and_ignores_a_ch340() {
        let ports = [port("x", 0x1A86, 0x7523), port("a", 0x0403, 0x6001)];
        assert_eq!(pick_port(&ports).unwrap(), "a");
    }

    #[test]
    fn discovery_with_two_candidates_names_both_under_the_port_setting() {
        let ports = [
            port("/dev/ttyUSB0", 0x0403, 0x6001),
            port("/dev/ttyUSB1", 0x0403, 0x6001),
        ];
        let err = pick_port(&ports).unwrap_err();
        assert!(
            matches!(&err, OpenError::Settings { key, detail }
                if key == "port" && detail.contains("/dev/ttyUSB0") && detail.contains("/dev/ttyUSB1")),
            "{err}"
        );
    }

    #[test]
    fn a_port_that_does_not_exist_is_not_connected_and_named() {
        let table: toml::Table = toml::from_str("port = \"/dev/ttyNOSUCHPORT0\"").unwrap();
        let err = open(&table).err().expect("no such device");
        assert!(
            matches!(&err, OpenError::Device(e) if e.kind == ErrorKind::NotConnected),
            "{err}"
        );
        assert!(err.to_string().contains("/dev/ttyNOSUCHPORT0"), "{err}");
    }

    #[test]
    fn a_write_timeout_is_a_timeout_and_leaves_the_count() {
        let wire = Wire::default();
        wire.fail_write(1, io::ErrorKind::TimedOut);
        let rig = rig(&wire, 1000.0);
        let err = rig.axis.move_to(1_000_000).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Timeout);
        assert_eq!(rig.axis.position().unwrap(), 0);
        assert!(wire.bytes().is_empty());
    }

    #[test]
    fn a_link_lost_during_a_move_is_not_connected_and_fire_fails_the_same_way() {
        let wire = Wire::default();
        wire.rail.hold_moves();
        let rig = rig(&wire, 1000.0);
        let axis = Arc::clone(&rig.axis);
        let moving = std::thread::spawn(move || axis.move_to(1_000_000));
        wire.await_frames(1);
        wire.rail.lose_read();
        let err = moving.join().unwrap().unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotConnected);
        assert!(err.detail.contains("link was lost"), "{err}");
        let err = rig.trigger.fire().unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotConnected);
        assert!(err.detail.contains("link was lost"), "{err}");
    }

    #[test]
    fn a_stop_from_another_thread_ends_the_move_between_start_and_target() {
        let wire = Wire::default();
        wire.rail.hold_moves();
        // 0.5 mm/s: the 1 mm move is still in flight when the stop comes.
        let rig = rig(&wire, 0.5);
        let axis = Arc::clone(&rig.axis);
        let stopper = {
            let (wire, axis) = (wire.clone(), Arc::clone(&axis));
            std::thread::spawn(move || {
                wire.await_frames(1);
                std::thread::sleep(Duration::from_millis(50));
                axis.stop().unwrap();
            })
        };
        let err = axis.move_to(1_000_000).unwrap_err();
        stopper.join().unwrap();
        assert_eq!(err.kind, ErrorKind::Stopped);
        assert_eq!(wire.frames(), [move_frame(6400).unwrap(), STOP]);
        let at = axis.position().unwrap();
        assert!(0 < at && at < 1_000_000, "{at}");
    }
}

#[cfg(test)]
mod status {
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};

    use super::scripted::{self, Wire};
    use super::*;

    /// Long enough to show that a command has not returned.
    const A_WHILE: Duration = Duration::from_millis(100);

    /// `speed_mm_s` with a grace far beyond the test's waits.
    fn patient(speed_mm_s: f64) -> Config {
        Config {
            grace: Duration::from_secs(5),
            ..scripted::config(speed_mm_s)
        }
    }

    fn spawn_move(rig: &Rig, target_nm: i64) -> JoinHandle<Result<(), CaptureError>> {
        let axis = Arc::clone(&rig.axis);
        thread::spawn(move || axis.move_to(target_nm))
    }

    /// At a speed where elapsed time alone would call the move arrived and at
    /// one where it would not, the move returns only once its status comes.
    fn returns_only_on_its_status(target_nm: i64, frame: [u8; 12]) {
        for speed_mm_s in [1000.0, 0.5] {
            let wire = Wire::default();
            wire.rail.hold_moves();
            let rig = wire.connect(patient(speed_mm_s));
            let moving = spawn_move(&rig, target_nm);
            wire.await_frames(1);
            thread::sleep(A_WHILE);
            assert!(!moving.is_finished(), "{speed_mm_s} mm/s");
            wire.rail.release();
            moving.join().unwrap().unwrap();
            assert_eq!(wire.frames(), [frame]);
            assert_eq!(rig.axis.position().unwrap(), target_nm);
        }
    }

    #[test]
    fn a_forward_move_returns_on_f5_and_not_before() {
        returns_only_on_its_status(
            1_000_000,
            [0xA5, 0x5A, 0x40, 0, 0, 0, 0, 0x00, 0x19, 0x00, 0x10, 0x19],
        );
    }

    #[test]
    fn a_backward_move_returns_on_f6() {
        returns_only_on_its_status(
            -1_000_000,
            [0xA5, 0x5A, 0x41, 0, 0, 0, 0, 0x00, 0x19, 0x00, 0xD1, 0xD5],
        );
    }

    #[test]
    fn a_forward_move_answered_f6_without_a_stop_is_stopped() {
        let wire = Wire::default();
        wire.rail.hold_moves();
        let rig = wire.connect(patient(1000.0));
        let moving = spawn_move(&rig, 1_000_000);
        wire.await_frames(1);
        wire.rail.receive(&[0x5A, 0xA5, 0xF6]);
        let err = moving.join().unwrap().unwrap_err();
        assert_eq!(err.kind, ErrorKind::Stopped, "{err}");
        assert_eq!(wire.frames(), [move_frame(6400).unwrap()]);
    }

    #[test]
    fn a_move_with_no_status_times_out_sends_stop_and_keeps_the_count() {
        let wire = Wire::default();
        wire.rail.mute();
        let rig = wire.connect(scripted::config(1000.0));
        let began = Instant::now();
        let err = rig.axis.move_to(1_000_000).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Timeout, "{err}");
        assert!(
            err.detail.contains("did not report the end of the move"),
            "{err}"
        );
        // Travel 1 ms, times 1.5, plus the 50 ms grace.
        assert!(began.elapsed() >= Duration::from_millis(51));
        assert_eq!(wire.frames(), [move_frame(6400).unwrap(), STOP]);
        assert_eq!(rig.axis.position().unwrap(), 0);
    }

    #[test]
    fn a_second_move_waits_for_the_first_moves_status() {
        let wire = Wire::default();
        wire.rail.hold_moves();
        let rig = wire.connect(patient(1000.0));
        let first = spawn_move(&rig, -2_000_000);
        wire.await_frames(1);
        let second = spawn_move(&rig, -3_000_000);
        thread::sleep(A_WHILE);
        assert_eq!(wire.frames().len(), 1, "the second move is not on the wire");
        wire.rail.release();
        first.join().unwrap().unwrap();
        second.join().unwrap().unwrap();
        assert_eq!(
            wire.frames(),
            [move_frame(-12_800).unwrap(), move_frame(-6400).unwrap()]
        );
        assert_eq!(rig.axis.position().unwrap(), -3_000_000);
    }

    #[test]
    fn stray_bytes_before_a_status_do_not_disturb_the_move() {
        let wire = Wire::default();
        wire.rail.noise(&[0x00, 0x00]);
        // 0.5 mm/s: by elapsed time this move would take 2 s.
        let rig = wire.connect(patient(0.5));
        let began = Instant::now();
        rig.axis.move_to(1_000_000).unwrap();
        assert!(began.elapsed() < Duration::from_secs(1));
        assert_eq!(rig.axis.position().unwrap(), 1_000_000);
    }

    #[test]
    fn a_status_left_from_an_earlier_command_does_not_end_the_next_move() {
        let wire = Wire::default();
        wire.rail.hold_moves();
        let rig = wire.connect(patient(1000.0));
        wire.rail.receive(&[0x5A, 0xA5, 0xF5]);
        let moving = spawn_move(&rig, 1_000_000);
        wire.await_frames(1);
        thread::sleep(A_WHILE);
        assert!(!moving.is_finished());
        wire.rail.release();
        moving.join().unwrap().unwrap();
    }

    /// Reads served one by one from a channel; a closed channel is the end of
    /// the stream.
    struct Reads(mpsc::Receiver<io::Result<Vec<u8>>>);

    impl Read for Reads {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0.recv() {
                Ok(Ok(bytes)) => {
                    buf[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
                Ok(Err(e)) => Err(e),
                Err(mpsc::RecvError) => Ok(0),
            }
        }
    }

    fn timed_out() -> io::Result<Vec<u8>> {
        Err(io::ErrorKind::TimedOut.into())
    }

    #[test]
    fn the_pump_delivers_statuses_across_reads_and_reports_a_lost_link() {
        let ends: [io::Result<Vec<u8>>; 2] = [Err(io::ErrorKind::BrokenPipe.into()), Ok(vec![])];
        for end in ends {
            // The wire's rail stays detached: only the pump delivers statuses.
            let wire = Wire::default();
            let (rig, feed) = connect(wire.link(), patient(1000.0));
            let (send, reads) = mpsc::channel();
            let pumping = thread::spawn(move || pump(Reads(reads), feed));
            let moving = spawn_move(&rig, 1_000_000);
            wire.await_frames(1);
            for read in [
                Ok(vec![0x00, 0x5A]),
                timed_out(),
                Ok(vec![0xA5]),
                timed_out(),
                Ok(vec![0xF5]),
            ] {
                send.send(read).unwrap();
            }
            moving.join().unwrap().unwrap();
            let firing = {
                let trigger = Arc::clone(&rig.trigger);
                thread::spawn(move || trigger.fire())
            };
            wire.await_frames(2);
            send.send(Ok(vec![0x5A, 0xA5, 0xF7])).unwrap();
            firing.join().unwrap().unwrap();
            let moving = spawn_move(&rig, 0);
            wire.await_frames(3);
            send.send(end).unwrap();
            pumping.join().unwrap();
            for err in [
                moving.join().unwrap().unwrap_err(),
                rig.trigger.fire().unwrap_err(),
            ] {
                assert_eq!(err.kind, ErrorKind::NotConnected, "{err}");
                assert!(err.detail.contains("link was lost"), "{err}");
            }
            assert_eq!(wire.frames().len(), 3);
        }
    }

    #[test]
    fn the_pump_ends_once_its_rig_is_dropped() {
        let (rig, feed) = connect(Wire::default().link(), patient(1000.0));
        let (send, reads) = mpsc::channel();
        let pumping = thread::spawn(move || pump(Reads(reads), feed));
        drop(rig);
        send.send(timed_out()).unwrap();
        let began = Instant::now();
        while !pumping.is_finished() {
            assert!(began.elapsed() < Duration::from_secs(5), "the pump ran on");
            thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
mod fire_and_stop {
    use std::thread;

    use super::scripted::{self, Wire};
    use super::*;

    fn patient(speed_mm_s: f64) -> Config {
        Config {
            grace: Duration::from_secs(5),
            ..scripted::config(speed_mm_s)
        }
    }

    #[test]
    fn a_fire_returns_on_f7() {
        let wire = Wire::default();
        wire.rail.mute();
        let rig = wire.connect(patient(1000.0));
        let trigger = Arc::clone(&rig.trigger);
        let firing = thread::spawn(move || trigger.fire());
        wire.await_frames(1);
        thread::sleep(Duration::from_millis(100));
        assert!(!firing.is_finished());
        wire.rail.receive(&[0x5A, 0xA5, 0xF7]);
        firing.join().unwrap().unwrap();
        assert_eq!(wire.frames(), [FIRE]);
    }

    #[test]
    fn a_fire_without_f7_is_a_trigger_failure() {
        let wire = Wire::default();
        wire.rail.mute();
        let rig = wire.connect(scripted::config(1000.0));
        let err = rig.trigger.fire().unwrap_err();
        assert_eq!(err.kind, ErrorKind::TriggerFailed, "{err}");
        assert!(err.detail.contains("did not confirm the shot"), "{err}");
    }

    #[test]
    fn a_stop_during_the_fire_wait_is_stopped() {
        let wire = Wire::default();
        wire.rail.mute();
        let rig = wire.connect(patient(1000.0));
        let trigger = Arc::clone(&rig.trigger);
        let began = Instant::now();
        let firing = thread::spawn(move || trigger.fire());
        wire.await_frames(1);
        rig.axis.stop().unwrap();
        let err = firing.join().unwrap().unwrap_err();
        assert_eq!(err.kind, ErrorKind::Stopped, "{err}");
        assert!(began.elapsed() < Duration::from_secs(1));
        assert_eq!(wire.frames(), [FIRE, STOP]);
    }

    #[test]
    fn a_stop_during_a_move_ends_it_on_f6_between_start_and_target() {
        let wire = Wire::default();
        wire.rail.mute();
        let rig = wire.connect(patient(0.5));
        rig.axis.stop().unwrap();
        let axis = Arc::clone(&rig.axis);
        let moving = thread::spawn(move || axis.move_to(-5_000_000));
        wire.await_frames(2);
        thread::sleep(Duration::from_millis(50));
        rig.axis.stop().unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(!moving.is_finished(), "a stopped move waits for F6");
        let answered = Instant::now();
        wire.rail.receive(&[0x5A, 0xA5, 0xF6]);
        let err = moving.join().unwrap().unwrap_err();
        assert_eq!(err.kind, ErrorKind::Stopped, "{err}");
        assert!(answered.elapsed() < Duration::from_secs(1), "ended on F6");
        assert_eq!(wire.frames(), [STOP, move_frame(-32_000).unwrap(), STOP]);
        let at = rig.axis.position().unwrap();
        assert!(-5_000_000 < at && at < 0, "{at}");
    }

    #[test]
    fn a_stop_the_rail_does_not_answer_still_ends_the_move() {
        let wire = Wire::default();
        wire.rail.mute();
        let grace = Duration::from_millis(300);
        let rig = wire.connect(Config {
            grace,
            ..scripted::config(0.5)
        });
        let axis = Arc::clone(&rig.axis);
        let moving = thread::spawn(move || axis.move_to(1_000_000));
        wire.await_frames(1);
        thread::sleep(Duration::from_millis(50));
        let stopped = Instant::now();
        rig.axis.stop().unwrap();
        let err = moving.join().unwrap().unwrap_err();
        assert_eq!(err.kind, ErrorKind::Stopped, "{err}");
        assert!(stopped.elapsed() >= grace, "waited the grace for F6");
        let at = rig.axis.position().unwrap();
        assert!(0 < at && at < 1_000_000, "{at}");
    }

    #[test]
    fn an_idle_stop_returns_at_once() {
        let wire = Wire::default();
        let rig = wire.connect(patient(1000.0));
        let began = Instant::now();
        rig.axis.stop().unwrap();
        assert!(began.elapsed() < Duration::from_secs(1));
        assert_eq!(wire.frames(), [STOP]);
    }
}

#[cfg(test)]
mod capabilities {
    use super::scripted::Wire;
    use super::*;
    use focusforge_capture::sequencer::{InvalidRun, RunControl, SequenceError, Settings};

    fn rig_at(pulses_per_mm: f64, wire: &Wire) -> Rig {
        wire.connect(Config {
            scale: Scale { pulses_per_mm },
            ..Config::default()
        })
    }

    #[test]
    fn the_axis_reports_its_scale_and_no_more() {
        for (pulses_per_mm, resolution_pm, min_step_nm) in
            [(6400.0, 156_250, 157), (5000.0, 200_000, 200)]
        {
            let caps = rig_at(pulses_per_mm, &Wire::default()).axis.capabilities();
            assert_eq!(caps.resolution_pm, Some(resolution_pm));
            assert_eq!(caps.min_step_nm, Some(min_step_nm));
            assert_eq!(caps.speed_range_nm_per_s, Some((211_000, 211_000)));
            assert_eq!((caps.travel_nm, caps.backlash_nm), (None, None));
            assert!(!caps.burst);
            assert_eq!(caps.provenance, Provenance::Counted);
        }
    }

    #[test]
    fn the_trigger_reports_no_exposure_end() {
        let caps = rig_at(6400.0, &Wire::default()).trigger.capabilities();
        assert!(!caps.exposure_end_known);
        assert_eq!(caps.min_interval, None);
    }

    #[test]
    fn a_step_below_one_pulse_is_refused_before_any_byte() {
        let wire = Wire::default();
        let rig = rig_at(6400.0, &wire);
        let control = RunControl::new(Arc::clone(&rig.axis));
        let settings = Settings {
            settle: Duration::ZERO,
            prerun_nm: 0,
            post_shot: Duration::ZERO,
            frame_timeout: Duration::ZERO,
        };
        let out = tempfile::tempdir().unwrap();
        let err = focusforge_capture::sequencer::run(
            &rig,
            &[0, 100],
            &settings,
            out.path(),
            false,
            &control,
            |_| {},
        )
        .expect_err("refused");
        assert!(
            matches!(
                err,
                SequenceError::Invalid(InvalidRun::StepBelowMinimum {
                    step_nm: 100,
                    min_step_nm: 157
                })
            ),
            "{err}"
        );
        assert!(wire.bytes().is_empty());
    }

    #[test]
    fn settings_are_read_and_refused_by_key() {
        let table = |text: &str| -> toml::Table { toml::from_str(text).unwrap() };
        let (link, config) = parse_settings(&table(
            "port = \"/dev/ttyUSB3\"\npulses_per_mm = 5000\nspeed_mm_s = 2.5",
        ))
        .unwrap();
        let usb = |port: Option<&str>| Link::Usb {
            port: port.map(str::to_string),
        };
        let ble = |device: Option<&str>| Link::Bluetooth {
            device: device.map(str::to_string),
        };
        assert_eq!(link, usb(Some("/dev/ttyUSB3")));
        assert_eq!(config.scale.pulses_per_mm, 5000.0);
        assert_eq!(config.speed_mm_s, 2.5);
        assert_eq!(
            parse_settings(&table("")).unwrap(),
            (usb(None), Config::default())
        );
        for (text, link) in [
            ("transport = \"usb\"", usb(None)),
            ("transport = \"usb\"\nport = \"COM3\"", usb(Some("COM3"))),
            ("transport = \"bluetooth\"", ble(None)),
            (
                "transport = \"bluetooth\"\ndevice = \"AA:BB:CC:DD:EE:FF\"",
                ble(Some("AA:BB:CC:DD:EE:FF")),
            ),
        ] {
            assert_eq!(parse_settings(&table(text)).unwrap().0, link, "{text}");
        }
        for (text, key) in [
            ("baud = 115200", "baud"),
            ("port = 3", "port"),
            ("pulses_per_mm = 0", "pulses_per_mm"),
            ("pulses_per_mm = -6400", "pulses_per_mm"),
            ("pulses_per_mm = \"6400\"", "pulses_per_mm"),
            ("pulses_per_mm = nan", "pulses_per_mm"),
            ("speed_mm_s = 0.0", "speed_mm_s"),
            ("speed_mm_s = inf", "speed_mm_s"),
            ("speed_mm_s = true", "speed_mm_s"),
            ("transport = \"serial\"", "transport"),
            ("transport = 1", "transport"),
            ("transport = \"bluetooth\"\nport = \"COM3\"", "port"),
            ("device = \"AA:BB:CC:DD:EE:FF\"", "device"),
            (
                "transport = \"usb\"\ndevice = \"AA:BB:CC:DD:EE:FF\"",
                "device",
            ),
            ("transport = \"bluetooth\"\ndevice = 3", "device"),
        ] {
            let err = parse_settings(&table(text)).unwrap_err();
            assert!(
                matches!(&err, OpenError::Settings { key: k, .. } if k == key),
                "{text}: {err}"
            );
        }
    }

    #[test]
    fn an_empty_port_or_device_is_refused_under_its_key_and_says_how_to_use_the_default() {
        let table = |text: &str| -> toml::Table { toml::from_str(text).unwrap() };
        for (text, key, hint) in [
            (
                "port = \"\"",
                "port",
                "empty; leave it out to use the one FTDI FT232R bridge",
            ),
            (
                "transport = \"usb\"\nport = \"\"",
                "port",
                "empty; leave it out to use the one FTDI FT232R bridge",
            ),
            (
                "transport = \"bluetooth\"\ndevice = \"\"",
                "device",
                "empty; leave it out to use the one named HC-08",
            ),
            ("device = \"\"", "device", "empty; leave it out"),
            ("transport = \"bluetooth\"\nport = \"\"", "port", "empty"),
        ] {
            let err = parse_settings(&table(text)).unwrap_err();
            let OpenError::Settings { key: named, detail } = &err else {
                panic!("{text}: {err}");
            };
            assert_eq!(named, key, "{text}");
            assert!(detail.contains(hint), "{text}: {detail}");
            assert!(
                matches!(
                    check_settings(&table(text)),
                    Err(OpenError::Settings { .. })
                ),
                "{text}"
            );
        }
        for text in ["", "transport = \"bluetooth\""] {
            check_settings(&table(text)).expect("an absent key stays Auto");
        }
    }
}

#[cfg(test)]
mod settings_description {
    use super::*;
    use crate::rows;

    #[test]
    fn defaults_are_the_parsers_starting_values() {
        for transport in ["usb", "bluetooth"] {
            let current: toml::Table = format!("transport = \"{transport}\"").parse().unwrap();
            rows::assert_defaults_match(&settings(&current), &current, parse_settings);
        }
    }
}
