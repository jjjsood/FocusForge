// SPDX-License-Identifier: GPL-3.0-or-later
//! A simulated rig implementing all three contracts, driven by its capabilities.
//! A move lasts latency plus distance over the fastest reported speed (instant
//! without one). Every fire copies the frame nearest the carriage into the
//! capture folder; past the replayed frames, that frame is blurred more with
//! each sweep step out.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use focusforge_core::fuse::pyramid::{Plane, expand, max_levels, reduce};
use focusforge_core::io::{TiffSpec, TiffWriter, open_frame_set};
use focusforge_core::tile::{HostBudget, Rect};

use crate::{
    Axis, AxisCapabilities, CaptureError, ErrorKind, Frame, FrameSource, FrameSourceCapabilities,
    Trigger, TriggerCapabilities,
};

/// Most blur levels a frame shot outside the replayed span takes. Each sweep
/// step past the frames adds one level, so frames this many steps out or more
/// are equally blurred, as a far sweep with nothing in focus looks.
pub const DEFOCUS_LEVELS: u32 = 4;

/// Cache budget for opening one source frame.
const FRAME_CACHE_BYTES: u64 = 256 << 20;

/// How often a timed wait checks for a stop.
const SLICE: Duration = Duration::from_millis(1);

/// Capabilities are reported verbatim; the other fields are knobs of the simulation.
#[derive(Debug, Clone)]
pub struct SimulatorConfig {
    pub axis: AxisCapabilities,
    /// A second axis, starting at the low end of its travel. It moves with the
    /// same timing as `axis`; faults and the frame a fire copies stay with `axis`.
    pub second_axis: Option<AxisCapabilities>,
    pub trigger: TriggerCapabilities,
    pub frame_source: FrameSourceCapabilities,
    /// Mechanical slack: after a reversal the carriage trails the commanded
    /// position by this much, unless the axis reports backlash compensation.
    pub slack_nm: u64,
    /// Delay of every command.
    pub command_latency: Duration,
    /// Exposure duration, waited out by a trigger that reports exposure end.
    pub exposure: Duration,
    /// Carriage position of the first frame in `frames_dir`.
    pub sweep_start_nm: i64,
    /// Carriage distance between consecutive frames.
    pub sweep_step_nm: NonZeroU64,
    /// Source frames (`.tif`/`.tiff` files, sorted by name).
    pub frames_dir: PathBuf,
    /// Where fired frames are copied; created on connect.
    pub capture_dir: PathBuf,
    /// Every shot written to a capture-folder file numbered at least this
    /// (`frame-0007` is 7) comes out fully defocused, inside the sweep too.
    pub defocus_after: Option<usize>,
}

impl SimulatorConfig {
    /// Nothing reported, instant motion, no slack, 1 µm between frames.
    pub fn new(frames_dir: PathBuf, capture_dir: PathBuf) -> Self {
        Self {
            axis: AxisCapabilities::default(),
            second_axis: None,
            trigger: TriggerCapabilities::default(),
            frame_source: FrameSourceCapabilities::default(),
            slack_nm: 0,
            command_latency: Duration::ZERO,
            exposure: Duration::ZERO,
            sweep_start_nm: 0,
            sweep_step_nm: NonZeroU64::MIN.saturating_add(999),
            frames_dir,
            capture_dir,
            defocus_after: None,
        }
    }
}

/// A fault armed on a rig.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The next move is refused.
    RefuseMove,
    /// The next fire produces no frame.
    Misfire,
    /// Every later call, `stop` included, reports not connected.
    Disconnect,
    /// Every later move succeeds without moving: the position reads back unchanged.
    StuckAxis,
}

#[derive(Debug, Default)]
struct State {
    /// Position the axis reports.
    commanded_nm: i64,
    /// Carriage minus commanded position.
    slack_offset_nm: i64,
    /// Sign of the last move, 0 before the first.
    direction: i64,
    /// Incremented by every `stop`; a running move that sees a new value ends stopped.
    stop_epoch: u64,
    refuse_move: bool,
    stuck_axis: bool,
    misfire: bool,
    disconnected: bool,
    source_started: bool,
    source_epoch: u64,
    fired: usize,
    queue: VecDeque<Frame>,
}

