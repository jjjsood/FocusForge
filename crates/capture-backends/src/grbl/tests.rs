// SPDX-License-Identifier: GPL-3.0-only

use std::io::{self, Read};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use focusforge_capture::sequencer::Rig;
use focusforge_capture::{Axis, AxisCapabilities, CaptureError, ErrorKind, Provenance};

use super::scripted::{Controller, Sent};
use super::{Config, Output, connect, open, parse_settings, settings};
use crate::{OpenError, rows};

/// The handshake's own traffic: `$I`, `$$` and one `?`.
const HANDSHAKE: usize = 3;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn config() -> Config {
    Config {
        banner_timeout: ms(300),
        motion_timeout: ms(500),
        pulse_ms: 20,
        ..Config::default()
    }
}

fn coolant() -> Config {
    Config {
        output: Some(Output::Coolant),
        ..config()
    }
}

fn try_rig(ctl: &Controller, config: &Config) -> Result<Rig, CaptureError> {
    connect(ctl.reader(), ctl.writer(), config)
}

fn rig(ctl: &Controller, config: &Config) -> Rig {
    try_rig(ctl, config).expect("connects")
}

fn connect_error(ctl: &Controller, config: &Config) -> CaptureError {
    try_rig(ctl, config)
        .err()
        .expect("the connection is refused")
}

fn line(text: &str) -> Sent {
    Sent::Line(text.to_string())
}

/// The nanometres a status report shows for a move to `target_nm` on a board
/// with `steps` per mm: the nearest step, printed to a micrometre.
fn lands(target_nm: i64, steps: f64) -> i64 {
    let mm = target_nm as f64 / 1e6;
    let landed_mm = (mm * steps).round() / steps;
    (landed_mm * 1000.0).round() as i64 * 1000
}

fn no_unlock(ctl: &Controller) {
    assert!(
        !ctl.lines().iter().any(|l| l.contains("$X")),
        "{:?}",
        ctl.lines()
    );
}

mod capabilities {
    use super::*;

    fn caps(ctl: &Controller, axis: char) -> AxisCapabilities {
        let config = Config { axis, ..config() };
        rig(ctl, &config).axis.capabilities()
    }

    #[test]
    fn capabilities_follow_the_reported_settings_in_any_order() {
        let boards: [(char, f64, f64, f64); 3] = [
            ('Z', 800.0, 600.0, 100.0),
            ('X', 803.5, 3000.0, 200.0),
            ('Y', 250.0, 3000.0, 200.0),
        ];
        for (axis, steps, rate, travel) in boards {
            for homing in ["0", "1"] {
                for shuffle in 0..3 {
                    let ctl = Controller::grbl([803.5, 250.0, 800.0]);
                    ctl.setting(22, homing);
                    ctl.set(|i| match shuffle {
                        0 => i.settings.reverse(),
                        1 => i.settings.rotate_left(5),
                        _ => {}
                    });
                    let c = caps(&ctl, axis);
                    let speed = (rate * 1e6 / 60.0).round() as u64;
                    assert_eq!(c.resolution_pm, Some((1e9 / steps).round() as u64));
                    assert_eq!(c.min_step_nm, Some((1e6 / steps).ceil() as u64));
                    assert_eq!(c.speed_range_nm_per_s, Some((speed, speed)));
                    let expected = (homing == "1").then(|| (-(travel * 1e6) as i64, 0));
                    assert_eq!(c.travel_nm, expected, "{axis} homing {homing}");
                    assert_eq!(c.backlash_nm, None);
                    assert!(!c.burst);
                    assert_eq!(c.provenance, Provenance::Read);
                }
            }
        }
    }

    #[test]
    fn a_800_step_z_axis_has_the_stated_literals() {
        let c = caps(&Controller::grbl([800.0; 3]), 'Z');
        assert_eq!(c.resolution_pm, Some(1_250_000));
        assert_eq!(c.min_step_nm, Some(1250));
        assert_eq!(c.speed_range_nm_per_s, Some((10_000_000, 10_000_000)));
    }

