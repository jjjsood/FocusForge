// SPDX-License-Identifier: GPL-3.0-or-later
//! Protocols 1 and 2: one JSON object per line in each direction, tagged by
//! `type`. A field a message does not define is ignored; a capability field
//! left out reads as not reported. Version 2 adds an optional second axis and
//! the selector that addresses it; version 1 has the focus axis only.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use focusforge_capture::{
    AxisCapabilities, AxisUnit, CaptureError, ErrorKind, FrameSourceCapabilities, Provenance,
    TriggerCapabilities,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The versions the host speaks.
pub(crate) const VERSIONS: [u32; 2] = [1, 2];

/// The axis a request addresses; a request without one addresses the focus
/// axis. Only version 2 carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AxisSelector {
    Second,
}

/// Host to driver. Every request but `quit` is answered by `ok` or `error`
/// carrying its `id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum HostMessage {
    Hello {
        versions: Vec<u32>,
        out_dir: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        span_nm: Option<(i64, i64)>,
    },
    MoveTo {
        id: u64,
        target_nm: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        axis: Option<AxisSelector>,
    },
    Position {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        axis: Option<AxisSelector>,
    },
    Stop {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        axis: Option<AxisSelector>,
    },
    Fire {
        id: u64,
    },
    FramesStart {
        id: u64,
    },
    FramesStop {
        id: u64,
    },
    Quit,
}

/// Driver to host. `frame` and `log` arrive unasked, at any time.
#[allow(clippy::large_enum_variant)] // the hello is sent once; the others are small
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum DriverMessage {
    Hello {
        version: u32,
        name: String,
        axis: WireAxis,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        second_axis: Option<WireAxis>,
        trigger: WireTrigger,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_source: Option<WireFrameSource>,
    },
    Ok {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        position_nm: Option<i64>,
    },
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        code: ErrorCode,
        #[serde(default)]
        detail: String,
    },
    Frame {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        captured_at_ms: Option<u64>,
    },
    Log {
        text: String,
    },
}

/// The contract's [`ErrorKind`], one code each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ErrorCode {
    NotConnected,
    Timeout,
    RefusedMove,
    OutOfTravel,
    TriggerFailed,
    NoFrameArrived,
    Stopped,
    Unsupported,
    Protocol,
}

impl ErrorCode {
    #[cfg_attr(not(feature = "simulator"), allow(dead_code))]
    pub(crate) const ALL: [ErrorCode; 9] = [
        ErrorCode::NotConnected,
        ErrorCode::Timeout,
        ErrorCode::RefusedMove,
        ErrorCode::OutOfTravel,
        ErrorCode::TriggerFailed,
        ErrorCode::NoFrameArrived,
        ErrorCode::Stopped,
        ErrorCode::Unsupported,
        ErrorCode::Protocol,
    ];

    /// The wire spelling, as in `error` replies.
    pub(crate) fn name(self) -> &'static str {
        match self {
            ErrorCode::NotConnected => "not_connected",
            ErrorCode::Timeout => "timeout",
            ErrorCode::RefusedMove => "refused_move",
            ErrorCode::OutOfTravel => "out_of_travel",
            ErrorCode::TriggerFailed => "trigger_failed",
            ErrorCode::NoFrameArrived => "no_frame_arrived",
            ErrorCode::Stopped => "stopped",
            ErrorCode::Unsupported => "unsupported",
            ErrorCode::Protocol => "protocol",
        }
    }
}

impl From<ErrorCode> for ErrorKind {
    fn from(code: ErrorCode) -> Self {
        match code {
            ErrorCode::NotConnected => ErrorKind::NotConnected,
            ErrorCode::Timeout => ErrorKind::Timeout,
            ErrorCode::RefusedMove => ErrorKind::RefusedMove,
            ErrorCode::OutOfTravel => ErrorKind::OutOfTravel,
            ErrorCode::TriggerFailed => ErrorKind::TriggerFailed,
            ErrorCode::NoFrameArrived => ErrorKind::NoFrameArrived,
            ErrorCode::Stopped => ErrorKind::Stopped,
            ErrorCode::Unsupported => ErrorKind::Unsupported,
            ErrorCode::Protocol => ErrorKind::Protocol,
        }
    }
}