/// The second axis's carriage.
#[derive(Debug, Default)]
struct Carriage {
    position_nm: i64,
    /// Incremented by every `stop`; a running move that sees a new value ends stopped.
    stop_epoch: u64,
}

#[derive(Debug)]
struct Shared {
    config: SimulatorConfig,
    frames: Vec<PathBuf>,
    state: Mutex<State>,
    second: Mutex<Carriage>,
    frame_ready: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .expect("simulator state is never poisoned")
    }

    fn connected(&self) -> Result<MutexGuard<'_, State>, CaptureError> {
        let state = self.lock();
        if state.disconnected {
            Err(CaptureError::new(
                ErrorKind::NotConnected,
                "the simulated rig was disconnected",
            ))
        } else {
            Ok(state)
        }
    }

    fn carriage_nm(&self) -> i64 {
        let state = self.lock();
        state.commanded_nm + state.slack_offset_nm
    }
}

/// A connected simulated device: hands out the three contracts and takes faults.
#[derive(Debug)]
pub struct SimulatedRig {
    shared: Arc<Shared>,
}

/// Opens the frame folder and creates the capture folder.
pub fn connect(config: SimulatorConfig) -> Result<SimulatedRig, CaptureError> {
    let not_connected = |detail: String| CaptureError::new(ErrorKind::NotConnected, detail);
    let entries = fs::read_dir(&config.frames_dir)
        .map_err(|e| not_connected(format!("{}: {e}", config.frames_dir.display())))?;
    let mut frames: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension().is_some_and(|x| {
                    x.eq_ignore_ascii_case("tif") || x.eq_ignore_ascii_case("tiff")
                })
        })
        .collect();
    frames.sort();
    if frames.is_empty() {
        return Err(not_connected(format!(
            "no frames in {}",
            config.frames_dir.display()
        )));
    }
    fs::create_dir_all(&config.capture_dir)
        .map_err(|e| not_connected(format!("{}: {e}", config.capture_dir.display())))?;
    let second_low = config
        .second_axis
        .as_ref()
        .and_then(|caps| caps.travel_nm)
        .map_or(0, |(lo, _)| lo);
    let state = State {
        commanded_nm: config.axis.travel_nm.map_or(0, |(lo, _)| lo),
        ..State::default()
    };
    Ok(SimulatedRig {
        shared: Arc::new(Shared {
            config,
            frames,
            state: Mutex::new(state),
            second: Mutex::new(Carriage {
                position_nm: second_low,
                ..Carriage::default()
            }),
            frame_ready: Condvar::new(),
        }),
    })
}

impl SimulatedRig {
    pub fn axis(&self) -> Arc<dyn Axis> {
        Arc::new(SimAxis(Arc::clone(&self.shared)))
    }

    /// The second axis, when the configuration reports one.
    pub fn second_axis(&self) -> Option<Arc<dyn Axis>> {
        self.shared
            .config
            .second_axis
            .is_some()
            .then(|| Arc::new(SimSecondAxis(Arc::clone(&self.shared))) as Arc<dyn Axis>)
    }

    pub fn trigger(&self) -> Arc<dyn Trigger> {
        Arc::new(SimTrigger(Arc::clone(&self.shared)))
    }

    pub fn frame_source(&self) -> Arc<dyn FrameSource> {
        Arc::new(SimFrameSource(Arc::clone(&self.shared)))
    }

    /// Where the carriage physically is; it picks the frame a fire captures.
    pub fn carriage_nm(&self) -> i64 {
        self.shared.carriage_nm()
    }

    pub fn inject(&self, fault: Fault) {
        let mut state = self.shared.lock();
        match fault {
            Fault::RefuseMove => state.refuse_move = true,
            Fault::Misfire => state.misfire = true,
            Fault::StuckAxis => state.stuck_axis = true,
            Fault::Disconnect => {
                state.disconnected = true;
                self.shared.frame_ready.notify_all();
            }
        }
    }
}

