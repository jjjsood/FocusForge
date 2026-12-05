// SPDX-License-Identifier: GPL-3.0-or-later
//! The simulator backend: fixed capabilities and a sweep over the source frames
//! that spans the session. Settings: `frames` (required), `fault`,
//! `frames_span_mm = [low, high]` (lays the frames over that rail range),
//! `defocus_after = N` (blurs shots into capture files numbered N or higher),
//! `turntable_degrees = [low, high]` (a second axis in whole degrees),
//! `frame_source = false` (no frame source), `report_travel = false` (the axis
//! reports no travel), `provenance = "read" | "counted"` (default `counted`) and
//! `command_latency_ms = N` (each device call, the connect included, takes N ms,
//! default 0).

use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::time::Duration;

use focusforge_capture::sequencer::Rig;
use focusforge_capture::simulator::{Fault, SimulatorConfig, connect};
use focusforge_capture::{
    AxisCapabilities, AxisUnit, CaptureError, ErrorKind, FrameSourceCapabilities, Provenance,
    TriggerCapabilities,
};

use crate::rows::{self, KindSettings};
use crate::{OpenContext, OpenError};

const TRAVEL_NM: (i64, i64) = (-10_000_000, 100_000_000);
const MIN_STEP_NM: u64 = 1_000;
const SPEED_NM_PER_S: u64 = 20_000_000;
const TURNTABLE_DEGREES_PER_S: u64 = 180;

fn bad(key: &str, detail: impl Into<String>) -> OpenError {
    OpenError::Settings {
        key: key.to_string(),
        detail: detail.into(),
    }
}

/// `[low, high]` in millimetres, as nanometres.
fn span_nm(key: &str, value: &toml::Value) -> Result<(i64, i64), OpenError> {
    let number = |v: &toml::Value| {
        v.as_float()
            .or_else(|| v.as_integer().map(|i| i as f64))
            .filter(|n| n.is_finite())
    };
    let pair = value.as_array().and_then(|a| match a.as_slice() {
        [low, high] => Some((number(low)?, number(high)?)),
        _ => None,
    });
    let Some((low, high)) = pair else {
        return Err(bad(key, "expected two finite numbers, [low, high] in mm"));
    };
    if low >= high {
        return Err(bad(key, "the low end must be below the high end"));
    }
    Ok(((low * 1e6).round() as i64, (high * 1e6).round() as i64))
}

/// `[low, high]` in whole degrees.
fn degrees(key: &str, value: &toml::Value) -> Result<(i64, i64), OpenError> {
    let pair = value.as_array().and_then(|a| match a.as_slice() {
        [low, high] => Some((low.as_integer()?, high.as_integer()?)),
        _ => None,
    });
    match pair {
        Some((low, high)) if low < high => Ok((low, high)),
        Some(_) => Err(bad(key, "the low end must be below the high end")),
        None => Err(bad(
            key,
            "expected two whole numbers, [low, high] in degrees",
        )),
    }
}

/// Source frames in `dir`, counted as the simulator does.
fn frame_count(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .filter_map(Result::ok)
            .filter(|e| {
                e.path().extension().is_some_and(|x| {
                    x.eq_ignore_ascii_case("tif") || x.eq_ignore_ascii_case("tiff")
                })
            })
            .count()
    })
}

/// The faults a simulated rig can arm, by their setting names.
const FAULTS: [&str; 6] = [
    "device-not-found",
    "device-not-responding",
    "axis-did-not-move",
    "trigger-failed",
    "no-frame-arrived",
    "refuse-move",
];

/// The settings the parser reads, starting from the values an absent key
/// leaves.
#[derive(Debug)]
struct Settings {
    frames: PathBuf,
    fault: Option<&'static str>,
    frames_span_nm: Option<(i64, i64)>,
    defocus_after: Option<usize>,
    turntable: Option<(i64, i64)>,
    frame_source: bool,
    report_travel: bool,
    provenance: Provenance,
    command_latency: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            frames: PathBuf::new(),
            fault: None,
            frames_span_nm: None,
            defocus_after: None,
            turntable: None,
            frame_source: true,
            report_travel: true,
            provenance: Provenance::Counted,
            command_latency: Duration::ZERO,
        }
    }
}