    #[test]
    fn inch_reporting_is_refused_by_name() {
        let ctl = Controller::grbl([800.0; 3]);
        ctl.setting(13, "1");
        let err = connect_error(&ctl, &config());
        assert_eq!(err.kind, ErrorKind::Protocol);
        assert!(err.detail.contains("$13"), "{err}");
    }

    #[test]
    fn a_work_position_report_is_refused_by_name() {
        let ctl = Controller::grbl([800.0; 3]);
        ctl.set(|i| i.work_position = true);
        let err = connect_error(&ctl, &config());
        assert_eq!(err.kind, ErrorKind::Protocol);
        assert!(err.detail.contains("WPos"), "{err}");
    }

    #[test]
    fn laser_mode_refuses_a_spindle_output_and_only_that() {
        let ctl = Controller::grbl([800.0; 3]);
        ctl.setting(32, "1");
        let spindle = Config {
            output: Some(Output::Spindle),
            ..config()
        };
        let err = connect_error(&ctl, &spindle);
        assert_eq!(err.kind, ErrorKind::Unsupported);
        assert!(err.detail.contains("$32"), "{err}");
        let ctl = Controller::grbl([800.0; 3]);
        ctl.setting(32, "1");
        rig(&ctl, &coolant());
        let ctl = Controller::grbl([800.0; 3]);
        ctl.setting(32, "1");
        rig(&ctl, &config());
        no_unlock(&ctl);
    }

    #[test]
    fn the_trigger_reports_no_exposure_end() {
        let caps = rig(&Controller::grbl([800.0; 3]), &coolant())
            .trigger
            .capabilities();
        assert!(!caps.exposure_end_known);
        assert_eq!(caps.min_interval, None);
    }
}

mod moves {
    use super::*;

    #[test]
    fn a_move_sends_the_target_then_the_barrier_then_reads_one_status() {
        let ctl = Controller::grbl([800.0; 3]);
        let rig = rig(&ctl, &config());
        rig.axis.move_to(2_000_000).unwrap();
        assert_eq!(
            ctl.sent()[HANDSHAKE..],
            [line("G53 G0 Z2.0000"), line("G4 P0.01"), Sent::Byte(b'?')]
        );
        assert_eq!(ctl.state(), "Idle");
    }

    #[test]
    fn the_position_is_what_the_controller_reports_not_the_target() {
        for steps in [800.0, 803.5] {
            let ctl = Controller::grbl([steps; 3]);
            let rig = rig(&ctl, &config());
            for target in [1_000_000, -1_250_000, 0, 3_333_333] {
                rig.axis.move_to(target).unwrap();
                assert_eq!(rig.axis.position().unwrap(), lands(target, steps));
                assert_eq!(ctl.position_um(2) * 1000, lands(target, steps));
            }
        }
        // One step on a 803.5 step/mm axis puts the report off the target.
        let ctl = Controller::grbl([803.5; 3]);
        let rig = rig(&ctl, &config());
        rig.axis.move_to(1_000_000).unwrap();
        assert_eq!(rig.axis.position().unwrap(), 1_001_000);
    }

    #[test]
    fn both_directions_send_signed_millimetres_on_the_chosen_axis() {
        let ctl = Controller::grbl([800.0; 3]);
        let rig = rig(
            &ctl,
            &Config {
                axis: 'X',
                ..config()
            },
        );
        rig.axis.move_to(5_000_000).unwrap();
        rig.axis.move_to(-2_500_000).unwrap();
        assert_eq!(
            ctl.lines()[2..],
            ["G53 G0 X5.0000", "G4 P0.01", "G53 G0 X-2.5000", "G4 P0.01"]
        );
        assert_eq!(rig.axis.position().unwrap(), -2_500_000);
    }

    #[test]
    fn position_is_cached_between_moves() {
        let ctl = Controller::grbl([800.0; 3]);
        let rig = rig(&ctl, &config());
        let before = ctl.sent().len();
        assert_eq!(rig.axis.position().unwrap(), 0);
        assert_eq!(ctl.sent().len(), before);
    }
}

mod trigger {
    use super::*;