struct SimAxis(Arc<Shared>);

impl Axis for SimAxis {
    fn capabilities(&self) -> AxisCapabilities {
        self.0.config.axis.clone()
    }

    fn move_to(&self, target_nm: i64) -> Result<(), CaptureError> {
        let shared = &*self.0;
        let caps = &shared.config.axis;
        let (from, epoch) = {
            let mut state = shared.connected()?;
            if caps
                .travel_nm
                .is_some_and(|(lo, hi)| target_nm < lo || target_nm > hi)
            {
                return Err(CaptureError::new(
                    ErrorKind::OutOfTravel,
                    format!("{target_nm} nm is outside the travel limits"),
                ));
            }
            if std::mem::take(&mut state.refuse_move) {
                return Err(CaptureError::new(
                    ErrorKind::RefusedMove,
                    "the simulated rig refused the move",
                ));
            }
            if state.stuck_axis {
                return Ok(());
            }
            (state.commanded_nm, state.stop_epoch)
        };
        let distance = from.abs_diff(target_nm);
        let latency = shared.config.command_latency;
        let (speed, total) = move_time(caps, latency, distance);
        let began = Instant::now();
        loop {
            let state = shared.connected()?;
            let elapsed = began.elapsed();
            if state.stop_epoch != epoch {
                drop(state);
                let moved = travelled(speed, elapsed.saturating_sub(latency), distance);
                let reached = from + (target_nm - from).signum() * moved as i64;
                shared.lock().arrive(from, reached, shared.slack());
                return Err(CaptureError::new(
                    ErrorKind::Stopped,
                    "the move was stopped",
                ));
            }
            if elapsed >= total {
                drop(state);
                shared.lock().arrive(from, target_nm, shared.slack());
                return Ok(());
            }
            drop(state);
            thread::sleep(SLICE.min(total - elapsed));
        }
    }

    fn position(&self) -> Result<i64, CaptureError> {
        Ok(self.0.connected()?.commanded_nm)
    }

    fn stop(&self) -> Result<(), CaptureError> {
        self.0.connected()?.stop_epoch += 1;
        Ok(())
    }
}

/// The fastest reported speed and how long a move of `distance` takes: latency
/// plus distance over that speed, which is instant without one.
fn move_time(caps: &AxisCapabilities, latency: Duration, distance: u64) -> (Option<u64>, Duration) {
    let speed = caps
        .speed_range_nm_per_s
        .map(|(_, max)| max)
        .filter(|&v| v > 0);
    let travel = speed.map_or(Duration::ZERO, |v| {
        Duration::from_secs_f64(distance as f64 / v as f64)
    });
    (speed, latency + travel)
}

/// How far a move of `distance` got after `moving` at `speed`.
fn travelled(speed: Option<u64>, moving: Duration, distance: u64) -> u64 {
    speed.map_or(0, |v| {
        ((moving.as_secs_f64() * v as f64) as u64).min(distance)
    })
}

struct SimSecondAxis(Arc<Shared>);

impl Axis for SimSecondAxis {
    fn capabilities(&self) -> AxisCapabilities {
        self.0
            .config
            .second_axis
            .clone()
            .expect("handed out only when configured")
    }