fn parse_settings(settings: &toml::Table) -> Result<Settings, OpenError> {
    let mut parsed = Settings::default();
    for (key, value) in settings {
        let flag = || {
            value.as_bool().ok_or_else(|| {
                bad(
                    key,
                    format!("expected true or false, found {}", value.type_str()),
                )
            })
        };
        let text = || {
            value
                .as_str()
                .ok_or_else(|| bad(key, format!("expected text, found {}", value.type_str())))
        };
        match key.as_str() {
            "frames" => parsed.frames = PathBuf::from(text()?),
            "fault" => {
                let name = text()?;
                parsed.fault =
                    Some(FAULTS.iter().find(|known| **known == name).ok_or_else(|| {
                        bad(
                            "fault",
                            format!("unknown fault {name:?}; known: {}", FAULTS.join(", ")),
                        )
                    })?);
            }
            "frames_span_mm" => parsed.frames_span_nm = Some(span_nm(key, value)?),
            "defocus_after" => {
                parsed.defocus_after = Some(
                    value
                        .as_integer()
                        .and_then(|n| usize::try_from(n).ok())
                        .ok_or_else(|| bad(key, "expected a non-negative integer"))?,
                );
            }
            "turntable_degrees" => parsed.turntable = Some(degrees(key, value)?),
            "command_latency_ms" => {
                parsed.command_latency = Duration::from_millis(
                    value
                        .as_integer()
                        .and_then(|n| u64::try_from(n).ok())
                        .ok_or_else(|| bad(key, "expected a non-negative integer"))?,
                );
            }
            "frame_source" => parsed.frame_source = flag()?,
            "report_travel" => parsed.report_travel = flag()?,
            "provenance" => {
                parsed.provenance = match text()? {
                    "read" => Provenance::Read,
                    "counted" => Provenance::Counted,
                    other => {
                        return Err(bad(
                            key,
                            format!("unknown provenance {other:?}; known: read, counted"),
                        ));
                    }
                }
            }
            _ => {
                return Err(bad(
                    key,
                    "unknown setting; known: frames, frames_span_mm, defocus_after, \
                     turntable_degrees, fault, frame_source, report_travel, provenance, \
                     command_latency_ms",
                ));
            }
        }
    }
    if parsed.frames.as_os_str().is_empty() {
        return Err(bad("frames", "required: the folder of source frames"));
    }
    Ok(parsed)
}

pub(crate) fn check_settings(settings: &toml::Table) -> Result<(), OpenError> {
    parse_settings(settings).map(drop)
}

/// The simulator's rows. A text row with no default leaves its key out.
pub(crate) fn settings() -> KindSettings {
    let defaults = Settings::default();
    let mut kind = KindSettings::new("Simulator");
    kind.settings = vec![
        rows::folder(
            "frames",
            "Source frames",
            "The folder of frames the simulated camera serves.",
            true,
            "",
        ),
        rows::advanced(rows::text(
            "fault",
            "Fault",
            &format!("A fault to arm: {}.", FAULTS.join(", ")),
            false,
            "",
        )),
        rows::advanced(rows::flag(
            "frame_source",
            "Frame source",
            "Whether the rig has a frame source.",
            defaults.frame_source,
        )),
        rows::advanced(rows::flag(
            "report_travel",
            "Report travel",
            "Whether the axis reports its travel.",
            defaults.report_travel,
        )),
        rows::advanced(rows::choice(
            "provenance",
            "Position source",
            "Whether positions are read from the device or counted.",
            &[("counted", "Estimated"), ("read", "Reported")],
            match defaults.provenance {
                Provenance::Read => "read",
                Provenance::Counted => "counted",
            },
        )),
        rows::advanced(rows::whole(
            "command_latency_ms",
            "Delay per command (ms)",
            "How long each device call takes, the connect included.",
            (0, 60_000),
            i64::try_from(defaults.command_latency.as_millis()).expect("a small latency"),
        )),
    ];
    kind
}

