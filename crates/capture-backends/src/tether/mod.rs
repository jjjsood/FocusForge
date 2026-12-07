// SPDX-License-Identifier: GPL-3.0-only
//! Tethering: one camera session serving a trigger and a frame source. A
//! session thread owns the camera; it fires on request and otherwise waits for
//! the camera to report a new file, downloads each RAW or TIFF file into the
//! session's folder and queues it as a frame. A file is renamed from
//! `<name>.partial` only once whole and never replaces one that exists.

pub(crate) mod ccapi;

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use focusforge_capture::folder_watch::is_watched;
use focusforge_capture::{
    CaptureError, ErrorKind, Frame, FrameSource, FrameSourceCapabilities, Trigger,
    TriggerCapabilities,
};

use crate::rows;
use focusforge_core::params::ParamDesc;

/// How long the session thread waits for a camera event before it looks for
/// a fire request again.
const SLICE: Duration = Duration::from_millis(100);

const DEFAULT_FIRE_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a camera call failed; the text is the library's own detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CameraFault {
    /// The camera is not there any more.
    Gone(String),
    Busy(String),
    Other(String),
}

/// The `fire_timeout_s` row.
pub(crate) fn fire_timeout_row() -> ParamDesc {
    rows::seconds(
        "fire_timeout_s",
        "Max wait for shot",
        "How long a shot may take.",
        DEFAULT_FIRE_TIMEOUT,
    )
}

fn gone_error(detail: &str) -> CaptureError {
    CaptureError::new(
        ErrorKind::NotConnected,
        format!("the camera went away: {detail}"),
    )
}

fn fire_error(fault: CameraFault) -> CaptureError {
    match fault {
        CameraFault::Gone(detail) => gone_error(&detail),
        CameraFault::Busy(detail) => CaptureError::new(
            ErrorKind::TriggerFailed,
            format!("the camera is busy: {detail}"),
        ),
        CameraFault::Other(detail) => CaptureError::new(
            ErrorKind::TriggerFailed,
            format!("the camera refused the shot: {detail}"),
        ),
    }
}

impl CameraFault {
    fn detail(&self) -> &str {
        match self {
            Self::Gone(detail) | Self::Busy(detail) | Self::Other(detail) => detail,
        }
    }
}

#[derive(Default)]
struct State {
    running: bool,
    epoch: u64,
    queue: VecDeque<Frame>,
    /// Set once the camera is gone; every later call fails with it.
    gone: Option<String>,
    /// Why the last file was not delivered.
    skipped: Option<String>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .expect("the session state is never poisoned")
    }

    fn lose(&self, detail: &str) {
        self.lock().gone = Some(detail.to_string());
        self.changed.notify_all();
    }
}

struct Request {
    /// The shot's exposure, which `fire` waits out once the camera took it.
    reply: mpsc::Sender<Result<Duration, CaptureError>>,
}

/// Both handles of one camera: dropping the last closes the request channel,
/// which ends and joins the session thread.
struct Session {
    shared: Arc<Shared>,
    requests: Option<mpsc::Sender<Request>>,
    thread: Option<JoinHandle<()>>,
    fire_timeout: Duration,
}

/// Starts the session thread over `camera`; frames land in `out_dir`, and
/// `fire` waits `fire_timeout` for the camera to take the shot.
fn session(
    camera: ccapi::CcapiCamera,
    fire_timeout: Duration,
    out_dir: &Path,
) -> (Arc<dyn Trigger>, Arc<dyn FrameSource>) {
    let shared = Arc::new(Shared::default());
    let (requests, incoming) = mpsc::channel();
    let thread = {
        let shared = Arc::clone(&shared);
        let out_dir = out_dir.to_path_buf();
        thread::Builder::new()
            .name("camera-session".to_string())
            .spawn(move || serve(camera, &out_dir, &shared, &incoming))
            .expect("a thread can be spawned")
    };
    let session = Arc::new(Session {
        shared,
        requests: Some(requests),
        thread: Some(thread),
        fire_timeout,
    });
    (session.clone(), session)
}