    fn move_to(&self, target_nm: i64) -> Result<(), CaptureError> {
        let shared = &*self.0;
        let caps = self.capabilities();
        drop(shared.connected()?);
        if caps
            .travel_nm
            .is_some_and(|(lo, hi)| target_nm < lo || target_nm > hi)
        {
            return Err(CaptureError::new(
                ErrorKind::OutOfTravel,
                format!("{target_nm} is outside the travel limits"),
            ));
        }
        let (from, epoch) = {
            let carriage = shared
                .second
                .lock()
                .expect("simulator state is never poisoned");
            (carriage.position_nm, carriage.stop_epoch)
        };
        let distance = from.abs_diff(target_nm);
        let latency = shared.config.command_latency;
        let (speed, total) = move_time(&caps, latency, distance);
        let began = Instant::now();
        loop {
            drop(shared.connected()?);
            let elapsed = began.elapsed();
            let mut carriage = shared
                .second
                .lock()
                .expect("simulator state is never poisoned");
            if carriage.stop_epoch != epoch {
                let moved = travelled(speed, elapsed.saturating_sub(latency), distance);
                carriage.position_nm = from + (target_nm - from).signum() * moved as i64;
                return Err(CaptureError::new(
                    ErrorKind::Stopped,
                    "the move was stopped",
                ));
            }
            if elapsed >= total {
                carriage.position_nm = target_nm;
                return Ok(());
            }
            drop(carriage);
            thread::sleep(SLICE.min(total - elapsed));
        }
    }

    fn position(&self) -> Result<i64, CaptureError> {
        drop(self.0.connected()?);
        Ok(self
            .0
            .second
            .lock()
            .expect("simulator state is never poisoned")
            .position_nm)
    }

    fn stop(&self) -> Result<(), CaptureError> {
        drop(self.0.connected()?);
        self.0
            .second
            .lock()
            .expect("simulator state is never poisoned")
            .stop_epoch += 1;
        Ok(())
    }
}

impl Shared {
    /// Carriage slack of this rig: none when the device compensates itself.
    fn slack(&self) -> i64 {
        if self.config.axis.backlash_nm.is_some() {
            0
        } else {
            self.config.slack_nm as i64
        }
    }
}

impl State {
    /// Records a move that ended at `to`, started at `from`.
    fn arrive(&mut self, from: i64, to: i64, slack: i64) {
        let direction = (to - from).signum();
        if direction != 0 {
            if self.direction != 0 && direction != self.direction {
                self.slack_offset_nm = -direction * slack;
            }
            self.direction = direction;
        }
        self.commanded_nm = to;
    }
}

struct SimTrigger(Arc<Shared>);

impl Trigger for SimTrigger {
    fn capabilities(&self) -> TriggerCapabilities {
        self.0.config.trigger.clone()
    }

    fn fire(&self) -> Result<(), CaptureError> {
        let shared = &*self.0;
        drop(shared.connected()?);
        thread::sleep(shared.config.command_latency);
        let exposure_end_known = shared.config.trigger.exposure_end_known;
        if std::mem::take(&mut shared.connected()?.misfire) {
            return if exposure_end_known {
                Err(CaptureError::new(
                    ErrorKind::TriggerFailed,
                    "the simulated trigger misfired",
                ))
            } else {
                // A request-only trigger cannot tell: the request was sent.
                Ok(())
            };
        }
        if exposure_end_known {
            thread::sleep(shared.config.exposure);
        }
        let mut state = shared.connected()?;
        let (index, beyond) = nearest_frame(
            state.commanded_nm + state.slack_offset_nm,
            shared.config.sweep_start_nm,
            shared.config.sweep_step_nm,
            shared.frames.len(),
        );
        let source = &shared.frames[index];
        let extension = source.extension();
        let name_for = |n: usize| {
            let mut name = OsString::from(format!("frame-{n:04}"));
            if let Some(ext) = extension {
                name.push(".");
                name.push(ext);
            }
            shared.config.capture_dir.join(name)
        };
        // A new connection onto a folder that already holds frames must not overwrite them.
        let number = (state.fired..)
            .find(|&n| !name_for(n).exists())
            .expect("an unbounded range has a free name");
        let copy = name_for(number);
        let written = if shared
            .config
            .defocus_after
            .is_some_and(|after| number >= after)
        {
            write_defocused(source, &copy, DEFOCUS_LEVELS)
        } else if beyond == 0 {
            fs::copy(source, &copy).map(drop).map_err(|e| e.to_string())
        } else {
            write_defocused(source, &copy, beyond.min(DEFOCUS_LEVELS))
        };
        written.map_err(|e| {
            CaptureError::new(ErrorKind::TriggerFailed, format!("{}: {e}", copy.display()))
        })?;
        state.fired += 1;
        if state.source_started {
            let captured_at = shared
                .config
                .frame_source
                .reports_capture_time
                .then(SystemTime::now);
            state.queue.push_back(Frame {
                path: copy,
                captured_at,
            });
            shared.frame_ready.notify_all();
        }
        Ok(())
    }
}

