// SPDX-License-Identifier: GPL-3.0-only
//! Hardware-neutral capture contracts: [`Axis`], [`Trigger`] and
//! [`FrameSource`], their capabilities and one shared error vocabulary.
//! Every trait is object-safe and `Send + Sync` with `&self` methods, so one
//! thread can block in [`Axis::move_to`] while another calls [`Axis::stop`].

pub mod coverage;
pub mod folder_watch;
pub mod profile;
pub mod reshoot;
pub mod run_folder;
pub mod search;
pub mod second_axis;
pub mod sequencer;
pub mod setup;
pub mod simulator;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

pub use focusforge_core::project::capture_log::PositionProvenance as Provenance;

/// What went wrong; the text is stable and shown to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ErrorKind {
    #[error("not connected")]
    NotConnected,
    #[error("timeout")]
    Timeout,
    #[error("refused move")]
    RefusedMove,
    #[error("out of travel")]
    OutOfTravel,
    #[error("trigger failed")]
    TriggerFailed,
    #[error("no frame arrived")]
    NoFrameArrived,
    /// A frame arrived but could not be stored in its folder.
    #[error("frame not stored")]
    FrameNotStored,
    #[error("stopped")]
    Stopped,
    /// A request for a capability the backend did not report.
    #[error("unsupported")]
    Unsupported,
    /// A device or driver broke its protocol: no common version, an unparseable
    /// or unknown message, or a reply to a request never sent.
    #[error("protocol error")]
    Protocol,
}

/// A failure of any contract call: a stable [`ErrorKind`] plus free text for the log.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{kind}: {detail}")]
pub struct CaptureError {
    pub kind: ErrorKind,
    pub detail: String,
}

impl CaptureError {
    pub fn new(kind: ErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }
}

/// The unit of an axis position. A linear axis counts nanometres.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AxisUnit {
    #[default]
    Nanometres,
    /// A rotary axis names its own unit.
    Named(String),
}

impl AxisUnit {
    /// The unit as a log and a folder name carry it.
    pub fn name(&self) -> &str {
        match self {
            Self::Nanometres => "nm",
            Self::Named(unit) => unit,
        }
    }
}

/// What an axis reports about itself. `None` and `false` mean "not reported".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AxisCapabilities {
    pub unit: AxisUnit,
    /// Smallest commandable step, in picometres.
    pub resolution_pm: Option<u64>,
    /// Smallest step the axis performs reliably, in nanometres.
    pub min_step_nm: Option<u64>,
    /// Slowest and fastest speed in nanometres per second; a fixed-speed axis
    /// reports the same value twice.
    pub speed_range_nm_per_s: Option<(u64, u64)>,
    /// Slack the device compensates itself. Absent: the caller's own prerun applies.
    pub backlash_nm: Option<u64>,
    /// Lowest and highest reachable position.
    pub travel_nm: Option<(i64, i64)>,
    /// Whether the axis can move while the trigger fires.
    pub burst: bool,
    pub provenance: Provenance,
}

/// What a trigger reports about itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TriggerCapabilities {
    pub min_interval: Option<Duration>,
    /// Whether `fire` returns when the exposure ended, not just when the request was sent.
    pub exposure_end_known: bool,
}

/// What a frame source reports about itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameSourceCapabilities {
    pub reports_capture_time: bool,
    pub can_request_capture: bool,
}

/// One controllable axis.
///
/// A move ends in exactly one way: `Ok` (arrived), `Err` of kind
/// [`ErrorKind::Stopped`], or `Err` of another kind. `stop` is always
/// accepted and halts the axis as fast as the device allows.
pub trait Axis: Send + Sync {
    fn capabilities(&self) -> AxisCapabilities;
    /// Moves to an absolute position and returns once the axis arrived.
    fn move_to(&self, target_nm: i64) -> Result<(), CaptureError>;
    fn position(&self) -> Result<i64, CaptureError>;
    fn stop(&self) -> Result<(), CaptureError>;
}

/// Makes the camera expose once.
pub trait Trigger: Send + Sync {
    fn capabilities(&self) -> TriggerCapabilities;
    /// Succeeds, fails with a named error, or ends as stopped.
    fn fire(&self) -> Result<(), CaptureError>;
}

/// An arrived frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub path: PathBuf,
    pub captured_at: Option<SystemTime>,
}