    fn fired(output: Option<Output>, pulse_ms: u64, ctl: &Controller) -> Vec<String> {
        let rig = rig(
            ctl,
            &Config {
                output,
                pulse_ms,
                ..config()
            },
        );
        let at = ctl.lines().len();
        rig.trigger.fire().unwrap();
        ctl.lines()[at..].to_vec()
    }

    #[test]
    fn coolant_pulses_m8_dwell_m9_for_two_lengths() {
        for (pulse_ms, dwell) in [(100, "G4 P0.1"), (250, "G4 P0.25")] {
            let ctl = Controller::grbl([800.0; 3]);
            let lines = fired(Some(Output::Coolant), pulse_ms, &ctl);
            assert_eq!(lines, ["M8", dwell, "M9", "G4 P0.01"]);
            assert!(!ctl.coolant());
        }
    }

    #[test]
    fn spindle_pulses_m3_with_the_maximum_speed_dwell_m5() {
        for (pulse_ms, dwell) in [(100, "G4 P0.1"), (250, "G4 P0.25")] {
            let ctl = Controller::grbl([800.0; 3]);
            ctl.setting(30, "255");
            let lines = fired(Some(Output::Spindle), pulse_ms, &ctl);
            assert_eq!(lines, ["M3 S255", dwell, "M5", "G4 P0.01"]);
            assert_eq!(ctl.spindle(), None);
        }
    }

    #[test]
    fn no_output_is_unsupported_and_writes_nothing() {
        let ctl = Controller::grbl([800.0; 3]);
        let rig = rig(&ctl, &config());
        let before = ctl.sent().len();
        let err = rig.trigger.fire().unwrap_err();
        assert_eq!(err.kind, ErrorKind::Unsupported);
        assert_eq!(ctl.sent().len(), before);
    }

    #[test]
    fn a_refused_pulse_is_a_trigger_failure_naming_the_code() {
        let ctl = Controller::grbl([800.0; 3]);
        let rig = rig(&ctl, &coolant());
        ctl.set(|i| i.state = "Alarm".into());
        let err = rig.trigger.fire().unwrap_err();
        assert_eq!(err.kind, ErrorKind::TriggerFailed);
        assert!(err.detail.contains("error:9"), "{err}");
    }
}

mod sequence {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use focusforge_capture::sequencer::{self, Event, RunControl, Settings};

    use super::*;

    const STEPS: f64 = 803.5;

    /// Odd millimetres: a board with 803.5 steps/mm stops one step off each.
    const ASCENDING: [i64; 5] = [1_000_000, 3_000_000, 5_000_000, 7_000_000, 9_000_000];

    /// A logged shot beside the position the controller held when it was logged.
    struct Logged {
        index: usize,
        target: i64,
        reported: i64,
        held: i64,
    }

    fn note(ctl: &Controller, shots: &mut Vec<Logged>, event: &Event) {
        if let Event::Shot { record, .. } = event {
            shots.push(Logged {
                index: record.index,
                target: record.target_nm,
                reported: record.reported_nm,
                held: ctl.position_um(2) * 1000,
            });
        }
    }

    /// Every logged position is the controller's own and none is the target.
    fn assert_reported(shots: &[Logged]) {
        assert!(!shots.is_empty());
        for s in shots {
            assert_eq!(s.reported, s.held, "shot {}", s.index);
            assert_ne!(s.reported, s.target, "shot {}", s.index);
        }
    }

    fn settings() -> Settings {
        Settings {
            settle: Duration::ZERO,
            prerun_nm: 500_000,
            post_shot: Duration::ZERO,
            frame_timeout: Duration::ZERO,
        }
    }

    fn motion(ctl: &Controller) -> Vec<String> {
        ctl.lines()
            .into_iter()
            .filter(|l| l.starts_with("G53"))
            .collect()
    }