pub(crate) fn open(settings: &toml::Table, ctx: &OpenContext) -> Result<Rig, OpenError> {
    let Settings {
        frames,
        fault,
        frames_span_nm,
        defocus_after,
        turntable,
        frame_source,
        report_travel,
        provenance,
        command_latency,
    } = parse_settings(settings)?;

    // A reported exposure end is what lets a misfire surface as a trigger failure.
    let exposure_end_known = fault == Some("trigger-failed");
    let armed = match fault {
        None => None,
        Some("device-not-found") => {
            return Err(CaptureError::new(
                ErrorKind::NotConnected,
                "the simulated device is not there",
            )
            .into());
        }
        Some("device-not-responding") => Some(Fault::Disconnect),
        Some("axis-did-not-move") => Some(Fault::StuckAxis),
        Some("refuse-move") => Some(Fault::RefuseMove),
        Some("trigger-failed" | "no-frame-arrived") => Some(Fault::Misfire),
        Some(_) => unreachable!("parse_settings admits only the names in FAULTS"),
    };

    let mut config = SimulatorConfig::new(frames.clone(), ctx.out_dir.to_path_buf());
    config.axis = AxisCapabilities {
        min_step_nm: Some(MIN_STEP_NM),
        speed_range_nm_per_s: Some((SPEED_NM_PER_S, SPEED_NM_PER_S)),
        travel_nm: report_travel.then_some(TRAVEL_NM),
        provenance,
        ..AxisCapabilities::default()
    };
    config.second_axis = turntable.map(|(low, high)| AxisCapabilities {
        unit: AxisUnit::Named("degrees".to_string()),
        min_step_nm: Some(1),
        speed_range_nm_per_s: Some((TURNTABLE_DEGREES_PER_S, TURNTABLE_DEGREES_PER_S)),
        travel_nm: Some((low, high)),
        provenance: Provenance::Counted,
        ..AxisCapabilities::default()
    });
    config.trigger = TriggerCapabilities {
        min_interval: None,
        exposure_end_known,
    };
    config.frame_source = FrameSourceCapabilities {
        reports_capture_time: true,
        can_request_capture: true,
    };
    let (low, high) = frames_span_nm.or(ctx.span_nm).unwrap_or(TRAVEL_NM);
    let gaps = frame_count(&frames).saturating_sub(1).max(1) as u64;
    config.defocus_after = defocus_after;
    config.command_latency = command_latency;
    config.sweep_start_nm = low;
    config.sweep_step_nm = NonZeroU64::new(high.abs_diff(low) / gaps).unwrap_or(NonZeroU64::MIN);
    std::thread::sleep(command_latency);
    let rig = connect(config)?;
    if let Some(fault) = armed {
        rig.inject(fault);
    }
    Ok(Rig {
        axis: rig.axis(),
        second_axis: rig.second_axis(),
        trigger: rig.trigger(),
        frames: frame_source.then(|| rig.frame_source()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opens with the shots landing in `out`, which must outlive a fired shot.
    fn open_in(out: &Path, extra: &str) -> Result<Rig, OpenError> {
        let frames = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames");
        let settings: toml::Table = format!("frames = {:?}\n{extra}", frames.display().to_string())
            .parse()
            .expect("test settings parse");
        let ctx = OpenContext {
            out_dir: out,
            span_nm: None,
            confirmed_drivers: None,
        };
        open(&settings, &ctx)
    }

    fn open_with(extra: &str) -> Result<Rig, OpenError> {
        open_in(tempfile::tempdir().unwrap().path(), extra)
    }

    #[test]
    fn settings_description_defaults_are_the_parsers_starting_values() {
        rows::assert_defaults_match(&settings(), &toml::Table::new(), parse_settings);
    }

    #[test]
    fn turntable_degrees_adds_a_second_axis_counted_in_degrees() {
        let rig = open_with("turntable_degrees = [0, 360]").unwrap();
        let caps = rig.second_axis.expect("a second axis").capabilities();
        assert_eq!(caps.unit, AxisUnit::Named("degrees".to_string()));
        assert_eq!(caps.travel_nm, Some((0, 360)));
        assert_eq!(caps.min_step_nm, Some(1));
        assert!(open_with("").unwrap().second_axis.is_none());
    }

    /// Opens over a span other than the default, so the capability settings
    /// are checked beside the sweep settings.
    fn open_spanned(extra: &str) -> Rig {
        open_with(&format!("frames_span_mm = [1, 3]\n{extra}")).expect("the simulator opens")
    }

    #[test]
    fn frame_source_false_leaves_no_frame_source_and_the_test_passes() {
        let out = tempfile::tempdir().unwrap();
        let rig = open_in(out.path(), "frames_span_mm = [1, 3]\nframe_source = false")
            .expect("the simulator opens");
        assert!(rig.frames.is_none());
        let reference = open_spanned("");
        assert!(reference.frames.is_some());
        assert_eq!(
            rig.axis.capabilities(),
            reference.axis.capabilities(),
            "only the frame source changes"
        );
        let report = focusforge_capture::setup::connection_test(
            &rig,
            std::time::Duration::from_millis(200),
            |_| {},
        );
        assert_eq!(report.outcome, focusforge_capture::setup::Outcome::Ok);
        let frame = report.steps.iter().find(|s| s.name == "frame").unwrap();
        assert_eq!(
            frame.status,
            focusforge_capture::setup::StepStatus::NotChecked("no frame source".into())
        );
    }

    #[test]
    fn report_travel_false_reports_no_travel_and_changes_nothing_else() {
        let caps = open_spanned("report_travel = false").axis.capabilities();
        let reference = open_spanned("").axis.capabilities();
        assert_eq!(reference.travel_nm, Some(TRAVEL_NM));
        assert_eq!(
            caps,
            AxisCapabilities {
                travel_nm: None,
                ..reference
            }
        );
        assert!(open_spanned("report_travel = false").frames.is_some());
    }

    #[test]
    fn provenance_read_reports_read_and_counted_is_the_default() {
        let caps = open_spanned("provenance = \"read\"").axis.capabilities();
        let reference = open_spanned("").axis.capabilities();
        assert_eq!(reference.provenance, Provenance::Counted);
        assert_eq!(
            open_spanned("provenance = \"counted\"").axis.capabilities(),
            reference
        );
        assert_eq!(
            caps,
            AxisCapabilities {
                provenance: Provenance::Read,
                ..reference
            }
        );
    }

    #[test]
    fn capability_settings_refuse_a_wrong_value_naming_the_key() {
        for (key, value, expected) in [
            ("frame_source", "\"no\"", "expected true or false"),
            ("frame_source", "0", "expected true or false"),
            ("report_travel", "\"no\"", "expected true or false"),
            ("provenance", "\"measured\"", "unknown provenance"),
            ("provenance", "true", "expected text"),
        ] {
            match open_with(&format!("{key} = {value}")) {
                Err(OpenError::Settings { key: named, detail }) => {
                    assert_eq!(named, key);
                    assert!(detail.contains(expected), "{key} = {value}: {detail}");
                }
                other => panic!("{key} = {value}: {:?}", other.map(|_| ())),
            }
        }
    }

    #[test]
    fn an_unknown_setting_lists_every_known_setting() {
        match open_with("speed = 3") {
            Err(OpenError::Settings { key, detail }) => {
                assert_eq!(key, "speed");
                for known in [
                    "frames",
                    "frames_span_mm",
                    "defocus_after",
                    "turntable_degrees",
                    "fault",
                    "frame_source",
                    "report_travel",
                    "provenance",
                ] {
                    assert!(detail.contains(known), "{known} missing from {detail}");
                }
            }
            other => panic!("{:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn turntable_degrees_refuses_a_malformed_range_naming_the_key() {
        for value in ["[0]", "\"wide\"", "[0.5, 90]", "[90, 0]", "[0, 90, 180]"] {
            match open_with(&format!("turntable_degrees = {value}")) {
                Err(OpenError::Settings { key, .. }) => assert_eq!(key, "turntable_degrees"),
                other => panic!("{value}: {:?}", other.map(|_| ())),
            }
        }
    }
}