impl Drop for Session {
    fn drop(&mut self) {
        self.requests.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve(
    mut camera: ccapi::CcapiCamera,
    out_dir: &Path,
    shared: &Shared,
    incoming: &mpsc::Receiver<Request>,
) {
    loop {
        match incoming.try_recv() {
            Ok(Request { reply }) => match camera.trigger() {
                Err(CameraFault::Gone(detail)) => {
                    shared.lose(&detail);
                    let _ = reply.send(Err(gone_error(&detail)));
                    return;
                }
                result => {
                    let exposure = camera.exposure_time();
                    let _ = reply.send(result.map(|()| exposure).map_err(fire_error));
                }
            },
            Err(TryRecvError::Disconnected) => return,
            Err(TryRecvError::Empty) => match camera.wait_event(SLICE) {
                Ok(Some(file)) => match deliver(&mut camera, &file, out_dir, shared) {
                    Err(CameraFault::Gone(detail)) => {
                        shared.lose(&detail);
                        return;
                    }
                    Err(fault) => {
                        shared.lock().skipped =
                            Some(format!("{}: {}", file_name(&file), fault.detail()));
                    }
                    Ok(()) => {}
                },
                Ok(None) => {}
                Err(CameraFault::Gone(detail)) => {
                    shared.lose(&detail);
                    return;
                }
                Err(_) => thread::sleep(SLICE),
            },
        }
    }
}

/// The part of a camera path after its last `/`.
fn file_name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

/// The file name of `file` when the frame reader takes it.
fn watched(file: &str) -> Option<&str> {
    Path::new(file_name(file))
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| is_watched(Path::new(name)))
}

/// Downloads `file` into `out_dir` and queues it as a frame. A file the frame
/// reader would not take, or one reported while no run is started, stays on
/// the camera.
fn deliver(
    camera: &mut ccapi::CcapiCamera,
    file: &str,
    out_dir: &Path,
    shared: &Shared,
) -> Result<(), CameraFault> {
    let Some(name) = watched(file) else {
        return Ok(());
    };
    if !shared.lock().running {
        return Ok(());
    }
    let io = |e: std::io::Error| CameraFault::Other(format!("{}: {e}", out_dir.display()));
    fs::create_dir_all(out_dir).map_err(io)?;
    let partial = out_dir.join(format!("{name}.partial"));
    let landed = camera.download(file, &partial).and_then(|()| {
        let path = free_name(out_dir, name);
        fs::rename(&partial, &path).map_err(io)?;
        Ok(path)
    });
    let path = landed.inspect_err(|_| {
        let _ = fs::remove_file(&partial);
    })?;
    let mut state = shared.lock();
    if state.running {
        state.queue.push_back(Frame {
            path,
            captured_at: None,
        });
        shared.changed.notify_all();
    }
    Ok(())
}

/// `name` in `dir`, or the first of `<stem>-2.<ext>`, `<stem>-3.<ext>`, … that
/// does not exist.
fn free_name(dir: &Path, name: &str) -> PathBuf {
    let free = |path: &PathBuf| fs::symlink_metadata(path).is_err();
    let first = dir.join(name);
    if free(&first) {
        return first;
    }
    let path = Path::new(name);
    let stem = path
        .file_stem()
        .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
    let extension = path.extension().map(|e| e.to_string_lossy().into_owned());
    (2..)
        .map(|n| match &extension {
            Some(ext) => dir.join(format!("{stem}-{n}.{ext}")),
            None => dir.join(format!("{stem}-{n}")),
        })
        .find(free)
        .expect("an unbounded count reaches a free name")
}

impl Session {
    /// The sticky error of a lost camera, or of a session that ended.
    fn lost(&self) -> CaptureError {
        match &self.shared.lock().gone {
            Some(detail) => gone_error(detail),
            None => CaptureError::new(ErrorKind::NotConnected, "the camera session ended"),
        }
    }

    fn check_present(&self) -> Result<(), CaptureError> {
        match &self.shared.lock().gone {
            Some(detail) => Err(gone_error(detail)),
            None => Ok(()),
        }
    }
}

impl Trigger for Session {
    fn capabilities(&self) -> TriggerCapabilities {
        TriggerCapabilities {
            min_interval: None,
            exposure_end_known: false,
        }
    }

    fn fire(&self) -> Result<(), CaptureError> {
        self.check_present()?;
        let (reply, answer) = mpsc::channel();
        self.requests
            .as_ref()
            .expect("a live session holds its request channel")
            .send(Request { reply })
            .map_err(|_| self.lost())?;
        match answer.recv_timeout(self.fire_timeout) {
            Ok(result) => {
                thread::sleep(result?);
                Ok(())
            }
            Err(RecvTimeoutError::Timeout) => Err(CaptureError::new(
                ErrorKind::Timeout,
                format!(
                    "the camera did not take the shot within {:?}",
                    self.fire_timeout
                ),
            )),
            Err(RecvTimeoutError::Disconnected) => Err(self.lost()),
        }
    }
}

impl FrameSource for Session {
    fn capabilities(&self) -> FrameSourceCapabilities {
        FrameSourceCapabilities {
            reports_capture_time: false,
            can_request_capture: true,
        }
    }

    fn start(&self) -> Result<(), CaptureError> {
        self.check_present()?;
        let mut state = self.shared.lock();
        state.running = true;
        state.epoch += 1;
        state.queue.clear();
        state.skipped = None;
        Ok(())
    }

    fn stop(&self) -> Result<(), CaptureError> {
        {
            let mut state = self.shared.lock();
            state.running = false;
            state.epoch += 1;
        }
        self.shared.changed.notify_all();
        self.check_present()
    }

    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        let state = self.shared.lock();
        let epoch = state.epoch;
        crate::next_queued_frame(
            state,
            &self.shared.changed,
            timeout,
            |state| {
                if !state.running || state.epoch != epoch {
                    return Some(Err(CaptureError::new(
                        ErrorKind::Stopped,
                        "the camera frame source is not running",
                    )));
                }
                let frame = state.queue.pop_front().map(Ok);
                frame.or_else(|| state.gone.as_deref().map(|detail| Err(gone_error(detail))))
            },
            |state| {
                let skipped = state
                    .skipped
                    .as_ref()
                    .map_or_else(String::new, |why| format!("; skipped {why}"));
                CaptureError::new(
                    ErrorKind::NoFrameArrived,
                    format!("no frame within {timeout:?}{skipped}"),
                )
            },
        )
    }
}