    fn run(targets: &[i64]) -> Controller {
        let ctl = Controller::grbl([STEPS; 3]);
        let rig = rig(&ctl, &coolant());
        let out = tempfile::tempdir().unwrap();
        let control = RunControl::new(Arc::clone(&rig.axis));
        let mut shots = Vec::new();
        let summary = sequencer::run(
            &rig,
            targets,
            &settings(),
            out.path(),
            false,
            &control,
            |e| note(&ctl, &mut shots, &e),
        )
        .expect("the run completes");
        assert_eq!(summary.taken, targets.len());
        assert!(shots.iter().map(|s| s.target).eq(targets.iter().copied()));
        assert_reported(&shots);
        let log = std::fs::read_to_string(&summary.log).unwrap();
        assert_eq!(log.matches("\"read\"").count(), targets.len(), "{log}");
        ctl
    }

    fn mm(nm: i64) -> String {
        format!("G53 G0 Z{:.4}", nm as f64 / 1e6)
    }

    #[test]
    fn an_ascending_run_preruns_then_shoots_each_target_from_below() {
        let ctl = run(&ASCENDING);
        assert_eq!(
            motion(&ctl)[..3],
            [mm(500_000), mm(1_000_000), mm(3_000_000)]
        );
        assert_eq!(motion(&ctl).len(), 6);
        assert_eq!(ctl.lines().iter().filter(|l| *l == "M8").count(), 5);
        no_unlock(&ctl);
    }

    #[test]
    fn a_descending_run_preruns_above_and_comes_back_down() {
        let mut targets = ASCENDING;
        targets.reverse();
        let ctl = run(&targets);
        assert_eq!(
            motion(&ctl)[..3],
            [mm(9_500_000), mm(9_000_000), mm(7_000_000)]
        );
    }

    #[test]
    fn a_pause_and_resume_from_another_thread_reissues_the_prerun() {
        let targets = &ASCENDING[..4];
        let ctl = Controller::grbl([STEPS; 3]);
        let rig = rig(&ctl, &coolant());
        let out = tempfile::tempdir().unwrap();
        let control = Arc::new(RunControl::new(Arc::clone(&rig.axis)));
        let paused = Arc::new(AtomicBool::new(false));
        let paused_at: Arc<Mutex<Option<(usize, usize)>>> = Arc::new(Mutex::new(None));
        let helper = {
            let (control, paused) = (Arc::clone(&control), Arc::clone(&paused));
            std::thread::spawn(move || {
                while !paused.load(Ordering::SeqCst) {
                    std::thread::sleep(ms(1));
                }
                std::thread::sleep(ms(20));
                control.resume();
            })
        };
        let mut logged = Vec::new();
        let summary = sequencer::run(
            &rig,
            targets,
            &settings(),
            out.path(),
            false,
            &control,
            |e| {
                note(&ctl, &mut logged, &e);
                // Paused from the event, so the pause cannot miss the run.
                if matches!(e, Event::Shot { done: 2, .. }) {
                    std::thread::scope(|s| {
                        s.spawn(|| control.pause());
                    });
                }
                if e == Event::Paused {
                    let shots = ctl.lines().iter().filter(|l| *l == "M8").count();
                    *paused_at.lock().unwrap() = Some((motion(&ctl).len(), shots));
                    paused.store(true, Ordering::SeqCst);
                }
            },
        )
        .expect("the run completes");
        helper.join().unwrap();
        assert_eq!(summary.taken, 4);
        assert_eq!(logged.len(), 4);
        assert_reported(&logged);
        let (at, shots) = paused_at.lock().unwrap().expect("the pause took effect");
        // The shot after the resume starts with the prerun, then the target.
        let next = targets[shots];
        assert_eq!(motion(&ctl)[at..at + 2], [mm(next - 500_000), mm(next)]);
    }

