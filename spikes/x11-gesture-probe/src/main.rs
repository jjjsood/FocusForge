// SPDX-License-Identifier: GPL-3.0-only

//! Opens an X11 window and prints every XInput 2.4 pinch and swipe gesture
//! event it receives.

use std::error::Error;
use std::io::{Stdout, Write};
use std::process::ExitCode;

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{
    self, ConnectionExt as _, Device, DeviceClassData, EventMask, GesturePinchBeginEvent,
    GestureSwipeBeginEvent, XIEventMask,
};
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateWindowAux, PropMode, WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

fn main() -> ExitCode {
    match run(&mut std::io::stdout()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("x11-gesture-probe: {reason}");
            ExitCode::FAILURE
        }
    }
}

fn run(out: &mut Stdout) -> Result<(), Box<dyn Error>> {
    let (conn, screen) = x11rb::connect(None)
        .map_err(|e| format!("cannot open the X display named by DISPLAY: {e}"))?;
    if conn
        .extension_information(xinput::X11_EXTENSION_NAME)?
        .is_none()
    {
        return Err("the X server has no XInput extension".into());
    }
    let version = conn.xinput_xi_query_version(2, 4)?.reply()?;
    let (major, minor) = (version.major_version, version.minor_version);
    writeln!(out, "XInput {major}.{minor}")?;
    if !supports_gestures(major, minor) {
        return Err("gesture events need XInput 2.4".into());
    }

    for device in conn.xinput_xi_query_device(Device::ALL)?.reply()?.infos {
        let gestures = |c: &xinput::DeviceClass| matches!(c.data, DeviceClassData::Gesture(_));
        if device.classes.iter().any(gestures) {
            let name = String::from_utf8_lossy(&device.name);
            writeln!(out, "gesture device {}: {name}", device.deviceid)?;
        }
    }

    let root = &conn.setup().roots[screen];
    let window = conn.generate_id()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        root.root,
        0,
        0,
        600,
        400,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new().background_pixel(root.white_pixel),
    )?;
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"x11-gesture-probe",
    )?;
    conn.map_window(window)?;
    let mask = EventMask {
        deviceid: Device::ALL_MASTER.into(),
        mask: gesture_mask().map(XIEventMask::from).to_vec(),
    };
    conn.xinput_xi_select_events(window, &[mask])?
        .check()
        .map_err(|e| format!("the server refused the gesture selection: {e}"))?;
    writeln!(out, "window ready, Ctrl-C quits")?;

    loop {
        let line = match conn.wait_for_event()? {
            Event::XinputGesturePinchBegin(e) => pinch_line("pinch begin", &e),
            Event::XinputGesturePinchUpdate(e) => pinch_line("pinch update", &e),
            Event::XinputGesturePinchEnd(e) => pinch_line("pinch end", &e),
            Event::XinputGestureSwipeBegin(e) => swipe_line("swipe begin", &e),
            Event::XinputGestureSwipeUpdate(e) => swipe_line("swipe update", &e),
            Event::XinputGestureSwipeEnd(e) => swipe_line("swipe end", &e),
            Event::Error(e) => return Err(format!("X error: {e:?}").into()),
            _ => continue,
        };
        writeln!(out, "{line}")?;
    }
}

/// Whether a server granting XInput `major.minor` delivers gesture events.
fn supports_gestures(major: u16, minor: u16) -> bool {
    (major, minor) >= (2, 4)
}

/// The XInput selection mask of the pinch and swipe gesture events: bit `n`
/// is event `n`, and swipe end is 32, so the mask takes two words.
fn gesture_mask() -> [u32; 2] {
    let mut words = [0; 2];
    for event in xinput::GESTURE_PINCH_BEGIN_EVENT..=xinput::GESTURE_SWIPE_END_EVENT {
        words[usize::from(event / 32)] |= 1 << (event % 32);
    }
    words
}

/// A 16.16 fixed-point protocol value.
fn fixed(value: i32) -> f64 {
    f64::from(value) / 65536.0
}

fn pinch_line(name: &str, e: &GesturePinchBeginEvent) -> String {
    format!(
        "{name} fingers={} deviceid={} sourceid={} time={} delta_x={} delta_y={} scale={} \
         delta_angle={} flags={}",
        e.detail,
        e.deviceid,
        e.sourceid,
        e.time,
        fixed(e.delta_x),
        fixed(e.delta_y),
        fixed(e.scale),
        fixed(e.delta_angle),
        u32::from(e.flags),
    )
}

fn swipe_line(name: &str, e: &GestureSwipeBeginEvent) -> String {
    format!(
        "{name} fingers={} deviceid={} sourceid={} time={} delta_x={} delta_y={} flags={}",
        e.detail,
        e.deviceid,
        e.sourceid,
        e.time,
        fixed(e.delta_x),
        fixed(e.delta_y),
        u32::from(e.flags),
    )
}

#[cfg(test)]
mod tests {
    // tier: synthetic; layer: probe
    #[test]
    fn gestures_need_xinput_2_4() {
        assert!(!super::supports_gestures(2, 3));
        assert!(super::supports_gestures(2, 4));
        assert!(super::supports_gestures(3, 0));
    }

    // tier: synthetic; layer: probe
    #[test]
    fn the_mask_selects_events_27_to_32() {
        assert_eq!(super::gesture_mask(), [0xf800_0000, 0x1]);
    }
}
