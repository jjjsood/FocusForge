// SPDX-License-Identifier: GPL-3.0-only

//! Whether a run on an integrated adapter fuses on the device or on the host.
//! A new run shape fuses on the device and records that run's own rate; the
//! host is timed against it on the next run, and the verdict is remembered per
//! machine, adapter, build and run shape.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use focusforge_core::algorithm::{AlgorithmError, ReadBuf, ReadReq, TileCtx, TileReader};
use focusforge_core::align::{Transform, TransformSlots, WarpingReader};
use focusforge_core::gpu::{
    BackendInfo, DeviceClaim, DeviceQuery, DeviceVerdict, FuseMethod, RunRate, TileBackend,
};
use focusforge_core::project::container::PartialFile;
use focusforge_core::tile::{Rect, Sample, SampleFormat};

use crate::harness::GpuBackend;

/// The host keeps the run only when it measures at least this many times the
/// device's throughput; anything closer, and a tie, stays on the device.
pub const MARGIN: f64 = 1.2;

/// A path's real rate this far below its reference counts as a slow run: the
/// run-to-run deviation on integrated adapters is under 1 %.
pub const DRIFT: f64 = 0.05;

/// Consecutive slow runs that mark a key for re-timing.
const SLOW_RUNS: u32 = 2;

/// Bumped whenever the measurement's workload or unit changes, so figures of
/// an earlier one are not reused.
const MEASUREMENT: u32 = 6;

/// Name of the cache file inside the data directory.
const CACHE_FILE: &str = "device-choice";

/// The verdict for a measured pair of throughputs in megapixels per second.
pub fn verdict(cpu: f64, gpu: f64, margin: f64) -> DeviceVerdict {
    let device = cpu < gpu * margin;
    let path = if device { "GPU" } else { "CPU" };
    DeviceVerdict {
        device,
        reason: format!("measured CPU {cpu:.2} Mpx/s, GPU {gpu:.2} Mpx/s; using the {path} path"),
        run_key: None,
    }
}

/// What makes one measurement valid for another run: a verdict is reused only
/// when every field matches.
pub struct ChoiceKey<'a> {
    pub adapter: &'a BackendInfo,
    pub version: &'a str,
    /// Which measurement produced the figures: [`MEASUREMENT`].
    pub measurement: u32,
    pub threads: usize,
    pub method: FuseMethod,
    pub aligned: bool,
    pub device_tile: u32,
    /// The device tiles run at once at `device_tile`, clamped to the host threads.
    pub device_in_flight: usize,
    pub host_tile: u32,
    pub samples_per_pixel: u32,
    pub format: SampleFormat,
}

impl ChoiceKey<'_> {
    fn line(&self) -> String {
        let clean = |text: &str| text.replace(['|', '\t', '\n'], " ");
        format!(
            "{}|{}|{}|{}|{}|m{}|{}|{:?}|{}|{}|{}|{}|{}|{:?}",
            clean(&self.adapter.name),
            clean(&self.adapter.backend),
            clean(&self.adapter.driver),
            clean(&self.adapter.driver_info),
            self.version,
            self.measurement,
            self.threads,
            self.method,
            self.aligned,
            self.device_tile,
            self.device_in_flight,
            self.host_tile,
            self.samples_per_pixel,
            self.format,
        )
    }
}

/// The real rates of the path a cached pair chose, in frame pixels per second.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Track {
    /// The rate of the first completed run after the pair is stored.
    reference: f64,
    /// Consecutive runs below [`DRIFT`] under the reference.
    slow: u32,
    /// The latest run's rate.
    last: f64,
}

/// The slow-run count after a run of rate `observed` against `reference`.
fn drift(reference: f64, observed: f64, slow: u32) -> u32 {
    if observed < reference * (1.0 - DRIFT) {
        slow.saturating_add(1)
    } else {
        0
    }
}

/// What the cache holds under a key.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Cached {
    /// The (CPU, GPU) megapixels per second, and the path's real rates once a
    /// run has reported one.
    Pair(f64, f64, Option<Track>),
    /// The GPU's rate from a run's own fuse; the host is not timed yet.
    GpuOnly(f64),
}

/// What is stored under `key`: a line is served only when it is two finite,
/// positive rates, optionally followed by a tracked reference, slow-run count
/// and last rate, or `-` and one rate, with nothing after.
fn lookup(cache: &Path, key: &str) -> std::io::Result<Option<Cached>> {
    let text = match std::fs::read_to_string(cache) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(text.lines().find_map(|line| {
        let mut parts = line.split('\t');
        (parts.next()? == key).then_some(())?;
        let rate = |part: &str| {
            part.parse::<f64>()
                .ok()
                .filter(|rate| rate.is_finite() && *rate > 0.0)
        };
        let cpu = parts.next()?;
        let gpu = rate(parts.next()?)?;
        let cached = match cpu {
            "-" => Cached::GpuOnly(gpu),
            cpu => {
                let cpu = rate(cpu)?;
                let track = match parts.next() {
                    None => None,
                    Some(reference) => Some(Track {
                        reference: rate(reference)?,
                        slow: parts.next()?.parse().ok()?,
                        last: rate(parts.next()?)?,
                    }),
                };
                Cached::Pair(cpu, gpu, track)
            }
        };
        parts.next().is_none().then_some(cached)
    }))
}

/// Stores the rates under `key`, replacing its line; no `cpu` writes the
/// GPU-only line.
fn store(cache: &Path, key: &str, cpu: Option<f64>, gpu: f64) -> std::io::Result<()> {
    match cpu {
        Some(cpu) => rewrite(cache, key, &format!("{key}\t{cpu}\t{gpu}")),
        None => rewrite(cache, key, &format!("{key}\t-\t{gpu}")),
    }
}

/// Replaces `key`'s line with `line`, every other line staying as it is.
fn rewrite(cache: &Path, key: &str, line: &str) -> std::io::Result<()> {
    let mut text = std::fs::read_to_string(cache)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.split('\t').next() != Some(key))
        .fold(String::new(), |mut all, line| {
            let _ = writeln!(all, "{line}");
            all
        });
    writeln!(text, "{line}").expect("writing to a String cannot fail");
    if let Some(dir) = cache.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let partial = PartialFile::new(cache);
    std::fs::write(partial.path(), text)?;
    partial.commit()
}

/// Folds a run's `observed` rate into the pair stored under `key`; any other
/// line, or none, stays as it is.
fn record(cache: &Path, key: &str, observed: f64) -> std::io::Result<()> {
    let Some(Cached::Pair(cpu, gpu, track)) = lookup(cache, key)? else {
        return Ok(());
    };
    let (reference, slow) = track.map_or((observed, 0), |track| {
        (
            track.reference,
            drift(track.reference, observed, track.slow),
        )
    });
    rewrite(
        cache,
        key,
        &format!("{key}\t{cpu}\t{gpu}\t{reference}\t{slow}\t{observed}"),
    )
}

/// Files a finished run's rate under `key`: a pair not marked by drift counts
/// it, and a device run's rate is otherwise stored as the device's.
fn report(cache: &Path, key: &str, rate: &RunRate) -> std::io::Result<()> {
    match lookup(cache, key)? {
        Some(Cached::Pair(_, _, track)) if !track.is_some_and(|track| marked(&track)) => {
            record(cache, key, rate.pixel_frames_per_s)
        }
        _ if rate.device => store(cache, key, None, rate.mpx_per_s),
        _ => Ok(()),
    }
}

/// Whether the slow runs of `track` call for timing the path again.
fn marked(track: &Track) -> bool {
    track.slow >= SLOW_RUNS
}

/// A parity sample's comparison of one tile fused on the host and on the
/// device, in 16-bit levels (`f32` samples are on that scale too).
#[derive(Debug, Clone, PartialEq)]
pub struct ParitySample {
    /// Samples compared; a side shorter than the other counts its missing
    /// samples as off.
    pub samples: usize,
    /// Samples whose two sides differ by more than one level.
    pub off: usize,
    /// The largest difference among the samples both sides hold.
    pub worst: f32,
    /// Whether either side holds a `NaN` or an infinity.
    pub non_finite: bool,
}

impl ParitySample {
    /// No non-finite value, and at most 1 % of the samples off.
    pub fn passes(&self) -> bool {
        !self.non_finite && self.off * 100 <= self.samples
    }
}