    #[test]
    fn a_stop_between_shots_resumes_through_a_fresh_connection() {
        let targets = ASCENDING;
        let ctl = Controller::grbl([STEPS; 3]);
        let out = tempfile::tempdir().unwrap();
        let first = rig(&ctl, &coolant());
        let control = RunControl::new(Arc::clone(&first.axis));
        let mut shots = Vec::new();
        let err = sequencer::run(
            &first,
            &targets,
            &settings(),
            out.path(),
            false,
            &control,
            |e| {
                note(&ctl, &mut shots, &e);
                if matches!(e, Event::Shot { done: 2, .. }) {
                    control.stop().unwrap();
                }
            },
        )
        .expect_err("the run is stopped");
        assert!(
            matches!(err, sequencer::SequenceError::Stopped { done: 2, .. }),
            "{err}"
        );
        let bytes = ctl.bytes();
        assert_eq!(bytes[bytes.len() - 2..], [b'!', 0x18]);
        assert_eq!(bytes.iter().filter(|b| **b == b'!').count(), 1);

        let second = rig(&ctl, &coolant());
        let control = RunControl::new(Arc::clone(&second.axis));
        let summary = sequencer::run(
            &second,
            &targets,
            &settings(),
            out.path(),
            true,
            &control,
            |e| note(&ctl, &mut shots, &e),
        )
        .expect("the resumed run completes");
        assert_eq!((summary.taken, summary.total), (3, 5));
        assert!(shots.iter().map(|s| s.index).eq(0..5));
        assert!(shots.iter().all(|s| s.target == targets[s.index]));
        assert_reported(&shots);
        let log = std::fs::read_to_string(&summary.log).unwrap();
        assert_eq!(log.matches("\"read\"").count(), 5, "{log}");
        no_unlock(&ctl);
    }
}

mod panic_stop {
    use super::*;

    #[test]
    fn stop_writes_feed_hold_then_reset_and_the_next_call_reads_a_fresh_status() {
        let ctl = Controller::grbl([800.0; 3]);
        let rig = rig(&ctl, &config());
        rig.axis.move_to(1_000_000).unwrap();
        let before = ctl.sent().len();
        rig.axis.stop().unwrap();
        assert_eq!(ctl.sent()[before..], [Sent::Byte(b'!'), Sent::Byte(0x18)]);
        // An idle reset keeps the position; the fresh report restores it.
        assert_eq!(rig.axis.position().unwrap(), 1_000_000);
        assert_eq!(ctl.sent().last(), Some(&Sent::Byte(b'?')));
        rig.axis.move_to(2_000_000).unwrap();
        assert_eq!(rig.axis.position().unwrap(), 2_000_000);
        no_unlock(&ctl);
    }

    #[test]
    fn a_stop_during_a_move_ends_it_stopped_and_an_alarm_refuses_the_next_move() {
        let ctl = Controller::grbl([800.0; 3]);
        ctl.set(|i| i.hold_dwell = true);
        let rig = rig(&ctl, &config());
        let axis = Arc::clone(&rig.axis);
        let stopper = {
            let (ctl, axis) = (ctl.clone(), Arc::clone(&axis));
            std::thread::spawn(move || {
                while !ctl.lines().iter().any(|l| l == "G4 P0.01") {
                    std::thread::sleep(ms(1));
                }
                axis.stop().unwrap();
            })
        };
        let err = axis.move_to(1_000_000).unwrap_err();
        stopper.join().unwrap();
        assert_eq!(err.kind, ErrorKind::Stopped);
        let tail: Vec<_> = ctl.sent()[HANDSHAKE + 2..].to_vec();
        assert_eq!(tail, [Sent::Byte(b'!'), Sent::Byte(0x18)]);
        assert_eq!(ctl.state(), "Alarm");

        for refused in [axis.position().unwrap_err(), axis.move_to(0).unwrap_err()] {
            assert_eq!(refused.kind, ErrorKind::RefusedMove);
            assert!(refused.detail.contains("ALARM"), "{refused}");
        }
        assert_eq!(
            ctl.sent()
                .iter()
                .filter(|s| **s == Sent::Byte(b'?'))
                .count(),
            3
        );
        assert_eq!(
            ctl.lines().iter().filter(|l| l.starts_with("G53")).count(),
            1
        );
        no_unlock(&ctl);
    }

    /// Stops the axis as a status report is handed to the reader: after a
    /// move took note of the stops so far and before it writes its line.
    struct StopOnStatus {
        inner: Box<dyn Read + Send>,
        axis: Arc<OnceLock<Arc<dyn Axis>>>,
    }