impl From<ErrorKind> for ErrorCode {
    fn from(kind: ErrorKind) -> Self {
        match kind {
            ErrorKind::NotConnected => ErrorCode::NotConnected,
            ErrorKind::Timeout => ErrorCode::Timeout,
            ErrorKind::RefusedMove => ErrorCode::RefusedMove,
            ErrorKind::OutOfTravel => ErrorCode::OutOfTravel,
            ErrorKind::TriggerFailed => ErrorCode::TriggerFailed,
            ErrorKind::NoFrameArrived | ErrorKind::FrameNotStored => ErrorCode::NoFrameArrived,
            ErrorKind::Stopped => ErrorCode::Stopped,
            ErrorKind::Unsupported => ErrorCode::Unsupported,
            ErrorKind::Protocol => ErrorCode::Protocol,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WireProvenance {
    Read,
    #[default]
    Counted,
}

/// [`AxisCapabilities`] on the wire. `unit` absent means nanometres.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct WireAxis {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution_pm: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_step_nm: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed_range_nm_per_s: Option<(u64, u64)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backlash_nm: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub travel_nm: Option<(i64, i64)>,
    pub burst: bool,
    pub provenance: WireProvenance,
}

/// [`TriggerCapabilities`] on the wire, the interval in milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct WireTrigger {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_interval_ms: Option<u64>,
    pub exposure_end_known: bool,
}

/// [`FrameSourceCapabilities`] on the wire.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct WireFrameSource {
    pub reports_capture_time: bool,
    pub can_request_capture: bool,
}

impl From<&AxisCapabilities> for WireAxis {
    fn from(caps: &AxisCapabilities) -> Self {
        Self {
            unit: match &caps.unit {
                AxisUnit::Nanometres => None,
                AxisUnit::Named(name) => Some(name.clone()),
            },
            resolution_pm: caps.resolution_pm,
            min_step_nm: caps.min_step_nm,
            speed_range_nm_per_s: caps.speed_range_nm_per_s,
            backlash_nm: caps.backlash_nm,
            travel_nm: caps.travel_nm,
            burst: caps.burst,
            provenance: match caps.provenance {
                Provenance::Read => WireProvenance::Read,
                Provenance::Counted => WireProvenance::Counted,
            },
        }
    }
}

impl From<WireAxis> for AxisCapabilities {
    fn from(wire: WireAxis) -> Self {
        Self {
            unit: wire.unit.map_or(AxisUnit::Nanometres, AxisUnit::Named),
            resolution_pm: wire.resolution_pm,
            min_step_nm: wire.min_step_nm,
            speed_range_nm_per_s: wire.speed_range_nm_per_s,
            backlash_nm: wire.backlash_nm,
            travel_nm: wire.travel_nm,
            burst: wire.burst,
            provenance: match wire.provenance {
                WireProvenance::Read => Provenance::Read,
                WireProvenance::Counted => Provenance::Counted,
            },
        }
    }
}

impl From<&TriggerCapabilities> for WireTrigger {
    fn from(caps: &TriggerCapabilities) -> Self {
        Self {
            min_interval_ms: caps.min_interval.map(|d| d.as_millis() as u64),
            exposure_end_known: caps.exposure_end_known,
        }
    }
}

impl From<WireTrigger> for TriggerCapabilities {
    fn from(wire: WireTrigger) -> Self {
        Self {
            min_interval: wire.min_interval_ms.map(Duration::from_millis),
            exposure_end_known: wire.exposure_end_known,
        }
    }
}

impl From<&FrameSourceCapabilities> for WireFrameSource {
    fn from(caps: &FrameSourceCapabilities) -> Self {
        Self {
            reports_capture_time: caps.reports_capture_time,
            can_request_capture: caps.can_request_capture,
        }
    }
}

impl From<WireFrameSource> for FrameSourceCapabilities {
    fn from(wire: WireFrameSource) -> Self {
        Self {
            reports_capture_time: wire.reports_capture_time,
            can_request_capture: wire.can_request_capture,
        }
    }
}

/// `message` as one line, newline included.
pub(crate) fn encode<T: Serialize>(message: &T) -> String {
    let mut line = serde_json::to_string(message).expect("a message serializes to JSON");
    line.push('\n');
    line
}

/// Parses one line. Text that is not JSON and JSON that is not a known
/// message are separate [`ErrorKind::Protocol`] failures.
pub(crate) fn parse_line<T: DeserializeOwned>(line: &str) -> Result<T, CaptureError> {
    let shown = || -> String { line.chars().take(120).collect() };
    let value: serde_json::Value = serde_json::from_str(line).map_err(|e| {
        CaptureError::new(
            ErrorKind::Protocol,
            format!("a line that is not valid JSON ({e}): {}", shown()),
        )
    })?;
    serde_json::from_value(value).map_err(|e| {
        CaptureError::new(
            ErrorKind::Protocol,
            format!("a line that is not a known message ({e}): {}", shown()),
        )
    })
}