/// Compares the host's and the device's samples of one tile.
pub fn parity_sample(host: &[f32], device: &[f32]) -> ParitySample {
    let mut sample = ParitySample {
        samples: host.len().max(device.len()),
        off: host.len().abs_diff(device.len()),
        worst: 0.0,
        non_finite: false,
    };
    for (&h, &d) in host.iter().zip(device) {
        if !(h.is_finite() && d.is_finite()) {
            sample.non_finite = true;
            continue;
        }
        let delta = (d - h).abs();
        sample.off += usize::from(delta > 1.0);
        sample.worst = sample.worst.max(delta);
    }
    sample
}

/// What a host round found: its throughput, and whether it was cut short.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostSample {
    /// Megapixels per second. For a stopped round, the most the host could
    /// have reached: strictly below [`MARGIN`] times the device's rate.
    pub cpu: f64,
    /// The round hit its deadline, because it cannot reach
    /// [`MARGIN`] times the device's rate.
    pub stopped: bool,
}

/// The verdict for one run. A discrete adapter keeps the device unmeasured; a
/// cached pair answers and carries `key` as `run_key`; a pair whose real rate
/// has fallen under its reference for [`SLOW_RUNS`] runs times the path that
/// fell again, naming the fall in the reason. A key with no line runs `first`
/// (the parity sample): a pass takes the device and carries `key` as
/// `run_key`, a failure takes the host and stores nothing, an error keeps the
/// device. A key holding only the device's rate runs `second` against it and
/// stores the pair; its failure keeps the device and the rate. Cache errors
/// are named in the reason.
pub fn choose(
    integrated: bool,
    key: &str,
    cache: Option<&Path>,
    first: impl FnOnce() -> Result<ParitySample, String>,
    second: impl FnOnce(f64) -> Result<HostSample, String>,
) -> DeviceVerdict {
    if !integrated {
        return DeviceVerdict {
            device: true,
            reason: "discrete adapter: using the GPU path without measuring".to_string(),
            run_key: None,
        };
    }
    let mut note = String::new();
    let mut device_rate = None;
    let mut drifted = String::new();
    if let Some(cache) = cache {
        match lookup(cache, key) {
            Ok(Some(Cached::Pair(cpu, gpu, track))) => {
                let mut chosen = verdict(cpu, gpu, MARGIN);
                let Some(track) = track.filter(marked) else {
                    chosen.reason.push_str(" (cached)");
                    chosen.run_key = Some(key.to_string());
                    return chosen;
                };
                let path = if chosen.device { "GPU" } else { "CPU" };
                drifted = format!(
                    "the {path} path's real rate fell to {:.2} from {:.2} Mpx·frames/s over {} runs; ",
                    track.last, track.reference, track.slow
                );
                if !chosen.device {
                    device_rate = Some(gpu);
                }
            }
            Ok(Some(Cached::GpuOnly(gpu))) => device_rate = Some(gpu),
            Ok(None) => {}
            Err(err) => note = format!(" (verdict cache unreadable: {err})"),
        }
    }
    let mut chosen = time_paths(key, cache, device_rate, &note, first, second);
    chosen.reason.insert_str(0, &drifted);
    chosen
}

/// The choice for a key with no usable pair: the first run on the device after
/// a parity sample, or, with the device's `device_rate`, one host round
/// against it.
fn time_paths(
    key: &str,
    cache: Option<&Path>,
    device_rate: Option<f64>,
    note: &str,
    first: impl FnOnce() -> Result<ParitySample, String>,
    second: impl FnOnce(f64) -> Result<HostSample, String>,
) -> DeviceVerdict {
    let mut note = note.to_string();
    let Some(gpu) = device_rate else {
        return match first() {
            Ok(sample) if sample.passes() => DeviceVerdict {
                device: true,
                reason: format!(
                    "no verdict yet for this run: using the GPU path and measuring it{note}"
                ),
                run_key: cache.map(|_| key.to_string()),
            },
            Ok(sample) => {
                let non_finite = if sample.non_finite {
                    ", non-finite values"
                } else {
                    ""
                };
                DeviceVerdict {
                    device: false,
                    reason: format!(
                        "parity sample failed ({} of {} samples differ by more than one 16-bit level, worst {:.1}{non_finite}); using the CPU path{note}",
                        sample.off, sample.samples, sample.worst
                    ),
                    run_key: None,
                }
            }
            Err(err) => failed(&err, &note),
        };
    };
    let HostSample { cpu, stopped } = match second(gpu) {
        Ok(sample) if sample.cpu.is_finite() && sample.cpu > 0.0 => sample,
        Ok(_) => return failed("no usable timing", &note),
        Err(err) => return failed(&err, &note),
    };
    let mut stored = false;
    if let Some(cache) = cache {
        match store(cache, key, Some(cpu), gpu) {
            Ok(()) => stored = true,
            Err(err) => note = format!(" (verdict cache unwritable: {err})"),
        }
    }
    let mut measured = verdict(cpu, gpu, MARGIN);
    if stopped {
        measured.reason.push_str(" (host round stopped early)");
    }
    measured.reason.push_str(&note);
    measured.run_key = stored.then(|| key.to_string());
    measured
}

fn failed(why: &str, note: &str) -> DeviceVerdict {
    DeviceVerdict {
        device: true,
        reason: format!("measurement failed ({why}); using the GPU path{note}"),
        run_key: None,
    }
}

/// A [`GpuBackend`] that also answers the run's device question. Every tile
/// call goes to the wrapped backend.
pub struct MeasuredBackend {
    gpu: &'static GpuBackend,
    /// `false` for a forced request, which gets no verdict.
    measure: bool,
    cache: Option<PathBuf>,
}

impl MeasuredBackend {
    pub(crate) fn new(gpu: &'static GpuBackend, measure: bool, data_dir: Option<&Path>) -> Self {
        MeasuredBackend {
            gpu,
            measure,
            cache: data_dir.map(|dir| dir.join(CACHE_FILE)),
        }
    }

    /// The wrapped backend, for its budget.
    pub fn gpu(&self) -> &'static GpuBackend {
        self.gpu
    }
}

impl TileBackend for MeasuredBackend {
    fn info(&self) -> BackendInfo {
        self.gpu.info()
    }

    fn device_lost(&self) -> bool {
        self.gpu.device_lost()
    }

    fn device_lost_reason(&self) -> Option<String> {
        self.gpu.device_lost_reason()
    }

    fn take_in_flight_reductions(&self) -> Vec<(usize, usize)> {
        self.gpu.take_in_flight_reductions()
    }

    fn device_verdict(&self, query: &DeviceQuery<'_>) -> Option<DeviceVerdict> {
        if !self.measure {
            return None;
        }
        let info = self.gpu.info();
        let key = ChoiceKey {
            adapter: &info,
            version: env!("CARGO_PKG_VERSION"),
            measurement: MEASUREMENT,
            threads: query.threads,
            method: query.method,
            aligned: query.aligned,
            device_tile: query.device_tile_size,
            device_in_flight: device_in_flight(self.gpu, query),
            host_tile: query.host_tile_size,
            samples_per_pixel: query.samples_per_pixel,
            format: query.sample_format,
        };
        Some(choose(
            self.gpu.integrated(),
            &key.line(),
            self.cache.as_deref(),
            || sample_parity(self.gpu, query),
            |gpu| host_round(query, gpu, &Instant::now),
        ))
    }

    fn run_rate(&self, key: &str, rate: &RunRate) {
        if let Some(cache) = &self.cache
            && let Err(err) = report(cache, key, rate)
        {
            tracing::warn!(%err, "the run's rate could not be stored");
        }
    }

    fn max_tile_size(&self, samples_per_pixel: u32, method: FuseMethod) -> u32 {
        self.gpu.max_tile_size(samples_per_pixel, method)
    }

    fn tile_budget_shortfall(
        &self,
        width: u32,
        height: u32,
        samples_per_pixel: u32,
        method: FuseMethod,
        transforms: &[Transform],
        sample_format: SampleFormat,
    ) -> Option<String> {
        self.gpu.tile_budget_shortfall(
            width,
            height,
            samples_per_pixel,
            method,
            transforms,
            sample_format,
        )
    }

