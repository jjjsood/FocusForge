// SPDX-License-Identifier: GPL-3.0-only

//! Trackpad pinches under X11, read on a connection of their own beside the
//! window system's: its event loop delivers none there.

use std::sync::{Arc, Mutex};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::{ConnectError, ConnectionError, ReplyError};
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{self, ConnectionExt as _, Device, EventMask, XIEventMask};
use x11rb::rust_connection::RustConnection;

use crate::input_map::{Pinch, PointerKind};

/// The pinches read and not yet delivered to the UI thread.
pub(crate) type Waiting = Arc<Mutex<Vec<Pinch>>>;

/// Why this display gives no pinches.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Unavailable {
    #[error("cannot open the X display: {0}")]
    Connect(#[from] ConnectError),
    #[error(transparent)]
    Connection(#[from] ConnectionError),
    #[error(transparent)]
    Reply(#[from] ReplyError),
    #[error("the X server has no XInput extension")]
    NoXInput,
    #[error("the X server has XInput {0}.{1}, pinch gestures need 2.4")]
    TooOld(u16, u16),
    #[error("cannot start the reader thread: {0}")]
    Thread(#[from] std::io::Error),
}

/// Opens a second connection to `DISPLAY` and reads its pinches on a thread
/// of their own, which calls `wake` when `Waiting` gets its first entry.
/// [`select`] names the windows to read them from.
pub(crate) fn listen(
    wake: impl Fn(&Waiting) + Send + 'static,
) -> Result<Arc<RustConnection>, Unavailable> {
    let connection = Arc::new(open(None)?);
    let reader = connection.clone();
    std::thread::Builder::new()
        .name("x11-pinch".into())
        .spawn(move || read(|| reader.wait_for_event(), &Waiting::default(), wake))?;
    Ok(connection)
}

/// Asks for the pinches over `window`. The reply is not awaited: a refusal
/// reaches the reader as an error event.
pub(crate) fn select(connection: &RustConnection, window: u32) -> Result<(), ConnectionError> {
    let pinches = 1u32 << xinput::GESTURE_PINCH_BEGIN_EVENT
        | 1 << xinput::GESTURE_PINCH_UPDATE_EVENT
        | 1 << xinput::GESTURE_PINCH_END_EVENT;
    let mask = EventMask {
        deviceid: Device::ALL_MASTER.into(),
        mask: vec![XIEventMask::from(pinches)],
    };
    connection.xinput_xi_select_events(window, &[mask])?;
    connection.flush()
}

/// Whether a server with XInput `version`, `None` without the extension,
/// delivers pinch gestures.
fn supported(version: Option<(u16, u16)>) -> Result<(), Unavailable> {
    match version {
        None => Err(Unavailable::NoXInput),
        Some(version) if version < (2, 4) => Err(Unavailable::TooOld(version.0, version.1)),
        Some(_) => Ok(()),
    }
}

/// A connection to `display` that has agreed on pinch gestures with the
/// server.
fn open(display: Option<&str>) -> Result<RustConnection, Unavailable> {
    let (connection, _) = x11rb::connect(display)?;
    let version = match connection.extension_information(xinput::X11_EXTENSION_NAME)? {
        Some(_) => {
            let reply = connection.xinput_xi_query_version(2, 4)?.reply()?;
            Some((reply.major_version, reply.minor_version))
        }
        None => None,
    };
    supported(version)?;
    Ok(connection)
}

/// The pinch `event` stands for. A cancelled gesture ends like any other; a
/// start or update without a positive scale stands for nothing.
fn translate(event: &Event) -> Option<Pinch> {
    let (kind, event) = match event {
        Event::XinputGesturePinchBegin(event) => (PointerKind::Down, event),
        Event::XinputGesturePinchUpdate(event) => (PointerKind::Move, event),
        Event::XinputGesturePinchEnd(event) => (PointerKind::Up, event),
        _ => return None,
    };
    if kind != PointerKind::Up && event.scale <= 0 {
        return None;
    }
    // 16.16 fixed point.
    let fixed = |value: i32| (f64::from(value) / 65536.0) as f32;
    Some(Pinch {
        window: u64::from(event.event),
        kind,
        scale: fixed(event.scale),
        x: fixed(event.event_x),
        y: fixed(event.event_y),
        // XWayland sends the compositor's one movement as both pairs; the
        // unaccelerated one is the nearer to a two-finger scroll on Xorg.
        dx: fixed(event.delta_unaccel_x),
        dy: fixed(event.delta_unaccel_y),
    })
}

/// Queues the pinches among the events `next` yields until it fails, and
/// calls `wake` when the queue gets its first entry. An update replaces the
/// same window's update at the end of the queue and takes over its movement.
fn read(
    mut next: impl FnMut() -> Result<Event, ConnectionError>,
    waiting: &Waiting,
    wake: impl Fn(&Waiting),
) {
    let mut reported = false;
    loop {
        let event = match next() {
            Ok(event) => event,
            Err(reason) => {
                tracing::debug!("trackpad pinch stopped: {reason}");
                return;
            }
        };
        if let Event::Error(error) = &event
            && !reported
        {
            reported = true;
            tracing::debug!("trackpad pinch: X error {error:?}");
        }
        let Some(pinch) = translate(&event) else {
            continue;
        };
        let mut queue = waiting.lock().expect(QUEUE_LOCK);
        let was_empty = queue.is_empty();
        match queue.last_mut() {
            Some(last)
                if last.kind == PointerKind::Move
                    && pinch.kind == PointerKind::Move
                    && last.window == pinch.window =>
            {
                *last = Pinch {
                    dx: last.dx + pinch.dx,
                    dy: last.dy + pinch.dy,
                    ..pinch
                };
            }
            _ => queue.push(pinch),
        }
        drop(queue);
        if was_empty {
            wake(waiting);
        }
    }
}

/// Takes the queued pinches, oldest first.
pub(crate) fn take(waiting: &Waiting) -> Vec<Pinch> {
    std::mem::take(&mut waiting.lock().expect(QUEUE_LOCK))
}

const QUEUE_LOCK: &str = "no code panics while it holds the pinch queue";

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use x11rb::protocol::ErrorKind;
    use x11rb::protocol::xinput::{GesturePinchBeginEvent, GesturePinchEventFlags};
    use x11rb::x11_utils::X11Error;

    use super::*;

    /// A pinch event of `window`, `scale` and the position in whole units of
    /// 1/65536 as the protocol carries them.
    fn raw(window: u32, scale: f64, x: f64, y: f64) -> GesturePinchBeginEvent {
        let fixed = |value: f64| (value * 65536.0).round() as i32;
        GesturePinchBeginEvent {
            event: window,
            scale: fixed(scale),
            event_x: fixed(x),
            event_y: fixed(y),
            ..Default::default()
        }
    }

    /// `event` with the fingers' centre moved by `(dx, dy)`.
    fn moved(event: GesturePinchBeginEvent, dx: f64, dy: f64) -> GesturePinchBeginEvent {
        let fixed = |value: f64| (value * 65536.0).round() as i32;
        GesturePinchBeginEvent {
            // Unlike the unaccelerated pair, so that taking it shows.
            delta_x: fixed(3.0 * dx),
            delta_y: fixed(3.0 * dy),
            delta_unaccel_x: fixed(dx),
            delta_unaccel_y: fixed(dy),
            ..event
        }
    }

    /// What `read` hands the UI thread for `events`, the queue drained at
    /// every wake or only after the last event.
    fn delivered(events: &[Event], drain_at_wake: bool) -> Vec<Pinch> {
        let waiting = Waiting::default();
        let out = RefCell::new(Vec::new());
        let mut events = events.iter().cloned();
        read(
            || events.next().ok_or(ConnectionError::UnknownError),
            &waiting,
            |waiting| {
                if drain_at_wake {
                    out.borrow_mut().append(&mut waiting.lock().unwrap());
                }
            },
        );
        let mut out = out.into_inner();
        out.append(&mut waiting.lock().unwrap());
        out
    }

    #[test]
    fn translation() {
        use Event::{
            XinputGesturePinchBegin as Begin, XinputGesturePinchEnd as End,
            XinputGesturePinchUpdate as Update,
        };
        use PointerKind::{Down, Move, Up};

        let cancelled = GesturePinchBeginEvent {
            flags: GesturePinchEventFlags::GESTURE_PINCH_CANCELLED,
            ..raw(7, 0.5, 3.0, 4.0)
        };
        let events = [
            Begin(raw(7, 1.0, 10.25, 20.5)),
            Update(moved(raw(7, 1.3, 11.0, 21.0), 2.5, -1.25)),
            Update(raw(7, 0.0, 11.5, 21.0)),
            Update(raw(7, -2.0, 11.5, 21.0)),
            Update(moved(raw(7, 1.7, 12.75, 22.125), 4.0, 0.5)),
            End(raw(7, 1.7, 12.75, 22.125)),
            Begin(raw(7, 0.0, 1.0, 1.0)),
            Begin(raw(7, -1.0, 1.0, 1.0)),
            Begin(raw(7, 1.0, 3.0, 4.0)),
            Update(raw(7, 0.5, 3.0, 4.0)),
            End(cancelled),
            Begin(raw(9, 1.0, 5.0, 6.0)),
            Update(raw(9, 0.9, 5.0, 6.0)),
            Update(raw(7, 0.8, 3.0, 4.0)),
            Update(moved(raw(9, 0.7, 5.0, 6.0), -3.0, 7.0)),
            Update(moved(raw(9, 0.6, 5.0, 6.0), -0.5, -2.0)),
            End(raw(9, 0.6, 5.0, 6.0)),
        ];
        let pinch = |window, kind, scale: f64, x, y| Pinch {
            window,
            kind,
            scale: ((scale * 65536.0).round() / 65536.0) as f32,
            x,
            y,
            dx: 0.0,
            dy: 0.0,
        };
        let by = |pinch: Pinch, dx, dy| Pinch { dx, dy, ..pinch };
        let expected = [
            pinch(7, Down, 1.0, 10.25, 20.5),
            by(pinch(7, Move, 1.3, 11.0, 21.0), 2.5, -1.25),
            by(pinch(7, Move, 1.7, 12.75, 22.125), 4.0, 0.5),
            pinch(7, Up, 1.7, 12.75, 22.125),
            pinch(7, Down, 1.0, 3.0, 4.0),
            pinch(7, Move, 0.5, 3.0, 4.0),
            pinch(7, Up, 0.5, 3.0, 4.0),
            pinch(9, Down, 1.0, 5.0, 6.0),
            pinch(9, Move, 0.9, 5.0, 6.0),
            pinch(7, Move, 0.8, 3.0, 4.0),
            by(pinch(9, Move, 0.7, 5.0, 6.0), -3.0, 7.0),
            by(pinch(9, Move, 0.6, 5.0, 6.0), -0.5, -2.0),
            pinch(9, Up, 0.6, 5.0, 6.0),
        ];
        assert_eq!(delivered(&events, true), expected);

        // Left to wait, updates of one window collapse to the newest, which
        // carries the movement of both; the other window's update between
        // them stays where it was.
        let mut collapsed: Vec<Pinch> = [0, 2, 3, 4, 5, 6, 7, 8, 9, 11, 12]
            .map(|i| expected[i])
            .to_vec();
        collapsed[1] = by(collapsed[1], 6.5, -0.75);
        collapsed[9] = by(collapsed[9], -3.5, 5.0);
        assert_eq!(delivered(&events, false), collapsed);
    }

    #[test]
    fn unavailable() {
        assert!(matches!(supported(None), Err(Unavailable::NoXInput)));
        for (major, minor) in [(1, 5), (2, 0), (2, 3)] {
            assert!(
                matches!(supported(Some((major, minor))), Err(Unavailable::TooOld(a, b)) if (a, b) == (major, minor)),
                "XInput {major}.{minor}"
            );
        }
        assert!(supported(Some((2, 4))).is_ok());
        assert!(supported(Some((3, 0))).is_ok());

        let nothing = open(Some("/nonexistent/x11-socket"));
        assert!(
            matches!(nothing, Err(Unavailable::Connect(_))),
            "a display nothing serves: {:?}",
            nothing.err()
        );

        let refused = Event::Error(X11Error {
            error_kind: ErrorKind::Access,
            error_code: 10,
            sequence: 1,
            bad_value: 0,
            minor_opcode: 46,
            major_opcode: 131,
            extension_name: Some("XInputExtension".into()),
            request_name: Some("XISelectEvents"),
        });
        assert_eq!(delivered(std::slice::from_ref(&refused), true), []);
        // The reader goes on after an error and returns when the connection
        // is lost.
        let later = Event::XinputGesturePinchBegin(raw(7, 1.0, 1.0, 2.0));
        assert_eq!(delivered(&[refused.clone(), refused, later], true).len(), 1);
    }
}
