// SPDX-License-Identifier: GPL-3.0-or-later
//! One body per contract case, run against the simulator backend in process
//! and against the reference driver through the `process` backend, both from
//! the same simulator settings.
#![cfg(all(feature = "process", feature = "simulator"))]

mod common;

use std::thread;
use std::time::{Duration, Instant};

use common::{Backend, frames_dir, sim};
use focusforge_capture::{
    AxisCapabilities, AxisUnit, ErrorKind, FrameSourceCapabilities, Provenance, TriggerCapabilities,
};
use tempfile::TempDir;

const MM: i64 = 1_000_000;
/// The simulator's travel starts here.
const HOME: i64 = -10 * MM;

macro_rules! contract {
    ($case:ident, $in_process:ident, $over_process:ident) => {
        #[test]
        fn $in_process() {
            $case(Backend::InProcess);
        }

        #[test]
        fn $over_process() {
            $case(Backend::OverProcess);
        }
    };
}

fn arrival(backend: Backend) {
    let out = TempDir::new().unwrap();
    let rig = backend.open(&sim(""), out.path());
    assert_eq!(rig.axis.position().unwrap(), HOME);
    // Up, down, up, down.
    for target in [-9 * MM, -9_500_000, -8 * MM, HOME] {
        rig.axis.move_to(target).unwrap();
        assert_eq!(rig.axis.position().unwrap(), target);
    }
}
contract!(
    arrival,
    contract_arrival_in_process,
    contract_arrival_over_process
);

fn stop_ends_a_timed_move(backend: Backend) {
    let out = TempDir::new().unwrap();
    let rig = backend.open(&sim(""), out.path());
    let axis = rig.axis.clone();
    let stopper = thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        axis.stop().unwrap();
    });
    let began = Instant::now();
    // 100 mm at 20 mm/s: five seconds unless stopped.
    let err = rig.axis.move_to(90 * MM).expect_err("the move is stopped");
    stopper.join().unwrap();
    assert_eq!(err.kind, ErrorKind::Stopped, "{err}");
    assert!(
        began.elapsed() < Duration::from_secs(3),
        "{:?}",
        began.elapsed()
    );
    let reached = rig.axis.position().unwrap();
    assert!(reached > HOME && reached < 90 * MM, "{reached}");
}
contract!(
    stop_ends_a_timed_move,
    contract_stop_ends_a_timed_move_in_process,
    contract_stop_ends_a_timed_move_over_process
);

fn capabilities_are_the_simulators(backend: Backend) {
    let out = TempDir::new().unwrap();
    let rig = backend.open(&sim(""), out.path());
    assert_eq!(
        rig.axis.capabilities(),
        AxisCapabilities {
            min_step_nm: Some(1_000),
            speed_range_nm_per_s: Some((20 * MM as u64, 20 * MM as u64)),
            travel_nm: Some((HOME, 100 * MM)),
            provenance: Provenance::Counted,
            ..AxisCapabilities::default()
        }
    );
    assert_eq!(rig.trigger.capabilities(), TriggerCapabilities::default());
    let source = rig
        .frames
        .as_ref()
        .expect("the simulator has a frame source");
    assert_eq!(
        source.capabilities(),
        FrameSourceCapabilities {
            reports_capture_time: true,
            can_request_capture: true,
        }
    );
}
contract!(
    capabilities_are_the_simulators,
    contract_capabilities_in_process,
    contract_capabilities_over_process
);

