// SPDX-License-Identifier: GPL-3.0-or-later
//! A scripted GRBL 1.1 controller behind a `Read` half and a `Write` half. It
//! answers the lines it receives the way the firmware does, records every line
//! and real-time byte in order, and injects faults on demand. Positions are
//! kept in micrometres, the 3 decimals a status report carries.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// One thing the controller received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Sent {
    Line(String),
    Byte(u8),
}

pub(super) struct Inner {
    pub settings: Vec<(u32, String)>,
    pub state: String,
    pub pos_um: [i64; 3],
    pub banner: String,
    pub sent: Vec<Sent>,
    pub coolant: bool,
    pub spindle: Option<String>,
    /// Never answers anything.
    pub deaf: bool,
    pub work_position: bool,
    pub garbage_status: bool,
    /// A motion barrier is never acknowledged: motion stays in flight.
    pub hold_dwell: bool,
    /// The nth motion line (1-based) is rejected with `error:code`.
    pub error_on_motion: Option<(usize, u32)>,
    /// A motion barrier is answered with `ALARM:code`.
    pub alarm_on_dwell: Option<u32>,
    /// The link closes after the nth motion line (1-based) arrived.
    pub eof_on_motion: Option<usize>,
    motions: usize,
    pending: Option<(usize, i64)>,
    out: VecDeque<u8>,
    partial: Vec<u8>,
    closed: bool,
}

#[derive(Clone)]
pub(super) struct Controller(Arc<Mutex<Inner>>);

impl Controller {
    /// An idle 1.1 board with `steps` per mm on X, Y and Z, whose banner is
    /// already waiting (it reset when the port opened).
    pub(super) fn grbl(steps: [f64; 3]) -> Self {
        let mut settings: Vec<(u32, String)> = vec![
            (0, "10".into()),
            (10, "1".into()),
            (13, "0".into()),
            (22, "0".into()),
            (30, "1000".into()),
            (32, "0".into()),
        ];
        for (i, s) in steps.iter().enumerate() {
            let i = i as u32;
            settings.push((100 + i, format!("{s:.3}")));
            settings.push((
                110 + i,
                ["3000.000", "3000.000", "600.000"][i as usize].into(),
            ));
            settings.push((
                130 + i,
                ["200.000", "200.000", "100.000"][i as usize].into(),
            ));
        }
        let banner = "1.1h ['$' for help]".to_string();
        let mut inner = Inner {
            settings,
            state: "Idle".into(),
            pos_um: [0; 3],
            banner,
            sent: Vec::new(),
            coolant: false,
            spindle: None,
            deaf: false,
            work_position: false,
            garbage_status: false,
            hold_dwell: false,
            error_on_motion: None,
            alarm_on_dwell: None,
            eof_on_motion: None,
            motions: 0,
            pending: None,
            out: VecDeque::new(),
            partial: Vec::new(),
            closed: false,
        };
        inner.send_banner();
        Self(Arc::new(Mutex::new(inner)))
    }

    pub(super) fn set(&self, change: impl FnOnce(&mut Inner)) {
        change(&mut self.lock());
    }

    /// Sets one `$` setting, adding it when the board did not list it.
    pub(super) fn setting(&self, number: u32, value: &str) {
        self.set(
            |i| match i.settings.iter_mut().find(|(n, _)| *n == number) {
                Some(entry) => entry.1 = value.to_string(),
                None => i.settings.push((number, value.to_string())),
            },
        );
    }

    /// Drops the banner a board that does not reset on open never sent.
    pub(super) fn without_banner(&self) {
        self.set(|i| i.out.clear());
    }

    /// Resets the board with another firmware's banner waiting.
    pub(super) fn with_banner(&self, banner: &str) {
        self.set(|i| {
            i.banner = banner.to_string();
            i.out.clear();
            i.send_banner();
        });
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0
            .lock()
            .expect("the scripted controller is not poisoned")
    }

    pub(super) fn reader(&self) -> Box<dyn Read + Send> {
        Box::new(Rx(self.clone()))
    }

    pub(super) fn writer(&self) -> Box<dyn Write + Send> {
        Box::new(Tx(self.clone()))
    }

    pub(super) fn sent(&self) -> Vec<Sent> {
        self.lock().sent.clone()
    }

    pub(super) fn lines(&self) -> Vec<String> {
        self.sent()
            .into_iter()
            .filter_map(|s| match s {
                Sent::Line(line) => Some(line),
                Sent::Byte(_) => None,
            })
            .collect()
    }

    pub(super) fn bytes(&self) -> Vec<u8> {
        self.sent()
            .into_iter()
            .filter_map(|s| match s {
                Sent::Byte(b) => Some(b),
                Sent::Line(_) => None,
            })
            .collect()
    }

    pub(super) fn position_um(&self, axis: usize) -> i64 {
        self.lock().pos_um[axis]
    }

    pub(super) fn state(&self) -> String {
        self.lock().state.clone()
    }

    pub(super) fn coolant(&self) -> bool {
        self.lock().coolant
    }

    pub(super) fn spindle(&self) -> Option<String> {
        self.lock().spindle.clone()
    }
}

impl Inner {
    fn reply(&mut self, text: &str) {
        if !self.deaf {
            self.out.extend(text.bytes().chain(*b"\r\n"));
        }
    }