/// Index of the sweep point nearest to `carriage_nm`, kept inside the frames,
/// and the whole sweep steps the carriage lies beyond them (0 inside).
fn nearest_frame(
    carriage_nm: i64,
    start_nm: i64,
    step_nm: NonZeroU64,
    count: usize,
) -> (usize, u32) {
    let index = ((carriage_nm - start_nm) as f64 / step_nm.get() as f64).round();
    let inside = index.clamp(0.0, (count - 1) as f64);
    (inside as usize, (index - inside).abs() as u32)
}

/// Writes `source` blurred by `levels` pyramid levels to `dest`: one
/// reduction per level, then the same number of expansions back to full size.
///
/// ponytail: reads the whole frame; a large-frame simulator test needs the blur tiled.
fn write_defocused(source: &Path, dest: &Path, levels: u32) -> Result<(), String> {
    let opened = open_frame_set(
        &[source.to_path_buf()],
        HostBudget::explicit(FRAME_CACHE_BYTES),
    )
    .map_err(|e| e.to_string())?;
    let (width, height) = opened.reader.dimensions();
    let spp = opened.reader.frame(0).samples_per_pixel;
    let whole = Rect {
        x: 0,
        y: 0,
        width,
        height,
    };
    let mut samples = vec![0u16; width as usize * height as usize * spp as usize];
    opened
        .reader
        .read_tile_into(0, whole, &mut samples)
        .map_err(|e| e.to_string())?;
    let mut plane = Plane::from_u16(&samples, width, height, spp).map_err(|e| e.to_string())?;
    let mut sizes = Vec::new();
    for _ in 0..levels.min(max_levels(width, height)) {
        sizes.push((plane.width(), plane.height()));
        plane = reduce(&plane);
    }
    for &(w, h) in sizes.iter().rev() {
        plane = expand(&plane, w, h);
    }
    let spec = TiffSpec {
        width,
        height,
        samples_per_pixel: spp,
        description: None,
    };
    let mut writer = TiffWriter::create(dest, spec).map_err(|e| e.to_string())?;
    writer
        .write_tile(whole, &plane.to_u16())
        .map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())
}

struct SimFrameSource(Arc<Shared>);

impl FrameSource for SimFrameSource {
    fn capabilities(&self) -> FrameSourceCapabilities {
        self.0.config.frame_source.clone()
    }

    fn start(&self) -> Result<(), CaptureError> {
        let mut state = self.0.connected()?;
        state.source_started = true;
        state.queue.clear();
        Ok(())
    }

    fn stop(&self) -> Result<(), CaptureError> {
        let mut state = self.0.connected()?;
        state.source_started = false;
        state.source_epoch += 1;
        state.queue.clear();
        self.0.frame_ready.notify_all();
        Ok(())
    }

    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.0.connected()?;
        let epoch = state.source_epoch;
        loop {
            if !state.source_started || state.source_epoch != epoch {
                return Err(CaptureError::new(
                    ErrorKind::Stopped,
                    "the frame source is not running",
                ));
            }
            if let Some(frame) = state.queue.pop_front() {
                return Ok(frame);
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return Err(CaptureError::new(
                    ErrorKind::NoFrameArrived,
                    format!("no frame within {timeout:?}"),
                ));
            };
            state = self
                .0
                .frame_ready
                .wait_timeout(state, left)
                .expect("simulator state is never poisoned")
                .0;
            if state.disconnected {
                return Err(CaptureError::new(
                    ErrorKind::NotConnected,
                    "the simulated rig was disconnected",
                ));
            }
        }
    }
}