/// Delivers the frames that arrive, each once, fully written, in order of arrival.
pub trait FrameSource: Send + Sync {
    fn capabilities(&self) -> FrameSourceCapabilities;
    fn start(&self) -> Result<(), CaptureError>;
    /// Wakes a blocked [`FrameSource::next_frame`] with kind [`ErrorKind::Stopped`].
    fn stop(&self) -> Result<(), CaptureError>;
    /// Waits up to `timeout` for the next frame; [`ErrorKind::NoFrameArrived`] if none came.
    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError>;
    /// True only when a frame that arrives after its shot timed out is never
    /// handed to a later shot; a run then goes on past a missed frame. The
    /// default says no.
    fn ties_frames_to_shots(&self) -> bool {
        false
    }
    /// Tells the source a shot was fired at `at`. A source that matches files to
    /// shots uses it; the default ignores it.
    fn fired(&self, _at: SystemTime) {}
    /// Tells the source how far the camera's clock runs ahead of this
    /// computer's, in seconds, from now on; the default ignores it.
    fn set_clock_offset(&self, _seconds: f64) {}
    /// What the connection test adds to its frame step when the frame carries
    /// no capture time; the default adds nothing.
    fn untimed_frame_note(&self) -> Option<&'static str> {
        None
    }
    /// The files the source refused since the last call, oldest first; the
    /// default refuses none. A run asks while [`FrameSource::next_frame`]
    /// blocks on another thread, so the call must not wait for that one to end.
    fn take_rejected(&self) -> Vec<folder_watch::Rejected> {
        Vec::new()
    }
}

/// A frame source that passes every frame `inner` delivers through `deliver`.
/// `untimed_frame_note` is not forwarded.
pub(crate) struct Forwarding<F> {
    pub(crate) inner: Arc<dyn FrameSource>,
    /// Whether `inner`'s answer to `ties_frames_to_shots` is passed on.
    pub(crate) forward_ties: bool,
    pub(crate) deliver: F,
}

impl<F> FrameSource for Forwarding<F>
where
    F: Fn(Frame) -> Result<Frame, CaptureError> + Send + Sync,
{
    fn capabilities(&self) -> FrameSourceCapabilities {
        self.inner.capabilities()
    }

    fn start(&self) -> Result<(), CaptureError> {
        self.inner.start()
    }

    fn stop(&self) -> Result<(), CaptureError> {
        self.inner.stop()
    }

    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        (self.deliver)(self.inner.next_frame(timeout)?)
    }

    fn ties_frames_to_shots(&self) -> bool {
        self.forward_ties && self.inner.ties_frames_to_shots()
    }

    fn fired(&self, at: SystemTime) {
        self.inner.fired(at);
    }

    fn set_clock_offset(&self, seconds: f64) {
        self.inner.set_clock_offset(seconds);
    }

    fn take_rejected(&self) -> Vec<folder_watch::Rejected> {
        self.inner.take_rejected()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// A source that notes the calls reaching it and ties frames to shots.
    #[derive(Default)]
    struct Noting(Mutex<Vec<String>>);

    impl Noting {
        fn note(&self, call: impl Into<String>) {
            self.0.lock().unwrap().push(call.into());
        }
    }

    impl FrameSource for Noting {
        fn capabilities(&self) -> FrameSourceCapabilities {
            FrameSourceCapabilities {
                reports_capture_time: true,
                can_request_capture: true,
            }
        }
        fn start(&self) -> Result<(), CaptureError> {
            self.note("start");
            Ok(())
        }
        fn stop(&self) -> Result<(), CaptureError> {
            self.note("stop");
            Ok(())
        }
        fn next_frame(&self, _: Duration) -> Result<Frame, CaptureError> {
            Ok(Frame {
                path: PathBuf::from("a.tif"),
                captured_at: None,
            })
        }
        fn ties_frames_to_shots(&self) -> bool {
            true
        }
        fn fired(&self, _: SystemTime) {
            self.note("fired");
        }
        fn set_clock_offset(&self, seconds: f64) {
            self.note(format!("offset {seconds}"));
        }
        fn untimed_frame_note(&self) -> Option<&'static str> {
            Some("untimed")
        }
        fn take_rejected(&self) -> Vec<folder_watch::Rejected> {
            self.note("take_rejected");
            Vec::new()
        }
    }

    #[test]
    fn forwarding_source_reaches_its_inner_source() {
        let refused = || CaptureError::new(ErrorKind::FrameNotStored, "a.tif: full");
        for forward_ties in [true, false] {
            let inner = Arc::new(Noting::default());
            let source = Forwarding {
                inner: inner.clone(),
                forward_ties,
                deliver: |_: Frame| Err(refused()),
            };
            assert_eq!(source.capabilities(), inner.capabilities());
            source.start().unwrap();
            source.fired(SystemTime::UNIX_EPOCH);
            source.set_clock_offset(-3600.25);
            source.take_rejected();
            source.stop().unwrap();
            assert_eq!(
                *inner.0.lock().unwrap(),
                ["start", "fired", "offset -3600.25", "take_rejected", "stop"]
            );
            assert_eq!(source.ties_frames_to_shots(), forward_ties);
            assert_eq!(source.untimed_frame_note(), None);
            assert_eq!(source.next_frame(Duration::ZERO), Err(refused()));
        }
    }
}