    impl Read for StopOnStatus {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.inner.read(buf)?;
            if buf[..n].contains(&b'<')
                && let Some(axis) = self.axis.get()
            {
                axis.stop().expect("the stop is written");
            }
            Ok(n)
        }
    }

    #[test]
    fn a_stop_before_the_move_line_leaves_the_line_unwritten() {
        let ctl = Controller::grbl([800.0; 3]);
        let hook = Arc::new(OnceLock::new());
        let reader = StopOnStatus {
            inner: ctl.reader(),
            axis: Arc::clone(&hook),
        };
        let rig = connect(Box::new(reader), ctl.writer(), &config()).expect("connects");
        // A stop forgets the position, so the move asks for a report first.
        rig.axis.stop().unwrap();
        assert!(hook.set(Arc::clone(&rig.axis)).is_ok());
        let err = rig.axis.move_to(1_000_000).expect_err("stopped");
        assert_eq!(err.kind, ErrorKind::Stopped);
        assert!(!ctl.lines().iter().any(|l| l.starts_with("G53")));
    }
}

mod errors {
    use super::*;

    fn moving(ctl: &Controller) -> Rig {
        rig(ctl, &config())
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
    fn a_silent_controller_times_out_after_one_wake_up_reset() {
        let ctl = Controller::grbl([800.0; 3]);
        ctl.without_banner();
        ctl.set(|i| i.deaf = true);
        let err = connect_error(
            &ctl,
            &Config {
                banner_timeout: ms(60),
                ..config()
            },
        );
        assert_eq!(err.kind, ErrorKind::Timeout);
        assert_eq!(ctl.bytes(), [0x18]);
        no_unlock(&ctl);
    }

    #[test]
    fn a_board_that_does_not_reset_on_open_is_woken_by_one_reset() {
        let ctl = Controller::grbl([800.0; 3]);
        ctl.without_banner();
        rig(&ctl, &config());
        assert_eq!(ctl.bytes(), [0x18, b'?']);
    }

    #[test]
    fn a_grbl_09_banner_is_a_protocol_error_naming_the_version() {
        let ctl = Controller::grbl([800.0; 3]);
        ctl.with_banner("0.9j ['$' for help]");
        let err = connect_error(&ctl, &config());
        assert_eq!(err.kind, ErrorKind::Protocol);
        assert!(err.detail.contains("0.9"), "{err}");
    }

    #[test]
    fn an_alarm_at_connect_is_refused_naming_homing() {
        let ctl = Controller::grbl([800.0; 3]);
        ctl.set(|i| i.state = "Alarm".into());
        let err = connect_error(&ctl, &config());
        assert_eq!(err.kind, ErrorKind::RefusedMove);
        assert!(
            err.detail.contains("$H") && err.detail.contains("homing"),
            "{err}"
        );
        no_unlock(&ctl);
    }

    #[test]
    fn home_on_connect_sends_the_homing_cycle_only_when_homing_is_enabled() {
        let homing = Config {
            home_on_connect: true,
            ..config()
        };
        let ctl = Controller::grbl([800.0; 3]);
        ctl.setting(22, "1");
        ctl.set(|i| i.state = "Alarm".into());
        let rig = rig(&ctl, &homing);
        assert!(ctl.lines().contains(&"$H".to_string()));
        assert_eq!(rig.axis.position().unwrap(), 0);
        no_unlock(&ctl);

        let ctl = Controller::grbl([800.0; 3]);
        ctl.set(|i| i.state = "Alarm".into());
        let err = connect_error(&ctl, &homing);
        assert_eq!(err.kind, ErrorKind::RefusedMove);
        assert!(!ctl.lines().contains(&"$H".to_string()));
        no_unlock(&ctl);
    }

    #[test]
    fn an_error_reply_on_a_motion_line_carries_its_code() {
        let ctl = Controller::grbl([800.0; 3]);
        ctl.set(|i| i.error_on_motion = Some((1, 20)));
        let err = moving(&ctl).axis.move_to(1_000_000).unwrap_err();
        assert_eq!(err.kind, ErrorKind::RefusedMove);
        assert!(err.detail.contains("error:20"), "{err}");
        no_unlock(&ctl);
    }

    #[test]
    fn an_alarm_mid_move_carries_its_code() {
        let ctl = Controller::grbl([800.0; 3]);
        ctl.set(|i| i.alarm_on_dwell = Some(2));
        let err = moving(&ctl).axis.move_to(1_000_000).unwrap_err();
        assert_eq!(err.kind, ErrorKind::RefusedMove);
        assert!(err.detail.contains("ALARM:2"), "{err}");
        no_unlock(&ctl);
    }

    #[test]
    fn an_unparseable_status_is_a_protocol_error_at_connect_and_mid_run() {
        let ctl = Controller::grbl([800.0; 3]);
        ctl.set(|i| i.garbage_status = true);
        assert_eq!(connect_error(&ctl, &config()).kind, ErrorKind::Protocol);

        let ctl = Controller::grbl([800.0; 3]);
        let rig = moving(&ctl);
        ctl.set(|i| i.garbage_status = true);
        let err = rig.axis.move_to(1_000_000).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Protocol);
        assert!(err.detail.contains("abc"), "{err}");
    }