    fn device_tiles_in_flight(
        &self,
        width: u32,
        height: u32,
        samples_per_pixel: u32,
        method: FuseMethod,
        transforms: &[Transform],
        sample_format: SampleFormat,
    ) -> Option<usize> {
        self.gpu.device_tiles_in_flight(
            width,
            height,
            samples_per_pixel,
            method,
            transforms,
            sample_format,
        )
    }

    fn derived_tiles_keep_host_workers(
        &self,
        method: FuseMethod,
        transforms: &[Transform],
    ) -> bool {
        self.gpu.derived_tiles_keep_host_workers(method, transforms)
    }

    fn claim_device_budget(
        &self,
        width: u32,
        height: u32,
        samples_per_pixel: u32,
        method: FuseMethod,
        transforms: &[Transform],
        sample_format: SampleFormat,
        tiles_in_flight: usize,
    ) -> Option<DeviceClaim> {
        self.gpu.claim_device_budget(
            width,
            height,
            samples_per_pixel,
            method,
            transforms,
            sample_format,
            tiles_in_flight,
        )
    }

    fn warp_tile(
        &self,
        reader: &dyn TileReader,
        frame_index: usize,
        frame: (u32, u32),
        samples_per_pixel: u32,
        dst: Rect,
        transform: &Transform,
    ) -> Result<focusforge_core::align::warp::WarpedTile, focusforge_core::align::AlignError> {
        self.gpu.warp_tile(
            reader,
            frame_index,
            frame,
            samples_per_pixel,
            dst,
            transform,
        )
    }

    fn warp_fuse_tile(
        &self,
        reader: &dyn TileReader,
        frame: (u32, u32),
        transforms: &TransformSlots,
        rect: Rect,
        cone: Rect,
        samples_per_pixel: u32,
        method: FuseMethod,
    ) -> Result<focusforge_core::algorithm::TileOutput, AlgorithmError> {
        self.gpu.warp_fuse_tile(
            reader,
            frame,
            transforms,
            rect,
            cone,
            samples_per_pixel,
            method,
        )
    }

    fn warp_fuse_tile_f32(
        &self,
        reader: &dyn TileReader,
        frame: (u32, u32),
        transforms: &TransformSlots,
        rect: Rect,
        cone: Rect,
        samples_per_pixel: u32,
        method: FuseMethod,
    ) -> Result<focusforge_core::algorithm::TileOutput<f32>, AlgorithmError> {
        self.gpu.warp_fuse_tile_f32(
            reader,
            frame,
            transforms,
            rect,
            cone,
            samples_per_pixel,
            method,
        )
    }
}

/// Megapixels fused per second by `tiles` tiles of `side` square pixels in
/// `secs`. Tiles of different sides only compare by their area.
fn throughput(tiles: usize, side: u32, secs: f64) -> f64 {
    tiles as f64 * f64::from(side).powi(2) / 1e6 / secs
}

/// The tile of side `side` (clipped to the frame) that tile number `index`
/// of a round reads: consecutive numbers walk the frame's grid of full tiles.
fn tile_rect(frame: (u32, u32), side: u32, index: usize) -> Rect {
    let side = side.min(frame.0).min(frame.1).max(1);
    let (cols, rows) = ((frame.0 / side) as usize, (frame.1 / side) as usize);
    let (col, row) = (index % cols, (index / cols) % rows);
    Rect::new(col as u32 * side, row as u32 * side, side, side)
}

/// The transforms of a measured tile over `frames` frames: identity for the
/// first frame and for every frame of an unaligned run, a small similarity
/// otherwise.
fn warps(frames: usize, aligned: bool) -> Vec<Transform> {
    (0..frames)
        .map(|i| {
            if aligned && i > 0 {
                Transform::similarity(1.005, 0.0075, 0.4, -0.25)
            } else {
                Transform::identity()
            }
        })
        .collect()
}

/// The tiles of the run `query` describes that the device runs at once at its
/// planned side: what it holds, at least one and at most one per host thread.
/// The measured device round runs this many tiles, and the cache key names it.
fn device_in_flight(gpu: &GpuBackend, query: &DeviceQuery<'_>) -> usize {
    let side = query
        .device_tile_size
        .min(query.frame.0)
        .min(query.frame.1)
        .max(1);
    let transforms = warps(query.frames, query.aligned);
    let held = gpu.device_tiles_in_flight(
        side,
        side,
        query.samples_per_pixel,
        query.method,
        &transforms[..if query.aligned { query.frames } else { 0 }],
        query.sample_format,
    );
    clamp_in_flight(held, query.threads)
}

fn clamp_in_flight(held: Option<usize>, threads: usize) -> usize {
    held.unwrap_or(1).clamp(1, threads.max(1))
}

/// The host's twin of the device's tile `rect` of the run `query` describes,
/// widened to `f32`.
fn host_tile(query: &DeviceQuery<'_>, rect: Rect) -> Result<Vec<f32>, String> {
    let (spp, frames) = (query.samples_per_pixel, query.frames);
    let warped = WarpingReader::new(query.reader, query.frame, spp, warps(frames, query.aligned));
    let reader: &dyn TileReader = if query.aligned { &warped } else { query.reader };
    let ctx = TileCtx::on_demand(rect, frames, spp, reader);
    if query.sample_format == SampleFormat::F32 {
        let out = query.algorithm.fuse_f32(&ctx, query.values);
        out.map(|out| widened(&out.tile.samples))
    } else {
        let out = query.algorithm.fuse(&ctx, query.values);
        out.map(|out| widened(&out.tile.samples))
    }
    .map_err(|err| err.to_string())
}

fn widened<S: Sample>(samples: &[S]) -> Vec<f32> {
    samples.iter().map(|s| s.widen()).collect()
}

/// The device's tile `rect` of the run `query` describes, widened to `f32`.
fn device_tile(gpu: &GpuBackend, query: &DeviceQuery<'_>, rect: Rect) -> Result<Vec<f32>, String> {
    let slots = TransformSlots::from(warps(query.frames, query.aligned).as_slice());
    let (frame, spp) = (query.frame, query.samples_per_pixel);
    if query.sample_format == SampleFormat::F32 {
        let out =
            gpu.warp_fuse_tile_f32(query.reader, frame, &slots, rect, rect, spp, query.method);
        out.map(|out| widened(&out.tile.samples))
    } else {
        let out = gpu.warp_fuse_tile(query.reader, frame, &slots, rect, rect, spp, query.method);
        out.map(|out| widened(&out.tile.samples))
    }
    .map_err(|err| err.to_string())
}

/// The tile `rect` of the run `query` describes fused by the host's twin and
/// by the device, as (host, device) samples.
pub fn fused_pair(
    gpu: &GpuBackend,
    query: &DeviceQuery<'_>,
    rect: Rect,
) -> Result<(Vec<f32>, Vec<f32>), String> {
    Ok((host_tile(query, rect)?, device_tile(gpu, query, rect)?))
}

/// Fuses the smallest tile the algorithm plans on the host and on the device
/// and compares them ([`parity_sample`]). The device's pipelines are built by
/// this first call, which a run pays once anyway.
fn sample_parity(gpu: &GpuBackend, query: &DeviceQuery<'_>) -> Result<ParitySample, String> {
    let device_side = query
        .device_tile_size
        .min(query.frame.0)
        .min(query.frame.1)
        .max(1);
    let min_side = query.algorithm.tile_support(query.values).min_tile_size();
    let (host, device) = fused_pair(
        gpu,
        query,
        tile_rect(query.frame, min_side.min(device_side), 0),
    )?;
    let sample = parity_sample(&host, &device);
    tracing::debug!(
        samples = sample.samples,
        off = sample.off,
        worst = sample.worst,
        "parity sample"
    );
    Ok(sample)
}

/// The time a round is measured against.
type Clock<'a> = &'a (dyn Fn() -> Instant + Sync);

/// Answers every read with [`AlgorithmError::Cancelled`] once `deadline` has
/// passed on `now`, and records that it did.
struct DeadlineReader<'a> {
    inner: &'a dyn TileReader,
    deadline: Option<Instant>,
    now: Clock<'a>,
    refused: AtomicBool,
}

impl DeadlineReader<'_> {
    fn check(&self) -> Result<(), AlgorithmError> {
        match self.deadline {
            Some(deadline) if (self.now)() >= deadline => {
                self.refused.store(true, Ordering::Relaxed);
                Err(AlgorithmError::Cancelled)
            }
            _ => Ok(()),
        }
    }
}