fn frames_arrive_once_in_fire_order(backend: Backend) {
    let out = TempDir::new().unwrap();
    let rig = backend.open(&sim("frames_span_mm = [2.0, 5]"), out.path());
    let source = rig.frames.as_ref().expect("a frame source");
    source.start().unwrap();
    // The span lays source frames 0 and 7 at its ends, 2 at 3 mm.
    let fired = [(2 * MM, 0), (5 * MM, 7), (3 * MM, 2)];
    for (at, _) in fired {
        rig.axis.move_to(at).unwrap();
        rig.trigger.fire().unwrap();
    }
    for (_, index) in fired {
        let frame = source.next_frame(Duration::from_secs(5)).unwrap();
        let source_bytes = std::fs::read(frames_dir().join(format!("{index:02}.tif"))).unwrap();
        assert_eq!(
            std::fs::read(&frame.path).unwrap(),
            source_bytes,
            "frame {index}"
        );
        assert!(
            frame.path.starts_with(out.path()),
            "{}",
            frame.path.display()
        );
        assert!(frame.captured_at.is_some());
    }
    let extra = source.next_frame(Duration::from_millis(150)).unwrap_err();
    assert_eq!(extra.kind, ErrorKind::NoFrameArrived, "{extra}");
}
contract!(
    frames_arrive_once_in_fire_order,
    contract_frames_in_process,
    contract_frames_over_process
);

fn frame_source_stop_wakes_a_waiting_call(backend: Backend) {
    let out = TempDir::new().unwrap();
    let rig = backend.open(&sim(""), out.path());
    let source = rig.frames.clone().expect("a frame source");
    source.start().unwrap();
    let waiter = {
        let source = source.clone();
        thread::spawn(move || {
            let began = Instant::now();
            (source.next_frame(Duration::from_secs(10)), began.elapsed())
        })
    };
    thread::sleep(Duration::from_millis(60));
    source.stop().unwrap();
    let (result, waited) = waiter.join().unwrap();
    assert_eq!(result.unwrap_err().kind, ErrorKind::Stopped);
    assert!(waited < Duration::from_secs(3), "{waited:?}");
}
contract!(
    frame_source_stop_wakes_a_waiting_call,
    contract_frame_stop_in_process,
    contract_frame_stop_over_process
);

fn a_move_outside_travel_keeps_the_position(backend: Backend) {
    let out = TempDir::new().unwrap();
    let rig = backend.open(&sim(""), out.path());
    rig.axis.move_to(-5 * MM).unwrap();
    for target in [200 * MM, HOME - 1] {
        let err = rig.axis.move_to(target).unwrap_err();
        assert_eq!(err.kind, ErrorKind::OutOfTravel, "{err}");
        assert_eq!(rig.axis.position().unwrap(), -5 * MM);
    }
}
contract!(
    a_move_outside_travel_keeps_the_position,
    contract_out_of_travel_in_process,
    contract_out_of_travel_over_process
);

fn a_refused_move_is_one_shot(backend: Backend) {
    let out = TempDir::new().unwrap();
    let rig = backend.open(&sim("fault = \"refuse-move\""), out.path());
    let err = rig.axis.move_to(-9 * MM).unwrap_err();
    assert_eq!(err.kind, ErrorKind::RefusedMove, "{err}");
    assert_eq!(rig.axis.position().unwrap(), HOME);
    rig.axis.move_to(-9 * MM).unwrap();
    assert_eq!(rig.axis.position().unwrap(), -9 * MM);
}
contract!(
    a_refused_move_is_one_shot,
    contract_refuse_move_in_process,
    contract_refuse_move_over_process
);

fn a_misfire_is_a_trigger_failure(backend: Backend) {
    let out = TempDir::new().unwrap();
    let rig = backend.open(&sim("fault = \"trigger-failed\""), out.path());
    assert!(rig.trigger.capabilities().exposure_end_known);
    let err = rig.trigger.fire().unwrap_err();
    assert_eq!(err.kind, ErrorKind::TriggerFailed, "{err}");
    rig.trigger.fire().expect("the misfire is one-shot");
}
contract!(
    a_misfire_is_a_trigger_failure,
    contract_trigger_failed_in_process,
    contract_trigger_failed_over_process
);