    fn send_banner(&mut self) {
        let banner = format!("Grbl {}", self.banner);
        self.reply(&banner);
    }

    fn setting_value(&self, number: u32) -> Option<f64> {
        self.settings
            .iter()
            .find(|(n, _)| *n == number)
            .and_then(|(_, v)| v.parse().ok())
    }

    fn status(&mut self) {
        let [x, y, z] = self.pos_um.map(|um| format!("{:.3}", um as f64 / 1000.0));
        let label = if self.work_position { "WPos" } else { "MPos" };
        let line = if self.garbage_status {
            format!("<{}|{label}:abc|FS:0,0>", self.state)
        } else {
            format!("<{}|{label}:{x},{y},{z}|FS:0,0>", self.state)
        };
        self.reply(&line);
    }

    fn feed(&mut self, byte: u8) {
        match byte {
            b'?' | b'!' | b'~' | 0x18 => {
                self.sent.push(Sent::Byte(byte));
                match byte {
                    b'?' => self.status(),
                    b'!' if self.state == "Run" => self.state = "Hold:1".into(),
                    0x18 => self.reset(),
                    _ => {}
                }
            }
            b'\n' => {
                let line = String::from_utf8_lossy(&self.partial).trim().to_string();
                self.partial.clear();
                self.sent.push(Sent::Line(line.clone()));
                if !line.is_empty() {
                    self.line(&line);
                }
            }
            b'\r' => {}
            other => self.partial.push(other),
        }
    }

    /// A reset in motion alarms and loses steps; an idle one only prints the banner.
    fn reset(&mut self) {
        if let Some((axis, target)) = self.pending.take() {
            self.pos_um[axis] = (self.pos_um[axis] + target) / 2;
            self.state = "Alarm".into();
            self.reply("ALARM:3");
            self.send_banner();
            self.reply("[MSG:Reset to continue]");
        } else {
            self.send_banner();
        }
    }

    fn line(&mut self, line: &str) {
        let locked = self.state == "Alarm";
        match line {
            "$I" => {
                self.reply("[VER:1.1h.20190825:]");
                self.reply("[OPT:V,15,128]");
                self.reply("ok");
            }
            "$$" => {
                for (n, v) in self.settings.clone() {
                    self.reply(&format!("${n}={v}"));
                }
                self.reply("ok");
            }
            "$H" if self.setting_value(22) == Some(1.0) => {
                self.state = "Idle".into();
                self.pos_um = [0; 3];
                self.reply("ok");
            }
            "$H" => self.reply("error:5"),
            "$X" => {
                self.state = "Idle".into();
                self.reply("ok");
            }
            _ if locked => self.reply("error:9"),
            "M8" | "M9" => {
                self.coolant = line == "M8";
                self.reply("ok");
            }
            "M5" => {
                self.spindle = None;
                self.reply("ok");
            }
            _ => {
                if let Some(speed) = line.strip_prefix("M3 S") {
                    self.spindle = Some(speed.to_string());
                    self.reply("ok");
                } else if let Some(rest) = line.strip_prefix("G53 G0 ") {
                    self.motion(rest);
                } else if line.starts_with("G4 P") {
                    self.dwell();
                } else {
                    self.reply("error:20");
                }
            }
        }
    }

    fn motion(&mut self, rest: &str) {
        self.motions += 1;
        if self.eof_on_motion == Some(self.motions) {
            self.closed = true;
            return;
        }
        if let Some((nth, code)) = self.error_on_motion
            && nth == self.motions
        {
            self.reply(&format!("error:{code}"));
            return;
        }
        let axis = "XYZ".find(&rest[..1]).expect("an axis letter");
        let mm: f64 = rest[1..].parse().expect("a number of millimetres");
        let steps = self
            .setting_value(100 + axis as u32)
            .expect("steps per mm of the axis");
        let landed_mm = (mm * steps).round() / steps;
        self.pending = Some((axis, (landed_mm * 1000.0).round() as i64));
        self.state = "Run".into();
        self.reply("ok");
    }

    /// The planner-empty barrier: acknowledged once the pending motion ended.
    fn dwell(&mut self) {
        if self.pending.is_some() {
            if let Some(code) = self.alarm_on_dwell {
                self.pending = None;
                self.state = "Alarm".into();
                self.reply(&format!("ALARM:{code}"));
                return;
            }
            if self.hold_dwell {
                return;
            }
        }
        if let Some((axis, target)) = self.pending.take() {
            self.pos_um[axis] = target;
            self.state = "Idle".into();
        }
        self.reply("ok");
    }
}

struct Rx(Controller);

impl Read for Rx {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut inner = self.0.lock();
        if inner.out.is_empty() {
            let closed = inner.closed;
            drop(inner);
            if closed {
                return Ok(0);
            }
            std::thread::sleep(Duration::from_millis(1));
            return Err(io::ErrorKind::TimedOut.into());
        }
        let n = buf.len().min(inner.out.len());
        for slot in &mut buf[..n] {
            *slot = inner.out.pop_front().expect("n bytes are queued");
        }
        Ok(n)
    }
}

struct Tx(Controller);

impl Write for Tx {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut inner = self.0.lock();
        for &byte in buf {
            inner.feed(byte);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