impl TileReader for DeadlineReader<'_> {
    fn read(&self, req: ReadReq, out: ReadBuf<'_>) -> Result<Option<Vec<bool>>, AlgorithmError> {
        self.check()?;
        self.inner.read(req, out)
    }

    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        self.check()?;
        self.inner.read_plain(frame, rect, out)
    }

    fn read_plain_f32(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.check()?;
        self.inner.read_plain_f32(frame, rect, out)
    }

    fn sample_format(&self) -> SampleFormat {
        self.inner.sample_format()
    }
}

/// The host's megapixels per second on the run `query` describes: one round of
/// `threads` tiles at the host's planned side, each fusing all frames of the
/// run's own stack, so the reads that share the cores with the fuse are part
/// of what the host costs. Warped when the run aligns. The round stops once it
/// cannot reach [`MARGIN`] times `gpu`, the device's rate: the verdict
/// is then the device whatever the rest of the round would show.
fn host_round(query: &DeviceQuery<'_>, gpu: f64, now: Clock<'_>) -> Result<HostSample, String> {
    let (spp, frame, frames) = (query.samples_per_pixel, query.frame, query.frames);
    let side = query.host_tile_size.min(frame.0).min(frame.1).max(1);
    let tiles = query.threads.max(1);
    let warps = warps(frames, query.aligned);
    let f32_out = query.sample_format == SampleFormat::F32;

    let start = now();
    let reach = throughput(tiles, side, 1.0) / (MARGIN * gpu);
    let deadline = Duration::try_from_secs_f64(reach)
        .ok()
        .and_then(|deadline| start.checked_add(deadline));
    let stopped = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..tiles)
            .map(|i| {
                let warps = &warps;
                scope.spawn(move || {
                    let bounded = DeadlineReader {
                        inner: query.reader,
                        deadline,
                        now,
                        refused: AtomicBool::new(false),
                    };
                    let warped = WarpingReader::new(&bounded, frame, spp, warps.clone());
                    let reader: &dyn TileReader = if query.aligned { &warped } else { &bounded };
                    let ctx = TileCtx::on_demand(tile_rect(frame, side, i), frames, spp, reader);
                    match if f32_out {
                        query.algorithm.fuse_f32(&ctx, query.values).map(drop)
                    } else {
                        query.algorithm.fuse(&ctx, query.values).map(drop)
                    } {
                        Ok(()) => Ok(false),
                        Err(_) if bounded.refused.load(Ordering::Relaxed) => Ok(true),
                        Err(err) => Err(err.to_string()),
                    }
                })
            })
            .collect();
        handles.into_iter().try_fold(false, |stopped, handle| {
            let tile = handle
                .join()
                .unwrap_or_else(|_| Err("a tile panicked".to_string()));
            Ok::<_, String>(stopped | tile?)
        })
    })?;
    let cpu = throughput(tiles, side, now().duration_since(start).as_secs_f64());
    Ok(HostSample {
        cpu: if stopped {
            cpu.min((MARGIN * gpu).next_down())
        } else {
            cpu
        },
        stopped,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicU32, Ordering};

    use focusforge_core::params::{StackContext, resolve, resolved_values};
    use focusforge_core::registry;
    use focusforge_core::test_algorithms::MemStack;

    use super::*;

    fn info() -> BackendInfo {
        BackendInfo {
            name: "test adapter".into(),
            backend: "vulkan".into(),
            driver: "driver".into(),
            driver_info: "1.0".into(),
        }
    }

    fn key(adapter: &BackendInfo) -> ChoiceKey<'_> {
        ChoiceKey {
            adapter,
            version: "1.0.0",
            measurement: MEASUREMENT,
            threads: 32,
            method: FuseMethod::Laplacian {
                levels: 4,
                range_projection: None,
            },
            aligned: true,
            device_tile: 1024,
            device_in_flight: 4,
            host_tile: 512,
            samples_per_pixel: 3,
            format: SampleFormat::U16,
        }
    }

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("a temporary directory")
    }

    #[test]
    fn the_verdict_follows_the_faster_path_beyond_the_margin_and_the_device_inside_it() {
        let step = |x: f64, up: bool| {
            if up { x.next_up() } else { x.next_down() }
        };
        for gpu in [0.05, 1.0, 3.7, 400.0] {
            let edge = gpu * MARGIN;
            assert!(
                !verdict(edge, gpu, MARGIN).device,
                "exactly the margin: host"
            );
            assert!(
                !verdict(step(edge, true), gpu, MARGIN).device,
                "above: host"
            );
            assert!(
                verdict(step(edge, false), gpu, MARGIN).device,
                "below: device"
            );
            assert!(verdict(gpu, gpu, MARGIN).device, "a tie keeps the device");
            assert!(verdict(gpu * 0.5, gpu, MARGIN).device, "a faster device");
            assert!(!verdict(gpu * 2.5, gpu, MARGIN).device, "a faster host");
        }
        let host = verdict(25.0, 10.0, MARGIN);
        let device = verdict(10.0, 25.0, MARGIN);
        assert!(host.reason.contains("CPU 25.00") && host.reason.contains("GPU 10.00"));
        assert!(
            host.reason.ends_with("using the CPU path"),
            "{}",
            host.reason
        );
        assert!(device.reason.contains("CPU 10.00") && device.reason.contains("GPU 25.00"));
        assert!(
            device.reason.ends_with("using the GPU path"),
            "{}",
            device.reason
        );
    }

    #[test]
    fn throughput_counts_pixels_so_tiles_of_different_sides_compare() {
        // Four 1000 px tiles in two seconds do the work of one 2000 px tile in
        // two seconds, and half of what two 2000 px tiles in that time do.
        let small = throughput(4, 1000, 2.0);
        assert_eq!(small, throughput(1, 2000, 2.0));
        assert_eq!(throughput(2, 2000, 2.0), small * 2.0);
        assert!(throughput(1, 2000, 1.0) > throughput(2, 1000, 1.0));
    }

    #[test]
    fn measured_tiles_walk_the_frames_grid_of_full_tiles_inside_the_frame() {
        let frame = (1000, 700);
        // 300 px tiles: three columns and two rows of full tiles.
        let at = |i| tile_rect(frame, 300, i);
        assert_eq!(at(0), Rect::new(0, 0, 300, 300));
        assert_eq!(at(2), Rect::new(600, 0, 300, 300));
        assert_eq!(at(3), Rect::new(0, 300, 300, 300));
        assert_eq!(at(6), at(0), "a round wider than the grid wraps");
        // A side beyond the frame clips to its short edge.
        assert_eq!(tile_rect(frame, 5000, 4), Rect::new(0, 0, 700, 700));
        for i in 0..40 {
            let r = at(i);
            assert!(r.x + r.width <= frame.0 && r.y + r.height <= frame.1);
        }
    }

    #[test]
    fn a_measured_tile_fuses_every_frame_of_the_run_and_warps_all_but_the_first_when_aligned() {
        let flat = warps(61, false);
        assert_eq!(flat.len(), 61, "one transform per frame of the stack");
        assert!(flat.iter().all(|t| *t == Transform::identity()));
        let aligned = warps(61, true);
        assert_eq!(aligned.len(), 61);
        assert_eq!(aligned[0], Transform::identity());
        assert!(aligned[1..].iter().all(|t| *t != Transform::identity()));
    }

    /// `len` samples of 1000.0 on the host and the same on the device with the
    /// first `off` moved by `delta`.
    fn moved(len: usize, off: usize, delta: f32) -> ParitySample {
        let host = vec![1000.0f32; len];
        let mut device = host.clone();
        device.iter_mut().take(off).for_each(|v| *v += delta);
        parity_sample(&host, &device)
    }

    #[test]
    fn the_parity_sample_counts_deltas_above_one_level_and_passes_up_to_one_percent() {
        for len in [64 * 64, 37 * 37, 10_000] {
            let limit = len / 100;
            let at = moved(len, limit, 2.0);
            assert_eq!((at.samples, at.off), (len, limit), "{len}: counted");
            assert!(at.passes(), "{len}: {limit} off passes");
            assert_eq!(at.worst, 2.0);
            assert!(
                !moved(len, limit + 1, 2.0).passes(),
                "{len}: one more fails"
            );
            assert!(!moved(len, limit + 1, -2.0).passes(), "{len}: either sign");
            assert_eq!(
                moved(len, len, 1.0).off,
                0,
                "{len}: exactly one level is not off"
            );
            assert_eq!(moved(len, len, 1.0).worst, 1.0);
            assert_eq!(
                moved(len, len, 1.5).off,
                len,
                "{len}: above one level is off"
            );
        }
        let exact = moved(10_000, 100, 5.0);
        assert!(
            exact.passes() && exact.off * 100 == exact.samples,
            "exactly 1 %"
        );
        assert_eq!(moved(10_000, 0, 0.0).worst, 0.0);
        assert!(!moved(10_000, 0, 0.0).non_finite);
    }

    #[test]
    fn the_parity_sample_fails_on_any_non_finite_value_on_either_side() {
        for len in [64 * 64, 37 * 37] {
            for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let clean = vec![1000.0f32; len];
                let mut tainted = clean.clone();
                tainted[len / 2] = bad;
                for (host, device) in [(&clean, &tainted), (&tainted, &clean)] {
                    let sample = parity_sample(host, device);
                    assert!(sample.non_finite, "{len} {bad}");
                    assert!(!sample.passes(), "{len} {bad}: one value is enough");
                }
            }
        }
    }

    #[test]
    fn the_parity_sample_counts_every_missing_sample_as_off() {
        for len in [64 * 64, 37 * 37] {
            let host = vec![1000.0f32; len];
            let limit = len / 100;
            let short = parity_sample(&host, &host[..len - limit]);
            assert_eq!((short.samples, short.off), (len, limit));
            assert!(short.passes());
            assert!(!parity_sample(&host, &host[..len - limit - 1]).passes());
            assert!(
                !parity_sample(&host[..len / 2], &host).passes(),
                "a longer device side"
            );
        }
    }

    /// The calls `choose` made to its two closures.
    #[derive(Default)]
    struct Calls {
        first: Cell<usize>,
        second: RefCell<Vec<f64>>,
    }

    impl Calls {
        fn run(
            &self,
            integrated: bool,
            cache: Option<&Path>,
            key: &str,
            sample: Result<ParitySample, String>,
            round: Result<HostSample, String>,
        ) -> DeviceVerdict {
            choose(
                integrated,
                key,
                cache,
                || {
                    self.first.set(self.first.get() + 1);
                    sample
                },
                |gpu| {
                    self.second.borrow_mut().push(gpu);
                    round
                },
            )
        }

        /// A passing sample and a full host round of `cpu`.
        fn on(&self, cache: &Path, key: &str, cpu: f64) -> DeviceVerdict {
            self.run(true, Some(cache), key, Ok(passing()), full(cpu))
        }
    }

    fn passing() -> ParitySample {
        ParitySample {
            samples: 4096,
            off: 0,
            worst: 0.0,
            non_finite: false,
        }
    }

    fn full(cpu: f64) -> Result<HostSample, String> {
        Ok(HostSample {
            cpu,
            stopped: false,
        })
    }

    /// `chosen` asking for the run's rate under `key`.
    fn keyed(mut chosen: DeviceVerdict, key: &str) -> DeviceVerdict {
        chosen.run_key = Some(key.to_string());
        chosen
    }

    /// A pair line that tracks the path's real rates.
    fn tracked(key: &str, pair: (f64, f64), track: (f64, u32, f64)) -> String {
        let ((cpu, gpu), (reference, slow, last)) = (pair, track);
        format!("{key}\t{cpu}\t{gpu}\t{reference}\t{slow}\t{last}\n")
    }

    fn rate(device: bool, mpx_per_s: f64, pixel_frames_per_s: f64) -> RunRate {
        RunRate {
            device,
            mpx_per_s,
            pixel_frames_per_s,
        }
    }

    fn text(cache: &Path) -> String {
        std::fs::read_to_string(cache).expect("the cache file")
    }

    const NEW_RUN: &str = "no verdict yet for this run: using the GPU path and measuring it";

    #[test]
    fn a_discrete_adapter_is_not_sampled_or_measured_and_asks_for_no_rate() {
        let calls = Calls::default();
        let chosen = calls.run(false, None, "key", Ok(passing()), full(1.0));
        assert_eq!((calls.first.get(), calls.second.borrow().len()), (0, 0));
        assert!(chosen.device);
        assert_eq!(chosen.run_key, None);
        assert!(
            chosen.reason.contains("discrete adapter"),
            "{}",
            chosen.reason
        );
        assert!(
            chosen.reason.contains("without measuring"),
            "{}",
            chosen.reason
        );
    }

    #[test]
    fn an_unseen_key_samples_once_takes_the_device_and_asks_for_its_rate() {
        let tmp = dir();
        let cache = tmp.path().join(CACHE_FILE);
        let adapter = info();
        let current = key(&adapter).line();
        let mut old = key(&adapter);
        old.measurement = MEASUREMENT - 1;
        let foreign = format!("foreign key\t3\t4\n{}\t10\t30\n", old.line());
        std::fs::write(&cache, &foreign).expect("a cache with other keys");

        let calls = Calls::default();
        let chosen = calls.on(&cache, &current, 30.0);
        assert_eq!((calls.first.get(), calls.second.borrow().len()), (1, 0));
        assert!(chosen.device, "{chosen:?}");
        assert_eq!(chosen.reason, NEW_RUN);
        assert_eq!(chosen.run_key.as_deref(), Some(current.as_str()));
        assert_eq!(text(&cache), foreign, "choosing stores nothing");

        // The rate the run hands back joins the file and leaves the rest alone.
        store(&cache, &current, None, 12.5).expect("the rate is stored");
        assert_eq!(text(&cache), format!("{foreign}{current}\t-\t12.5\n"));
        assert_eq!(
            lookup(&cache, &current).expect("readable"),
            Some(Cached::GpuOnly(12.5))
        );
        store(&cache, &current, None, 9.0).expect("a later rate replaces it");
        assert_eq!(text(&cache), format!("{foreign}{current}\t-\t9\n"));
    }

    #[test]
    fn a_first_run_without_a_cache_or_with_an_unreadable_one_names_it_and_keeps_the_device() {
        let calls = Calls::default();
        let none = calls.run(true, None, "key", Ok(passing()), full(1.0));
        assert_eq!(none.reason, NEW_RUN);
        assert_eq!(none.run_key, None, "no cache, nowhere to put a rate");

        let tmp = dir();
        let unreadable = tmp.path().join(CACHE_FILE);
        std::fs::create_dir(&unreadable).expect("a directory in the file's place");
        let blocked = calls.on(&unreadable, "key", 1.0);
        assert!(blocked.device, "{blocked:?}");
        assert!(
            blocked.reason.starts_with(NEW_RUN)
                && blocked.reason.contains("verdict cache unreadable"),
            "{}",
            blocked.reason
        );
        assert_eq!(blocked.run_key.as_deref(), Some("key"));
        assert_eq!(calls.second.borrow().len(), 0);
    }

    #[test]
    fn a_failed_sample_or_measurement_never_stores_a_rate_or_asks_for_one() {
        let tmp = dir();
        let cache = tmp.path().join(CACHE_FILE);
        let foreign = "foreign key\t3\t4\n";
        std::fs::write(&cache, foreign).expect("a cache with another key");
        let calls = Calls::default();
        let failing = ParitySample {
            samples: 4096,
            off: 41,
            worst: 7.25,
            non_finite: false,
        };
        let failed = calls.run(true, Some(&cache), "key", Ok(failing.clone()), full(1.0));
        assert!(!failed.device, "{failed:?}");
        assert_eq!(failed.run_key, None);
        assert!(
            failed.reason.starts_with("parity sample failed"),
            "{}",
            failed.reason
        );
        for part in [
            "41 of 4096 samples",
            "one 16-bit level",
            "worst 7.2",
            "CPU path",
        ] {
            assert!(failed.reason.contains(part), "{part}: {}", failed.reason);
        }
        assert!(!failed.reason.contains("non-finite"), "{}", failed.reason);
        assert_eq!(
            text(&cache),
            foreign,
            "nothing stored, the other line intact"
        );
        let again = calls.run(
            true,
            Some(&cache),
            "key",
            Ok(ParitySample {
                non_finite: true,
                ..failing
            }),
            full(1.0),
        );
        assert_eq!(calls.first.get(), 2, "the next call samples again");
        assert!(
            again.reason.contains("non-finite values"),
            "{}",
            again.reason
        );

        let broken = calls.run(
            true,
            Some(&cache),
            "key",
            Err("no tile fused".into()),
            full(1.0),
        );
        assert!(broken.device && broken.run_key.is_none(), "{broken:?}");
        assert!(
            broken.reason.contains("measurement failed") && broken.reason.contains("no tile fused"),
            "{}",
            broken.reason
        );
        assert_eq!(text(&cache), foreign, "a failure stores nothing");
        assert_eq!(calls.second.borrow().len(), 0, "the host is never timed");

        let unreadable = tmp.path().join("unreadable");
        std::fs::create_dir(&unreadable).expect("a directory in the file's place");
        let named = calls.run(
            true,
            Some(&unreadable),
            "key",
            Ok(ParitySample {
                samples: 100,
                off: 50,
                worst: 9.0,
                non_finite: false,
            }),
            full(1.0),
        );
        assert!(!named.device && named.reason.starts_with("parity sample failed"));
        assert!(
            named.reason.contains("cache unreadable"),
            "{}",
            named.reason
        );
    }

    #[test]
    fn a_gpu_only_line_runs_one_host_round_against_its_rate_and_becomes_a_pair() {
        for (cpu, gpu) in [(5.0, 10.0), (40.0, 10.0)] {
            let tmp = dir();
            let cache = tmp.path().join(CACHE_FILE);
            store(&cache, "foreign", Some(3.0), 4.0).expect("another key");
            store(&cache, "key", None, gpu).expect("the run's rate");
            let calls = Calls::default();
            let measured = calls.on(&cache, "key", cpu);
            assert_eq!(calls.first.get(), 0, "the sample ran on the first run");
            assert_eq!(*calls.second.borrow(), [gpu], "one round, the stored rate");
            assert_eq!(measured, keyed(verdict(cpu, gpu, MARGIN), "key"));
            assert_eq!(measured.device, cpu < gpu * MARGIN);
            assert_eq!(text(&cache), format!("foreign\t3\t4\nkey\t{cpu}\t{gpu}\n"));

            let served = calls.on(&cache, "key", 1.0);
            assert_eq!(
                calls.second.borrow().len(),
                1,
                "a full line is never measured"
            );
            let mut expected = keyed(verdict(cpu, gpu, MARGIN), "key");
            expected.reason.push_str(" (cached)");
            assert_eq!(served, expected);
            assert_eq!(calls.first.get(), 0);
        }
    }

    #[test]
    fn a_stopped_host_round_stores_its_bound_and_says_so_once() {
        let tmp = dir();
        let cache = tmp.path().join(CACHE_FILE);
        store(&cache, "key", None, 10.0).expect("the run's rate");
        let calls = Calls::default();
        let stopped = HostSample {
            cpu: 11.0,
            stopped: true,
        };
        let chosen = calls.run(true, Some(&cache), "key", Ok(passing()), Ok(stopped));
        assert!(chosen.device, "{chosen:?}");
        let mut expected = keyed(verdict(11.0, 10.0, MARGIN), "key");
        expected.reason.push_str(" (host round stopped early)");
        assert_eq!(chosen, expected);
        assert_eq!(text(&cache), "key\t11\t10\n");
        let served = calls.on(&cache, "key", 1.0);
        assert!(
            served.reason.ends_with("using the GPU path (cached)"),
            "{}",
            served.reason
        );
        assert_eq!(calls.second.borrow().len(), 1);
    }

    #[test]
    fn a_failed_host_round_keeps_the_gpu_only_line_and_the_device() {
        let tmp = dir();
        let cache = tmp.path().join(CACHE_FILE);
        store(&cache, "key", None, 10.0).expect("the run's rate");
        let line = text(&cache);
        let calls = Calls::default();
        for round in [
            Err("a frame did not read".to_string()),
            full(0.0),
            full(f64::NAN),
        ] {
            let chosen = calls.run(true, Some(&cache), "key", Ok(passing()), round);
            assert!(chosen.device && chosen.run_key.is_none(), "{chosen:?}");
            assert!(
                chosen.reason.contains("measurement failed"),
                "{}",
                chosen.reason
            );
            assert_eq!(text(&cache), line, "the rate stays");
        }
        assert_eq!(calls.second.borrow().len(), 3, "each run measures again");
    }

    #[test]
    fn a_stored_pair_one_ulp_either_side_of_the_margin_decides_as_the_verdict_does() {
        let step = |x: f64, up: bool| if up { x.next_up() } else { x.next_down() };
        for gpu in [0.05, 400.0] {
            for up in [true, false] {
                let cpu = step(gpu * MARGIN, up);
                let tmp = dir();
                let cache = tmp.path().join(CACHE_FILE);
                store(&cache, "key", None, gpu).expect("the run's rate");
                let calls = Calls::default();
                let measured = calls.on(&cache, "key", cpu);
                assert_eq!(
                    measured,
                    keyed(verdict(cpu, gpu, MARGIN), "key"),
                    "gpu {gpu} up {up}"
                );
                assert_eq!(text(&cache), format!("key\t{cpu}\t{gpu}\n"));
                let served = calls.on(&cache, "key", 1.0);
                let mut expected = keyed(verdict(cpu, gpu, MARGIN), "key");
                expected.reason.push_str(" (cached)");
                assert_eq!(served, expected, "gpu {gpu} up {up}");
                assert_eq!(served.device, !up, "one ulp either side of the margin");
            }
        }
    }

    #[test]
    fn each_single_field_change_is_a_new_key_and_every_stored_key_is_served() {
        let tmp = dir();
        let cache = tmp.path().join(CACHE_FILE);
        let adapter = info();
        let base = key(&adapter).line();
        let other = |change: &dyn Fn(&mut BackendInfo, &mut ChoiceKey<'_>)| {
            let mut changed = info();
            let mut k = key(&adapter);
            change(&mut changed, &mut k);
            let adapter = changed;
            k.adapter = &adapter;
            k.line()
        };
        let variants = [
            other(&|a, _| a.name = "another adapter".into()),
            other(&|a, _| a.backend = "dx12".into()),
            other(&|a, _| a.driver = "another driver".into()),
            other(&|a, _| a.driver_info = "2.0".into()),
            other(&|_, k| k.version = "1.0.1"),
            other(&|_, k| k.measurement = MEASUREMENT - 1),
            other(&|_, k| k.threads = 8),
            other(&|_, k| {
                k.method = FuseMethod::Laplacian {
                    levels: 5,
                    range_projection: None,
                }
            }),
            other(&|_, k| k.aligned = false),
            other(&|_, k| k.device_tile = 1152),
            other(&|_, k| k.device_in_flight = 2),
            other(&|_, k| k.host_tile = 256),
            other(&|_, k| k.samples_per_pixel = 1),
            other(&|_, k| k.format = SampleFormat::F32),
        ];
        let calls = Calls::default();
        store(&cache, &base, Some(30.0), 10.0).expect("the base pair");
        for (i, line) in variants.iter().enumerate() {
            let before = calls.first.get();
            calls.on(&cache, line, 30.0);
            assert_eq!(calls.first.get(), before + 1, "variant {i} is a new key");
            store(&cache, line, Some(30.0), 10.0).expect("the variant's pair");
        }
        let all = calls.first.get();
        for line in std::iter::once(&base).chain(&variants) {
            let served = calls.on(&cache, line, 1.0);
            assert!(served.reason.ends_with("(cached)"), "{}", served.reason);
        }
        assert_eq!(calls.first.get(), all, "every stored key is served");
    }

    #[test]
    fn a_line_cached_by_an_earlier_measurement_is_a_miss_and_samples_again() {
        let tmp = dir();
        let cache = tmp.path().join(CACHE_FILE);
        let adapter = info();
        let current = key(&adapter).line();
        // A line of measurement 4: no in-flight field.
        let old = "test adapter|vulkan|driver|1.0|1.0.0|m4|32|Laplacian { levels: 4 }|true|1024|512|3|U16";
        // And a pair of measurement 5 under the same shape.
        let mut before = key(&adapter);
        before.measurement = 5;
        std::fs::write(
            &cache,
            format!("{old}\t10\t30\n{}\t10\t30\n", before.line()),
        )
        .expect("old cache lines");
        let calls = Calls::default();
        let chosen = calls.on(&cache, &current, 30.0);
        assert_eq!(calls.first.get(), 1, "an old line is a miss");
        assert_eq!(chosen.reason, NEW_RUN);
    }

    #[test]
    fn the_in_flight_figure_is_what_the_device_holds_clamped_to_one_through_the_threads() {
        assert_eq!(clamp_in_flight(Some(3), 8), 3);
        assert_eq!(
            clamp_in_flight(Some(40), 8),
            8,
            "never more than the threads"
        );
        assert_eq!(clamp_in_flight(Some(0), 8), 1);
        assert_eq!(clamp_in_flight(None, 8), 1, "a device that reports nothing");
        assert_eq!(clamp_in_flight(Some(5), 0), 1, "no thread count");
    }

    #[test]
    fn a_rate_that_cannot_be_written_leaves_the_next_run_a_first_run() {
        let tmp = dir();
        // A parent that is a file: nothing can be created below it.
        let parent = tmp.path().join("file");
        std::fs::write(&parent, "x").expect("a plain file");
        let cache = parent.join(CACHE_FILE);
        assert!(store(&cache, "key", None, 10.0).is_err());
        let calls = Calls::default();
        let next = calls.on(&cache, "key", 1.0);
        assert_eq!(calls.first.get(), 1, "{next:?}");
        assert_eq!(calls.second.borrow().len(), 0);
    }

    #[test]
    fn a_cache_line_is_read_whole_or_missed_never_misread() {
        let adapter = info();
        let current = key(&adapter).line();
        let mut old = key(&adapter);
        old.measurement = MEASUREMENT - 1;
        let foreign = "foreign key\t3\t4";
        let hits = [
            (format!("{current}\t10\t30"), Cached::Pair(10.0, 30.0, None)),
            (format!("{current}\t-\t30"), Cached::GpuOnly(30.0)),
            (
                format!("{current}\t10\t30\t8\t1\t7.5"),
                Cached::Pair(
                    10.0,
                    30.0,
                    Some(Track {
                        reference: 8.0,
                        slow: 1,
                        last: 7.5,
                    }),
                ),
            ),
        ];
        let misses = [
            current.clone(),
            format!("{current}\t10"),
            format!("{current}\t10\tabc"),
            format!("{current}\tNaN\t30"),
            format!("{current}\t10\tinf"),
            format!("{current}\t0\t30"),
            format!("{current}\t10\t-30"),
            format!("{current}\t10\t30\textra"),
            format!("{current}\t10\t30\t8"),
            format!("{current}\t10\t30\t8\t1"),
            format!("{current}\t10\t30\t8\t1\t7\textra"),
            format!("{current}\t10\t30\t8\t1.5\t7"),
            format!("{current}\t10\t30\t8\t-1\t7"),
            format!("{current}\t10\t30\t0\t1\t7"),
            format!("{current}\t10\t30\t8\t1\tNaN"),
            format!("{current}\t10\t30\t8\t1\tinf"),
            format!("{current}\t-\t30\t8\t1\t7"),
            format!("{current}\t10\t-"),
            format!("{current}\t-\t-"),
            format!("{current}\t-"),
            format!("{current}\t-\tabc"),
            format!("{current}\t-\t0"),
            format!("{current}\t-\tinf"),
            format!("{current}\t-\t-30"),
            format!("{current}\t-\t30\textra"),
            format!("{}\t-\t30", old.line()),
            format!("{}\t10\t30", old.line()),
        ];
        let tmp = dir();
        let cache = tmp.path().join(CACHE_FILE);
        for (line, hit) in hits
            .into_iter()
            .map(|(line, hit)| (line, Some(hit)))
            .chain(misses.into_iter().map(|line| (line, None)))
        {
            std::fs::write(&cache, format!("{foreign}\n{line}\n")).expect("a cache file");
            assert_eq!(lookup(&cache, &current).expect("readable"), hit, "{line:?}");
        }
        assert_eq!(
            lookup(&tmp.path().join("absent"), &current).expect("a missing file"),
            None
        );
    }

    #[test]
    fn a_run_is_slow_only_below_the_drift_boundary_and_a_steady_run_resets_the_count() {
        for reference in [0.05, 400.0] {
            let edge = reference * (1.0 - DRIFT);
            assert_eq!(drift(reference, edge.next_down(), 0), 1, "one ulp below");
            assert_eq!(
                drift(reference, edge.next_down(), 1),
                2,
                "adds to the count"
            );
            assert_eq!(drift(reference, edge, 1), 0, "the boundary is steady");
            assert_eq!(drift(reference, edge.next_up(), 1), 0, "one ulp above");
            assert_eq!(drift(reference, reference * 2.0, 3), 0, "a faster run");
        }
        let count = |runs: &[bool]| {
            runs.iter().fold(0, |slow, &is_slow| {
                drift(1.0, if is_slow { 0.5 } else { 1.0 }, slow)
            })
        };
        let before = (SLOW_RUNS - 1) as usize;
        assert!(count(&vec![true; before]) < SLOW_RUNS, "one short");
        assert_eq!(count(&vec![true; before + 1]), SLOW_RUNS, "marks");
        let broken = [vec![true; before], vec![false], vec![true; before]].concat();
        assert!(count(&broken) < SLOW_RUNS, "a steady run in between");
    }

    #[test]
    fn a_run_sets_the_reference_then_counts_against_it_and_every_other_line_stays() {
        let tmp = dir();
        let cache = tmp.path().join(CACHE_FILE);
        let others = "foreign\t3\t4\nother\t-\t5\n";
        std::fs::write(&cache, format!("key\t10\t30\n{others}")).expect("a cache");
        let line = |reference: f64, slow: u32, last: f64| {
            format!(
                "{others}{}",
                tracked("key", (10.0, 30.0), (reference, slow, last))
            )
        };
        record(&cache, "key", 8.0).expect("the first run");
        assert_eq!(text(&cache), line(8.0, 0, 8.0), "it is the reference");
        record(&cache, "key", 7.0).expect("a slow run");
        assert_eq!(text(&cache), line(8.0, 1, 7.0));
        record(&cache, "key", 8.0).expect("a steady run");
        assert_eq!(text(&cache), line(8.0, 0, 8.0));

        let before = text(&cache);
        record(&cache, "other", 1.0).expect("a device-only line");
        record(&cache, "absent", 1.0).expect("a missing key");
        record(&tmp.path().join("absent"), "key", 1.0).expect("a missing file");
        assert_eq!(text(&cache), before);
        assert!(!tmp.path().join("absent").exists());
    }

    #[test]
    fn a_pair_below_its_slow_runs_is_served_with_its_key_and_measured_by_nothing() {
        let tmp = dir();
        let cache = tmp.path().join(CACHE_FILE);
        let calls = Calls::default();
        for slow in 0..SLOW_RUNS {
            for (pair, device) in [((5.0, 10.0), true), ((40.0, 10.0), false)] {
                let line = tracked("key", pair, (100.0, slow, 70.0));
                std::fs::write(&cache, &line).expect("a tracked pair");
                let served = calls.on(&cache, "key", 1.0);
                let mut expected = keyed(verdict(pair.0, pair.1, MARGIN), "key");
                expected.reason.push_str(" (cached)");
                assert_eq!(served, expected, "slow {slow}");
                assert_eq!(served.device, device);
                assert_eq!(text(&cache), line);
            }
        }
        std::fs::write(&cache, "key\t5\t10\n").expect("a pair with no reference");
        assert_eq!(calls.on(&cache, "key", 1.0).run_key.as_deref(), Some("key"));
        assert_eq!((calls.first.get(), calls.second.borrow().len()), (0, 0));
        assert_eq!(
            calls
                .run(true, None, "key", Ok(passing()), full(1.0))
                .run_key,
            None,
            "no cache, nowhere to put a rate"
        );
    }

    #[test]
    fn a_marked_host_pair_times_the_host_once_against_its_gpu_rate_and_stores_a_pair() {
        let tmp = dir();
        let cache = tmp.path().join(CACHE_FILE);
        let foreign = "foreign\t3\t4\n";
        std::fs::write(
            &cache,
            format!(
                "{foreign}{}",
                tracked("key", (40.0, 10.0), (100.0, SLOW_RUNS, 80.0))
            ),
        )
        .expect("a marked pair");
        let calls = Calls::default();
        let chosen = calls.on(&cache, "key", 45.0);
        assert_eq!(
            (calls.first.get(), calls.second.borrow().clone()),
            (0, vec![10.0])
        );
        let mut expected = keyed(verdict(45.0, 10.0, MARGIN), "key");
        expected.reason = format!(
            "the CPU path's real rate fell to 80.00 from 100.00 Mpx·frames/s over {SLOW_RUNS} runs; {}",
            expected.reason
        );
        assert_eq!(chosen, expected);
        assert_eq!(text(&cache), format!("{foreign}key\t45\t10\n"));
        let served = calls.on(&cache, "key", 1.0);
        assert!(served.reason.ends_with("(cached)"), "{}", served.reason);
        assert_eq!(calls.second.borrow().len(), 1, "one round only");
    }

    #[test]
    fn a_marked_device_pair_samples_and_takes_the_device_and_its_run_replaces_the_line() {
        let tmp = dir();
        let cache = tmp.path().join(CACHE_FILE);
        let marked = tracked("key", (5.0, 10.0), (100.0, SLOW_RUNS, 80.0));
        std::fs::write(&cache, format!("foreign\t3\t4\n{marked}")).expect("a marked pair");
        let calls = Calls::default();
        let chosen = calls.on(&cache, "key", 1.0);
        assert_eq!((calls.first.get(), calls.second.borrow().len()), (1, 0));
        assert!(chosen.device, "{chosen:?}");
        assert_eq!(chosen.run_key.as_deref(), Some("key"));
        assert_eq!(
            chosen.reason,
            format!(
                "the GPU path's real rate fell to 80.00 from 100.00 Mpx·frames/s over {SLOW_RUNS} runs; {NEW_RUN}"
            )
        );
        assert_eq!(
            text(&cache),
            format!("foreign\t3\t4\n{marked}"),
            "choosing stores nothing"
        );

        report(&cache, "key", &rate(true, 9.0, 80.0)).expect("the run's report");
        assert_eq!(text(&cache), "foreign\t3\t4\nkey\t-\t9\n");
        let host_round = calls.on(&cache, "key", 4.0);
        assert!(
            host_round.reason.contains("CPU 4.00"),
            "{}",
            host_round.reason
        );
    }

    #[test]
    fn a_report_records_on_an_unmarked_pair_and_stores_the_device_rate_otherwise() {
        let tmp = dir();
        let cache = tmp.path().join(CACHE_FILE);
        let foreign = "foreign\t3\t4\n";
        let marked = tracked("key", (40.0, 10.0), (100.0, SLOW_RUNS, 80.0));
        let tracked_line = |slow: u32, last: f64| tracked("key", (40.0, 10.0), (100.0, slow, last));
        let case = |start: &str, run: RunRate, then: String| {
            std::fs::write(&cache, format!("{foreign}{start}")).expect("a cache");
            report(&cache, "key", &run).expect("reported");
            assert_eq!(
                text(&cache),
                format!("{foreign}{then}"),
                "{start:?} {run:?}"
            );
        };
        // An unmarked pair counts the run, whichever side ran.
        for device in [true, false] {
            case(
                "key\t40\t10\n",
                rate(device, 3.0, 90.0),
                tracked("key", (40.0, 10.0), (90.0, 0, 90.0)),
            );
            case(
                &tracked_line(1, 80.0),
                rate(device, 3.0, 99.0),
                tracked_line(0, 99.0),
            );
        }
        // A key with no line, or a marked one, takes a device run's rate.
        case("", rate(true, 3.5, 90.0), "key\t-\t3.5\n".into());
        case(&marked, rate(true, 3.5, 90.0), "key\t-\t3.5\n".into());
        // A host run says nothing about the device's rate.
        case("", rate(false, 3.5, 90.0), String::new());
        case(&marked, rate(false, 3.5, 90.0), marked.clone());
    }

    #[test]
    fn a_report_that_cannot_read_or_write_the_cache_returns_the_error_and_changes_nothing() {
        let tmp = dir();
        let unreadable = tmp.path().join("unreadable");
        std::fs::create_dir(&unreadable).expect("a directory in the file's place");
        for run in [rate(true, 1.0, 1.0), rate(false, 1.0, 1.0)] {
            assert!(report(&unreadable, "key", &run).is_err(), "{run:?}");
            assert!(unreadable.is_dir());
        }
        assert!(record(&unreadable, "key", 1.0).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = tmp.path().join("locked");
            std::fs::create_dir(&locked).expect("a directory");
            let cache = locked.join(CACHE_FILE);
            std::fs::write(&cache, "key\t40\t10\n").expect("a pair");
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555))
                .expect("read-only directory");
            let result = report(&cache, "key", &rate(true, 1.0, 1.0));
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))
                .expect("writable again");
            if result.is_ok() {
                // A user the permission bits do not bind (root) writes anyway.
                return;
            }
            assert_eq!(text(&cache), "key\t40\t10\n");
        }
    }

    /// A reader whose every read fails for a reason of its own.
    struct Unreadable;

    impl TileReader for Unreadable {
        fn read_plain(&self, _: usize, _: Rect, _: &mut [u16]) -> Result<(), AlgorithmError> {
            Err(AlgorithmError::Failed {
                algorithm: "test".into(),
                detail: "unreadable".into(),
            })
        }
    }

    #[test]
    fn the_host_round_stops_once_its_deadline_falls_inside_its_length_and_finishes_when_after() {
        let frames: Vec<Vec<u16>> = (0..4)
            .map(|f| {
                (0..128 * 128)
                    .map(|i| ((i * 37 + f * 11) % 65_536) as u16)
                    .collect()
            })
            .collect();
        let reader = MemStack::new(128, 128, 1, frames);
        let algorithm = registry::find_stack("weighted-average").expect("registered");
        let values = resolved_values(
            &resolve(
                algorithm.params(),
                &Default::default(),
                &StackContext::new(4, 128, 128, 1),
            )
            .expect("default values"),
        );
        for (aligned, side) in [(false, 64u32), (false, 37), (true, 64), (true, 37)] {
            let query = DeviceQuery {
                algorithm,
                values: &values,
                method: FuseMethod::WeightedAverage {
                    radius: 5,
                    exponent: 4.0,
                },
                frame: (128, 128),
                samples_per_pixel: 1,
                sample_format: SampleFormat::U16,
                aligned,
                device_tile_size: 64,
                host_tile_size: side,
                threads: 2,
                reader: &reader,
                frames: 4,
            };
            let label = format!("aligned {aligned} side {side}");
            let work = throughput(2, side, 1.0);
            // The clock moves one millisecond per reading, whichever thread reads.
            let readings = AtomicU32::new(0);
            let base = Instant::now();
            let clock =
                || base + Duration::from_millis(readings.fetch_add(1, Ordering::Relaxed).into());
            // The deadline of a GPU rate `gpu` is `work / (MARGIN * gpu)` seconds.
            let rate_for = |ticks: u32| work / (MARGIN * f64::from(ticks) / 1e3);

            // A GPU rate so slow that the deadline is out of reach.
            let whole = host_round(&query, 1e-12, &clock).expect("an unbounded round");
            assert!(!whole.stopped, "{label}");
            let length = readings.swap(0, Ordering::Relaxed);
            assert!(length > 4, "{label}: {length} readings");

            let inside = rate_for(length / 2);
            let stopped = host_round(&query, inside, &clock).expect("a bounded round");
            assert!(stopped.stopped, "{label}: the deadline falls inside");
            assert!(
                stopped.cpu > 0.0 && stopped.cpu < MARGIN * inside,
                "{label}: {} against {}",
                stopped.cpu,
                MARGIN * inside
            );
            assert!(verdict(stopped.cpu, inside, MARGIN).device);

            readings.store(0, Ordering::Relaxed);
            let after = host_round(&query, rate_for(length * 2), &clock).expect("a bounded round");
            assert!(!after.stopped, "{label}: the deadline falls after");
            assert!(after.cpu > 0.0 && after.cpu.is_finite());

            let broken = DeviceQuery {
                reader: &Unreadable,
                ..query
            };
            for gpu in [1e-12, inside] {
                let err = host_round(&broken, gpu, &clock).expect_err("a read error");
                assert!(err.contains("unreadable"), "{label}: {err}");
            }
        }
    }
}