    #[test]
    fn a_move_that_never_completes_times_out() {
        let ctl = Controller::grbl([800.0; 3]);
        ctl.set(|i| i.hold_dwell = true);
        let rig = rig(
            &ctl,
            &Config {
                motion_timeout: ms(120),
                ..config()
            },
        );
        let began = std::time::Instant::now();
        let err = rig.axis.move_to(1_000_000).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Timeout);
        assert!(began.elapsed() >= ms(120));
    }

    #[test]
    fn a_link_closed_mid_move_is_not_connected() {
        let ctl = Controller::grbl([800.0; 3]);
        ctl.set(|i| i.eof_on_motion = Some(1));
        let err = moving(&ctl).axis.move_to(1_000_000).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotConnected);
        no_unlock(&ctl);
    }

    #[test]
    fn settings_description_defaults_are_the_parsers_starting_values() {
        rows::assert_defaults_match(&settings(), &toml::Table::new(), parse_settings);
    }

    #[test]
    fn trigger_output_accepts_none_coolant_and_spindle() {
        let table = |text: &str| -> toml::Table { toml::from_str(text).unwrap() };
        let output = |value: &str| {
            parse_settings(&table(&format!(
                "port = \"p\"\ntrigger_output = \"{value}\""
            )))
            .map(|config| config.output)
        };
        assert_eq!(output("coolant").unwrap(), Some(Output::Coolant));
        assert_eq!(output("spindle").unwrap(), Some(Output::Spindle));
        assert_eq!(output("none").unwrap(), None);
        assert_eq!(
            output("none").unwrap(),
            parse_settings(&table("port = \"p\"")).unwrap().output
        );
        let err = output("laser").unwrap_err().to_string();
        assert!(
            err.contains("coolant") && err.contains("spindle") && err.contains("none"),
            "{err}"
        );
    }

    #[test]
    fn settings_are_read_and_refused_by_key() {
        let table = |text: &str| -> toml::Table { toml::from_str(text).unwrap() };
        let config = parse_settings(&table(
            "port = \"/dev/ttyACM0\"\nbaud = 250000\naxis = \"X\"\ntrigger_output = \"spindle\"\n\
             pulse_ms = 250\nbanner_timeout_s = 5\nmotion_timeout_s = 12.5\nhome_on_connect = true",
        ))
        .unwrap();
        assert_eq!(config.port, "/dev/ttyACM0");
        assert_eq!((config.baud, config.axis), (250_000, 'X'));
        assert_eq!(config.output, Some(Output::Spindle));
        assert_eq!(config.pulse_ms, 250);
        assert_eq!(config.banner_timeout, Duration::from_secs(5));
        assert_eq!(config.motion_timeout, Duration::from_millis(12_500));
        assert!(config.home_on_connect);
        let defaults = parse_settings(&table("port = \"/dev/ttyACM0\"")).unwrap();
        assert_eq!(
            (defaults.baud, defaults.axis, defaults.output),
            (115_200, 'Z', None)
        );
        assert_eq!(defaults.pulse_ms, 100);
        assert_eq!(defaults.banner_timeout, Duration::from_secs(3));
        assert_eq!(defaults.motion_timeout, Duration::from_secs(60));
        assert!(!defaults.home_on_connect);
        for (text, key) in [
            ("", "port"),
            ("port = 3", "port"),
            ("port = \"p\"\nspeed = 1", "speed"),
            ("port = \"p\"\nbaud = \"fast\"", "baud"),
            ("port = \"p\"\nbaud = 0", "baud"),
            ("port = \"p\"\naxis = \"A\"", "axis"),
            ("port = \"p\"\naxis = 2", "axis"),
            ("port = \"p\"\ntrigger_output = \"laser\"", "trigger_output"),
            ("port = \"p\"\npulse_ms = 0", "pulse_ms"),
            ("port = \"p\"\npulse_ms = 1.5", "pulse_ms"),
            ("port = \"p\"\nbanner_timeout_s = 0", "banner_timeout_s"),
            ("port = \"p\"\nmotion_timeout_s = nan", "motion_timeout_s"),
            ("port = \"p\"\nhome_on_connect = \"yes\"", "home_on_connect"),
        ] {
            let err = parse_settings(&table(text)).unwrap_err();
            assert!(
                matches!(&err, OpenError::Settings { key: k, .. } if k == key),
                "{text}: {err}"
            );
        }
    }
}

