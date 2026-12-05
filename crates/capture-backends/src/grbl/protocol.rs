// SPDX-License-Identifier: GPL-3.0-or-later
//! GRBL 1.1 lines, settings and units. Nothing here touches a link, so any
//! transport that carries lines reuses it.

use std::collections::BTreeMap;

use focusforge_capture::{AxisCapabilities, CaptureError, ErrorKind, Provenance};

/// The shortest dwell GRBL accepts (`G4 P0` is invalid). Acknowledged only
/// once the planner is empty, so it marks the end of every motion before it.
pub(crate) const BARRIER: &str = "G4 P0.01";

/// A machine-position status report: the state name and the focus axis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Status {
    pub state: String,
    pub position_nm: i64,
}

/// One line from the controller.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Reply {
    /// The firmware version of `Grbl <version> [...]`.
    Banner(String),
    Ok,
    Error(u32),
    Alarm(u32),
    /// A `[...]` feedback line.
    Message,
    Setting(u32, f64),
    Status(Status),
}

fn protocol(detail: impl Into<String>) -> CaptureError {
    CaptureError::new(ErrorKind::Protocol, detail)
}

fn mm_to_nm(mm: f64) -> i64 {
    (mm * 1e6).round() as i64
}

/// `G53 G0 <axis><mm>`: an absolute move in machine coordinates, with the
/// 4 decimals (100 nm) GRBL takes.
pub(crate) fn move_line(axis: char, target_nm: i64) -> String {
    format!("G53 G0 {axis}{:.4}", target_nm as f64 / 1e6)
}

/// Classifies one received line; `axis` picks the status column (0 to 2).
pub(crate) fn parse_reply(line: &str, axis: usize) -> Result<Reply, CaptureError> {
    let line = line.trim();
    let unparseable = || protocol(format!("unparseable reply `{line}`"));
    if line == "ok" {
        return Ok(Reply::Ok);
    }
    if let Some(code) = line.strip_prefix("error:") {
        return code.parse().map(Reply::Error).map_err(|_| unparseable());
    }
    if let Some(code) = line.strip_prefix("ALARM:") {
        return code.parse().map(Reply::Alarm).map_err(|_| unparseable());
    }
    if let Some(rest) = line.strip_prefix("Grbl ") {
        let version = rest.split_whitespace().next().unwrap_or_default();
        return Ok(Reply::Banner(version.to_string()));
    }
    if line.starts_with('[') && line.ends_with(']') {
        return Ok(Reply::Message);
    }
    if let Some(setting) = line.strip_prefix('$') {
        let (number, value) = setting.split_once('=').ok_or_else(unparseable)?;
        return match (number.parse(), value.trim().parse()) {
            (Ok(number), Ok(value)) => Ok(Reply::Setting(number, value)),
            _ => Err(unparseable()),
        };
    }
    if let Some(body) = line.strip_prefix('<').and_then(|l| l.strip_suffix('>')) {
        return status(body, axis).map(Reply::Status).map_err(|e| match e {
            Some(refusal) => refusal,
            None => unparseable(),
        });
    }
    Err(unparseable())
}

/// `Err(None)` is a shape error; `Err(Some(_))` a named refusal.
fn status(body: &str, axis: usize) -> Result<Status, Option<CaptureError>> {
    let mut fields = body.split('|');
    let state = fields.next().and_then(|s| s.split(':').next());
    let state = state.filter(|s| !s.is_empty()).ok_or(None)?;
    let mut work = false;
    for field in fields {
        if let Some(columns) = field.strip_prefix("MPos:") {
            let mm: f64 = columns
                .split(',')
                .nth(axis)
                .and_then(|c| c.parse().ok())
                .ok_or(None)?;
            return Ok(Status {
                state: state.to_string(),
                position_nm: mm_to_nm(mm),
            });
        }
        work |= field.starts_with("WPos:");
    }
    Err(work.then(|| {
        protocol(
            "the status report carries work positions (WPos); set `$10` so it reports \
             machine positions",
        )
    }))
}

/// What the controller's `$` settings say about the focus axis.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Machine {
    steps_per_mm: f64,
    max_rate_mm_min: f64,
    max_travel_mm: f64,
    homing: bool,
    pub laser: bool,
    pub spindle_max: Option<f64>,
}

/// Reads the focus axis' steps/mm, maximum rate and travel from `$$`. Inch
/// reporting (`$13=1`) is refused, since every position would be scaled.
pub(crate) fn machine(settings: &BTreeMap<u32, f64>, axis: usize) -> Result<Machine, CaptureError> {
    let flag = |n: u32| settings.get(&n) == Some(&1.0);
    if flag(13) {
        return Err(protocol(
            "the controller reports inches (`$13=1`); set `$13=0` so it reports millimetres",
        ));
    }
    let need = |base: u32| {
        let n = base + axis as u32;
        settings
            .get(&n)
            .copied()
            .filter(|v| v.is_finite() && *v > 0.0)
            .ok_or_else(|| protocol(format!("the controller reports no usable `${n}`")))
    };
    let homing = flag(22);
    Ok(Machine {
        steps_per_mm: need(100)?,
        max_rate_mm_min: need(110)?,
        max_travel_mm: if homing { need(130)? } else { 0.0 },
        homing,
        laser: flag(32),
        spindle_max: settings.get(&30).copied().filter(|v| *v > 0.0),
    })
}

impl Machine {
    /// Resolution is one motor step, the speed fixed at the maximum rate. With
    /// homing the machine origin is the home switch and travel runs negative (a
    /// board built with `HOMING_FORCE_SET_ORIGIN` sets it differently); without
    /// it no travel is known. The controller does no backlash compensation.
    pub(crate) fn capabilities(&self) -> AxisCapabilities {
        let speed = (self.max_rate_mm_min * 1e6 / 60.0).round() as u64;
        AxisCapabilities {
            resolution_pm: Some((1e9 / self.steps_per_mm).round() as u64),
            min_step_nm: Some((1e6 / self.steps_per_mm).ceil() as u64),
            speed_range_nm_per_s: Some((speed, speed)),
            travel_nm: self.homing.then(|| (-mm_to_nm(self.max_travel_mm), 0)),
            provenance: Provenance::Read,
            ..AxisCapabilities::default()
        }
    }

    pub(crate) fn homing(&self) -> bool {
        self.homing
    }

    /// How far a reported position may lie from its target: half a step, plus
    /// the 500 nm a 3-decimal report rounds by.
    pub(crate) fn tolerance_nm(&self) -> u64 {
        (1e6 / self.steps_per_mm / 2.0).ceil() as u64 + 500
    }
}