#[cfg_attr(not(feature = "simulator"), allow(dead_code))]
pub(crate) fn to_unix_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub(crate) fn from_unix_ms(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use focusforge_capture::{
        AxisCapabilities, AxisUnit, ErrorKind, FrameSourceCapabilities, Provenance,
        TriggerCapabilities,
    };
    use std::collections::BTreeMap;
    use std::time::Duration;

    const KINDS: [ErrorKind; 9] = [
        ErrorKind::NotConnected,
        ErrorKind::Timeout,
        ErrorKind::RefusedMove,
        ErrorKind::OutOfTravel,
        ErrorKind::TriggerFailed,
        ErrorKind::NoFrameArrived,
        ErrorKind::Stopped,
        ErrorKind::Unsupported,
        ErrorKind::Protocol,
    ];

    #[test]
    fn every_error_code_maps_to_its_own_kind_and_back() {
        let codes: Vec<ErrorCode> = KINDS.iter().map(|&k| ErrorCode::from(k)).collect();
        assert_eq!(codes.len(), ErrorCode::ALL.len());
        for (kind, code) in KINDS.iter().zip(&codes) {
            assert_eq!(ErrorKind::from(*code), *kind);
            assert!(ErrorCode::ALL.contains(code));
        }
        let names: Vec<String> = codes
            .iter()
            .map(|c| {
                let wire = serde_json::to_value(c).unwrap();
                assert_eq!(wire.as_str(), Some(c.name()));
                c.name().to_string()
            })
            .collect();
        assert_eq!(
            names,
            [
                "not_connected",
                "timeout",
                "refused_move",
                "out_of_travel",
                "trigger_failed",
                "no_frame_arrived",
                "stopped",
                "unsupported",
                "protocol"
            ]
        );
    }

    #[test]
    fn capabilities_survive_the_wire() {
        let axis = AxisCapabilities {
            unit: AxisUnit::Named("degrees".into()),
            resolution_pm: Some(7),
            min_step_nm: Some(1_000),
            speed_range_nm_per_s: Some((10, 20)),
            backlash_nm: Some(300),
            travel_nm: Some((-5, 9)),
            burst: true,
            provenance: Provenance::Read,
        };
        let trigger = TriggerCapabilities {
            min_interval: Some(Duration::from_millis(250)),
            exposure_end_known: true,
        };
        let source = FrameSourceCapabilities {
            reports_capture_time: true,
            can_request_capture: true,
        };
        let second = AxisCapabilities {
            unit: AxisUnit::Named("degrees".into()),
            travel_nm: Some((-90, 270)),
            ..AxisCapabilities::default()
        };
        let hello = DriverMessage::Hello {
            version: 2,
            name: "x".into(),
            axis: (&axis).into(),
            second_axis: Some((&second).into()),
            trigger: (&trigger).into(),
            frame_source: Some((&source).into()),
        };
        let back: DriverMessage = parse_line(encode(&hello).trim_end()).unwrap();
        let DriverMessage::Hello {
            axis: a,
            second_axis: s,
            trigger: t,
            frame_source: f,
            ..
        } = back
        else {
            panic!("a hello comes back as a hello");
        };
        assert_eq!(AxisCapabilities::from(s.unwrap()), second);
        assert_eq!(AxisCapabilities::from(a), axis);
        assert_eq!(TriggerCapabilities::from(t), trigger);
        assert_eq!(FrameSourceCapabilities::from(f.unwrap()), source);
    }

    #[test]
    fn an_omitted_capability_field_reads_as_not_reported() {
        let hello: DriverMessage = parse_line(
            r#"{"type":"hello","version":1,"name":"x","axis":{"travel_nm":[0,10]},"trigger":{}}"#,
        )
        .unwrap();
        let DriverMessage::Hello {
            axis,
            second_axis,
            trigger,
            frame_source,
            ..
        } = hello
        else {
            panic!("a hello parses as a hello");
        };
        assert!(second_axis.is_none());
        assert_eq!(
            AxisCapabilities::from(axis),
            AxisCapabilities {
                travel_nm: Some((0, 10)),
                ..AxisCapabilities::default()
            }
        );
        assert_eq!(
            TriggerCapabilities::from(trigger),
            TriggerCapabilities::default()
        );
        assert!(frame_source.is_none());
    }

    #[test]
    fn a_field_this_version_does_not_know_is_ignored() {
        let ok: DriverMessage =
            parse_line(r#"{"type":"ok","id":4,"position_nm":9,"later":{"a":1}}"#).unwrap();
        assert_eq!(
            ok,
            DriverMessage::Ok {
                id: 4,
                position_nm: Some(9)
            }
        );
    }

    #[test]
    fn a_line_that_is_not_json_and_an_unknown_type_are_told_apart() {
        let not_json = parse_line::<DriverMessage>("move to 5").unwrap_err();
        let unknown = parse_line::<DriverMessage>(r#"{"type":"teleport","id":1}"#).unwrap_err();
        let no_type = parse_line::<DriverMessage>(r#"{"id":1}"#).unwrap_err();
        for e in [&not_json, &unknown, &no_type] {
            assert_eq!(e.kind, ErrorKind::Protocol);
        }
        assert!(not_json.detail.contains("not valid JSON"), "{not_json}");
        assert!(!unknown.detail.contains("not valid JSON"), "{unknown}");
        assert!(unknown.detail.contains("not a known message"), "{unknown}");
        assert!(unknown.detail.contains("teleport"), "{unknown}");
    }

    #[test]
    fn requests_are_one_json_line_with_a_snake_case_type() {
        assert_eq!(
            encode(&HostMessage::MoveTo {
                id: 3,
                target_nm: -5,
                axis: None
            }),
            "{\"type\":\"move_to\",\"id\":3,\"target_nm\":-5}\n"
        );
        assert_eq!(
            encode(&HostMessage::MoveTo {
                id: 3,
                target_nm: -5,
                axis: Some(AxisSelector::Second)
            }),
            "{\"type\":\"move_to\",\"id\":3,\"target_nm\":-5,\"axis\":\"second\"}\n"
        );
        assert_eq!(
            encode(&HostMessage::Stop {
                id: 4,
                axis: Some(AxisSelector::Second)
            }),
            "{\"type\":\"stop\",\"id\":4,\"axis\":\"second\"}\n"
        );
        assert_eq!(
            encode(&HostMessage::Hello {
                versions: vec![1, 2],
                out_dir: "/tmp/x".into(),
                span_nm: Some((0, 9))
            }),
            "{\"type\":\"hello\",\"versions\":[1,2],\"out_dir\":\"/tmp/x\",\"span_nm\":[0,9]}\n"
        );
        assert_eq!(encode(&HostMessage::Quit), "{\"type\":\"quit\"}\n");
    }

    /// Each message of the table under `### heading` with the field names of
    /// its second column, both sorted.
    fn documented(page: &str, heading: &str) -> BTreeMap<String, Vec<String>> {
        page.lines()
            .skip_while(|line| line.trim() != format!("### {heading}"))
            .skip(1)
            .take_while(|line| !line.starts_with('#'))
            .filter(|line| line.starts_with("| `"))
            .map(|row| {
                let cells: Vec<&str> = row.split('|').collect();
                let names = |cell: &str| -> Vec<String> {
                    let mut names: Vec<String> = cell
                        .split('`')
                        .skip(1)
                        .step_by(2)
                        .map(str::to_string)
                        .collect();
                    names.sort();
                    names
                };
                (names(cells[1])[0].clone(), names(cells[2]))
            })
            .collect()
    }

    /// Each message's type with the keys it serializes with, `type` left out.
    fn shapes<T: Serialize>(messages: &[T]) -> BTreeMap<String, Vec<String>> {
        messages
            .iter()
            .map(|m| {
                let value = serde_json::to_value(m).unwrap();
                let mut keys: Vec<String> = value
                    .as_object()
                    .unwrap()
                    .keys()
                    .filter(|key| *key != "type")
                    .cloned()
                    .collect();
                keys.sort();
                (value["type"].as_str().unwrap().to_string(), keys)
            })
            .collect()
    }

    #[test]
    fn protocol_doc_lists_every_message() {
        let page = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../docs/reference/capture-driver-protocol.md"),
        )
        .expect("the protocol page is in the repository");
        let host = [
            HostMessage::Hello {
                versions: vec![1, 2],
                out_dir: String::new(),
                span_nm: Some((0, 0)),
            },
            HostMessage::MoveTo {
                id: 0,
                target_nm: 0,
                axis: Some(AxisSelector::Second),
            },
            HostMessage::Position {
                id: 0,
                axis: Some(AxisSelector::Second),
            },
            HostMessage::Stop {
                id: 0,
                axis: Some(AxisSelector::Second),
            },
            HostMessage::Fire { id: 0 },
            HostMessage::FramesStart { id: 0 },
            HostMessage::FramesStop { id: 0 },
            HostMessage::Quit,
        ];
        let driver = [
            DriverMessage::Hello {
                version: 2,
                name: String::new(),
                axis: WireAxis::default(),
                second_axis: Some(WireAxis::default()),
                trigger: WireTrigger::default(),
                frame_source: Some(WireFrameSource::default()),
            },
            DriverMessage::Ok {
                id: 0,
                position_nm: Some(0),
            },
            DriverMessage::Error {
                id: Some(0),
                code: ErrorCode::Protocol,
                detail: String::new(),
            },
            DriverMessage::Frame {
                path: String::new(),
                captured_at_ms: Some(0),
            },
            DriverMessage::Log {
                text: String::new(),
            },
        ];
        assert_eq!(documented(&page, "Host to driver"), shapes(&host));
        assert_eq!(documented(&page, "Driver to host"), shapes(&driver));
    }

    #[test]
    fn capture_times_are_unix_milliseconds() {
        let at = from_unix_ms(1_700_000_000_123);
        assert_eq!(to_unix_ms(at), 1_700_000_000_123);
    }
}