mod connection_test {
    use focusforge_capture::setup::{self, Outcome};
    use focusforge_capture::{Frame, FrameSource, FrameSourceCapabilities};

    use super::*;

    /// A frame source that always has the frame the trigger asked for.
    struct OneFrame;

    impl FrameSource for OneFrame {
        fn capabilities(&self) -> FrameSourceCapabilities {
            FrameSourceCapabilities::default()
        }
        fn start(&self) -> Result<(), CaptureError> {
            Ok(())
        }
        fn stop(&self) -> Result<(), CaptureError> {
            Ok(())
        }
        fn next_frame(&self, _: Duration) -> Result<Frame, CaptureError> {
            Ok(Frame {
                path: "shot.tif".into(),
                captured_at: None,
            })
        }
    }

    fn report(config: &Config) -> setup::TestReport {
        let ctl = Controller::grbl([800.0; 3]);
        let mut rig = rig(&ctl, config);
        rig.frames = Some(Arc::new(OneFrame));
        setup::connection_test(&rig, ms(100), || false, |_| {})
    }

    #[test]
    fn the_test_passes_with_an_output_and_reports_a_missing_trigger_without_one() {
        assert_eq!(report(&coolant()).outcome, Outcome::Ok);
        let report = report(&config());
        assert_eq!(report.outcome, Outcome::CapabilityMissing);
        let fire = report.steps.iter().find(|s| s.name == "fire").unwrap();
        let setup::StepStatus::NotChecked(why) = &fire.status else {
            panic!("fire is not checked: {fire}");
        };
        assert!(why.contains("trigger_output"), "{why}");
    }

    #[test]
    fn a_missing_port_is_device_not_found_and_a_silent_controller_not_responding() {
        let table: toml::Table = toml::from_str("port = \"/dev/ttyNOSUCHPORT0\"").unwrap();
        let OpenError::Device(missing) = open(&table).err().expect("no such device") else {
            panic!("a device error");
        };
        assert_eq!(
            Outcome::from_connect_error(missing.kind),
            Outcome::DeviceNotFound
        );

        let ctl = Controller::grbl([800.0; 3]);
        ctl.without_banner();
        ctl.set(|i| i.deaf = true);
        let silent = connect_error(
            &ctl,
            &Config {
                banner_timeout: ms(40),
                ..config()
            },
        );
        assert_eq!(
            Outcome::from_connect_error(silent.kind),
            Outcome::DeviceNotResponding
        );
    }
}