fn a_disconnect_is_sticky_on_every_call(backend: Backend) {
    let out = TempDir::new().unwrap();
    let rig = backend.open(&sim("fault = \"device-not-responding\""), out.path());
    let source = rig.frames.as_ref().expect("a frame source");
    for round in 0..2 {
        let kinds = [
            rig.axis.position().unwrap_err().kind,
            rig.axis.move_to(-9 * MM).unwrap_err().kind,
            rig.axis.stop().unwrap_err().kind,
            rig.trigger.fire().unwrap_err().kind,
            source.start().unwrap_err().kind,
            source.stop().unwrap_err().kind,
        ];
        assert_eq!(kinds, [ErrorKind::NotConnected; 6], "round {round}");
    }
}
contract!(
    a_disconnect_is_sticky_on_every_call,
    contract_disconnect_in_process,
    contract_disconnect_over_process
);

/// Whole degrees; the simulator's turntable travel starts at the low end.
const TURNTABLE: &str = "turntable_degrees = [-90, 270]";

fn second_axis_capabilities(backend: Backend) {
    let out = TempDir::new().unwrap();
    let rig = backend.open(&sim(TURNTABLE), out.path());
    let second = rig.second_axis.expect("the turntable is a second axis");
    assert_eq!(
        second.capabilities(),
        AxisCapabilities {
            unit: AxisUnit::Named("degrees".into()),
            min_step_nm: Some(1),
            speed_range_nm_per_s: Some((180, 180)),
            travel_nm: Some((-90, 270)),
            provenance: Provenance::Counted,
            ..AxisCapabilities::default()
        }
    );
}
contract!(
    second_axis_capabilities,
    contract_second_axis_capabilities_in_process,
    contract_second_axis_capabilities_over_process
);

fn second_axis_arrival(backend: Backend) {
    let out = TempDir::new().unwrap();
    let rig = backend.open(&sim(TURNTABLE), out.path());
    let second = rig.second_axis.expect("a second axis");
    assert_eq!(second.position().unwrap(), -90);
    for target in [0, 180, -45] {
        second.move_to(target).unwrap();
        assert_eq!(second.position().unwrap(), target);
    }
}
contract!(
    second_axis_arrival,
    contract_second_axis_arrival_in_process,
    contract_second_axis_arrival_over_process
);

fn second_axis_stop(backend: Backend) {
    let out = TempDir::new().unwrap();
    let rig = backend.open(&sim(TURNTABLE), out.path());
    let second = rig.second_axis.expect("a second axis");
    let stopper = {
        let second = second.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            second.stop().unwrap();
        })
    };
    let began = Instant::now();
    // 360 degrees at 180 degrees/s: two seconds unless stopped.
    let err = second.move_to(270).expect_err("the move is stopped");
    stopper.join().unwrap();
    assert_eq!(err.kind, ErrorKind::Stopped, "{err}");
    assert!(
        began.elapsed() < Duration::from_millis(1500),
        "{:?}",
        began.elapsed()
    );
    let reached = second.position().unwrap();
    assert!(reached > -90 && reached < 270, "{reached}");
}
contract!(
    second_axis_stop,
    contract_second_axis_stop_in_process,
    contract_second_axis_stop_over_process
);

fn second_axis_axes_are_independent(backend: Backend) {
    let out = TempDir::new().unwrap();
    let rig = backend.open(&sim(TURNTABLE), out.path());
    let second = rig.second_axis.expect("a second axis");
    rig.axis.move_to(-5 * MM).unwrap();
    second.move_to(90).unwrap();
    assert_eq!(rig.axis.position().unwrap(), -5 * MM);
    rig.axis.move_to(-8 * MM).unwrap();
    assert_eq!(second.position().unwrap(), 90);
    let err = second.move_to(300).unwrap_err();
    assert_eq!(err.kind, ErrorKind::OutOfTravel, "{err}");
    assert_eq!(second.position().unwrap(), 90);
}
contract!(
    second_axis_axes_are_independent,
    contract_second_axis_independent_in_process,
    contract_second_axis_independent_over_process
);
