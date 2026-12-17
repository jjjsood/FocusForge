// SPDX-License-Identifier: GPL-3.0-only

//! Bounded, full-source reductions for source-image views.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use focusforge_core::algorithm::{ReadBuf, ReadReq};
use focusforge_core::display::{self, Downsampler};
use focusforge_core::io::open_frame_set;
use focusforge_core::project::{
    CheckpointImage, InMemoryCheckpoint, ProjectError, ProjectSnapshot, held_index,
};
use focusforge_core::tile::{HostBudget, Rect, SampleFormat};

use crate::job::JobControl;

/// No source preview exceeds this edge.  The UI aspect-fits the resulting
/// image, so preserving both source edges matters more than filling a card.
pub const MAX_EDGE: u32 = 256;
/// Cached preview pixels, including resident and conversion buffers, never
/// exceed this independent cap. Decoder and worker scratch reserve against
/// the caller's host allowance separately.
pub const MAX_CACHE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewPixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// The unsaved checkpoints of a tab, copied when a request is built so the
/// worker never reads the tab. Two snapshots compare equal: a request's
/// identity is its `key` and `stamp`.
#[derive(Debug, Clone, Default)]
pub struct HeldSnapshot(pub Arc<[InMemoryCheckpoint]>);

impl PartialEq for HeldSnapshot {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for HeldSnapshot {}

impl std::hash::Hash for HeldSnapshot {
    fn hash<H: std::hash::Hasher>(&self, _: &mut H) {}
}

/// The project a checkpoint preview renders from. Two compare equal when
/// they name the same file: a request's identity is its `key` and `stamp`.
#[derive(Debug, Clone)]
pub struct PreviewProject(pub ProjectSnapshot);

impl PartialEq for PreviewProject {
    fn eq(&self, other: &Self) -> bool {
        self.0.path() == other.0.path()
    }
}

impl Eq for PreviewProject {}

impl std::hash::Hash for PreviewProject {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.path().hash(state);
    }
}

/// The scratch root whose plane cache may hold a saved checkpoint's render.
/// Not part of a request's identity: all compare equal.
#[derive(Debug, Clone, Default)]
pub struct PlaneCache(pub Option<PathBuf>);

impl PartialEq for PlaneCache {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for PlaneCache {}

impl std::hash::Hash for PlaneCache {
    fn hash<H: std::hash::Hasher>(&self, _: &mut H) {}
}

/// What a preview shows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[allow(clippy::large_enum_variant)]
pub enum PreviewSource {
    /// An original source frame.
    Frame(PathBuf),
    /// The rendered result of one checkpoint of a project.
    Checkpoint {
        /// The saved project, `None` for a tab that was never saved.
        project: Option<PreviewProject>,
        /// A saved checkpoint's id, or `"held:<index>"` into `held`.
        key: String,
        /// Changes whenever the checkpoint's content does, so a cached
        /// picture of an earlier state is not reused.
        stamp: u64,
        held: HeldSnapshot,
        planes: PlaneCache,
    },
}

impl std::fmt::Display for PreviewSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Frame(path) => write!(f, "{}", path.display()),
            Self::Checkpoint { key, .. } => write!(f, "checkpoint {key}"),
        }
    }
}

/// A source identity never uses its transient virtual-row index: the tab
/// that shows it and what it shows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PreviewRequest {
    pub tab_id: u64,
    pub source: PreviewSource,
}

#[derive(Debug, Clone)]
pub struct PreviewOutcome {
    pub request: PreviewRequest,
    pub result: Result<Arc<PreviewPixels>, PreviewError>,
    pub reservation: Option<PreviewReservation>,
}

/// A request refused on less than the whole allowance, and that grant.
type Refused = (PreviewRequest, u64);

/// What the workers render next, under which allowance, and the renders in
/// flight.
struct Queue {
    requests: VecDeque<PreviewRequest>,
    /// It starts before `requests`, alone, once nothing else runs and either
    /// its grant would grow or nothing is parked.
    waiting: Option<Refused>,
    budget: HostBudget,
    running: Vec<Running>,
    shutdown: bool,
}

/// A render in flight, its cancel flag and the bytes it was granted.
struct Running {
    request: PreviewRequest,
    cancel: Arc<AtomicBool>,
    grant: u64,
}

impl Queue {
    fn cancel_running(&self) {
        for running in &self.running {
            running.cancel.store(true, Ordering::Release);
        }
    }

    /// The next request to render and its grant out of the allowance left
    /// after `parked`. The allowance not held by running renders is shared
    /// among the free workers that have a request to take. `None` while there
    /// is nothing to start.
    fn claim(&mut self, workers: usize, parked: u64) -> Option<(PreviewRequest, u64)> {
        let held: u64 = self.running.iter().map(|running| running.grant).sum();
        let left = self
            .budget
            .bytes()
            .saturating_sub(parked)
            .saturating_sub(held);
        if let Some((_, refused)) = &self.waiting {
            if !self.running.is_empty() || (parked > 0 && left <= *refused) {
                return None;
            }
            return self.waiting.take().map(|(request, _)| (request, left));
        }
        let request = self.requests.pop_front()?;
        let shares = workers
            .saturating_sub(self.running.len())
            .min(self.requests.len() + 1)
            .max(1);
        Some((request, left / shares as u64))
    }
}

type PreviewRenderer = dyn Fn(
        &PreviewSource,
        HostBudget,
        &AtomicBool,
    ) -> Result<(PreviewPixels, PreviewReservation), PreviewError>
    + Send
    + Sync;
type WorkerExit = dyn Fn() + Send + Sync;
type Wake = Arc<dyn Fn() + Send + Sync>;

/// How often a held worker looks again whether its hold has ended.
const HOLD_SLICE: std::time::Duration = std::time::Duration::from_millis(25);

/// Tells the UI that outcomes are parked, once per drain: `pending` is set by
/// the first park after a drain and cleared by the next drain.
#[derive(Default)]
struct PreviewWake {
    wake: Mutex<Option<Wake>>,
    pending: AtomicBool,
}

impl PreviewWake {
    fn parked(&self) {
        if self.pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let wake = self.wake.lock().expect("preview wake lock").clone();
        if let Some(wake) = wake {
            wake();
        }
    }
}

/// Persistent decoder workers: at most two, the product ceiling, and one on
/// a single-core host. Cancellation stays non-blocking for the UI.
pub struct PreviewWorker {
    mailbox: Arc<(Mutex<Queue>, Condvar)>,
    outcome: Arc<Mutex<Vec<PreviewOutcome>>>,
    /// How many renders are in flight.
    active: Arc<(Mutex<u64>, Condvar)>,
    peak_workers: Arc<AtomicU64>,
    outcome_bytes: Arc<AtomicU64>,
    peak_outcome_bytes: Arc<AtomicU64>,
    wake: Arc<PreviewWake>,
    /// Holds the worker between renders; see [`Self::hold_until`].
    hold: Arc<JobControl>,
    counts: Arc<RenderCounts>,
}

/// Running totals since the worker was created.
#[derive(Default)]
struct RenderCounts {
    started: AtomicU64,
    finished: AtomicU64,
    dropped: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreviewMetrics {
    pub active_workers: u64,
    pub peak_workers: u64,
    pub outcome_bytes: u64,
    pub peak_outcome_bytes: u64,
    /// Renders begun since the worker was created.
    pub renders_started: u64,
    /// Renders that returned pixels.
    pub renders_finished: u64,
    /// Rendered outcomes discarded before a drain handed them over.
    pub outcomes_dropped: u64,
}

/// A background-only wait for a cancelled decoder to leave its bounded read.
pub struct PreviewQuiescence(Arc<(Mutex<u64>, Condvar)>);

impl PreviewQuiescence {
    pub fn wait(self) {
        let (active, wake) = &*self.0;
        let mut active = active.lock().expect("preview activity lock");
        while *active > 0 {
            active = wake.wait(active).expect("preview activity lock");
        }
    }
}

impl PreviewWorker {
    pub fn new() -> Self {
        let workers = std::thread::available_parallelism().map_or(1, |cores| cores.get().min(2));
        Self::with_renderer(Arc::new(render_source), None, workers)
    }

    /// A worker for result previews: one render at a time, each reduced to
    /// at most `edge` on the long edge.
    pub fn for_results(edge: u32) -> Self {
        Self::with_renderer(
            Arc::new(move |source, budget, cancelled| {
                render_result(source, edge, budget, cancelled)
            }),
            None,
            1,
        )
    }

    /// While `held`, the worker claims its next request and waits before
    /// rendering it; a cancel ends the wait with nothing parked.
    pub fn set_held(&self, held: bool) {
        self.hold.set_held(held);
    }

    fn with_renderer(
        renderer: Arc<PreviewRenderer>,
        on_exit: Option<Arc<WorkerExit>>,
        workers: usize,
    ) -> Self {
        let mailbox = Arc::new((
            Mutex::new(Queue {
                requests: VecDeque::new(),
                waiting: None,
                budget: HostBudget::explicit(0),
                running: Vec::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let outcome = Arc::new(Mutex::new(Vec::new()));
        let active = Arc::new((Mutex::new(0), Condvar::new()));
        let peak_workers = Arc::new(AtomicU64::new(0));
        let outcome_bytes = Arc::new(AtomicU64::new(0));
        let peak_outcome_bytes = Arc::new(AtomicU64::new(0));
        let wake = Arc::new(PreviewWake::default());
        let hold = JobControl::new();
        let counts = Arc::new(RenderCounts::default());
        for _ in 0..workers {
            std::thread::spawn({
                let mailbox = Arc::clone(&mailbox);
                let outcome = Arc::clone(&outcome);
                let active = Arc::clone(&active);
                let peak_workers = Arc::clone(&peak_workers);
                let outcome_bytes = Arc::clone(&outcome_bytes);
                let peak_outcome_bytes = Arc::clone(&peak_outcome_bytes);
                let wake = Arc::clone(&wake);
                let hold = Arc::clone(&hold);
                let counts = Arc::clone(&counts);
                let renderer = Arc::clone(&renderer);
                let on_exit = on_exit.clone();
                move || {
                    worker_loop(
                        mailbox,
                        outcome,
                        active,
                        peak_workers,
                        outcome_bytes,
                        peak_outcome_bytes,
                        renderer,
                        wake,
                        hold,
                        counts,
                        workers,
                    );
                    if let Some(on_exit) = on_exit {
                        on_exit();
                    }
                }
            });
        }
        Self {
            mailbox,
            outcome,
            active,
            peak_workers,
            outcome_bytes,
            peak_outcome_bytes,
            wake,
            hold,
            counts,
        }
    }

    /// Installs what the worker runs after it parks outcomes: once per drain,
    /// however many it parks in between.
    pub fn set_wake(&self, wake: Wake) {
        *self.wake.wake.lock().expect("preview wake lock") = Some(wake);
    }

    #[cfg(test)]
    pub(crate) fn new_with_renderer(renderer: Arc<PreviewRenderer>) -> Self {
        Self::with_renderer(renderer, None, 1)
    }

    #[cfg(test)]
    fn new_with_workers(renderer: Arc<PreviewRenderer>, workers: usize) -> Self {
        Self::with_renderer(renderer, None, workers)
    }

    #[cfg(test)]
    fn new_with_exit_probe(renderer: Arc<PreviewRenderer>, on_exit: Arc<WorkerExit>) -> Self {
        Self::with_renderer(renderer, Some(on_exit), 1)
    }

    /// Makes `requests` the workers' work, in order. Renders in flight keep
    /// running and parked outcomes stay while `requests` names them; any
    /// other render is cancelled and any other outcome dropped. This call
    /// does not open a reader or admit memory.
    pub fn set_visible(&self, requests: Vec<PreviewRequest>, budget: HostBudget) {
        let (state, signal) = &*self.mailbox;
        let mut queue = state.lock().expect("preview mailbox lock");
        let mut kept = Vec::new();
        for running in &queue.running {
            if !running.cancel.load(Ordering::Acquire) && requests.contains(&running.request) {
                kept.push(running.request.clone());
            } else {
                running.cancel.store(true, Ordering::Release);
            }
        }
        if queue
            .waiting
            .as_ref()
            .is_some_and(|(waiting, _)| !requests.contains(waiting))
        {
            queue.waiting = None;
        }
        kept.extend(queue.waiting.as_ref().map(|(waiting, _)| waiting.clone()));
        let parked: Vec<PreviewRequest> = {
            let mut parked = self.outcome.lock().expect("preview outcome lock");
            let before = parked.len();
            parked.retain(|outcome| requests.contains(&outcome.request));
            self.counts
                .dropped
                .fetch_add((before - parked.len()) as u64, Ordering::AcqRel);
            self.outcome_bytes.store(
                parked
                    .iter()
                    .filter_map(|outcome| outcome.reservation)
                    .map(|reservation| reservation.total)
                    .sum(),
                Ordering::Release,
            );
            parked
                .iter()
                .map(|outcome| outcome.request.clone())
                .collect()
        };
        queue.requests = requests
            .into_iter()
            .filter(|request| !kept.contains(request) && !parked.contains(request))
            .collect();
        queue.budget = budget;
        signal.notify_all();
    }

    /// Starts no further render before `deadline`; a render already running
    /// finishes. A later call moves the deadline, an earlier one does not
    /// shorten it.
    pub fn hold_until(&self, deadline: std::time::Instant) {
        self.hold.hold_until(deadline);
    }

    /// Whether the worker is held as of `now`; see [`Self::hold_until`].
    pub fn held_at(&self, now: std::time::Instant) -> bool {
        self.hold.held_at(now)
    }

    /// Every outcome parked since the last drain, in render order.
    pub fn drain(&self) -> Vec<PreviewOutcome> {
        self.wake.pending.store(false, Ordering::Release);
        let drained = {
            let mut parked = self.outcome.lock().expect("preview outcome lock");
            self.outcome_bytes.store(0, Ordering::Release);
            std::mem::take(&mut *parked)
        };
        if !drained.is_empty() {
            // A request refused while these were parked looks again; the
            // mailbox lock keeps a worker from missing the notification
            // between its claim and its wait.
            let (state, signal) = &*self.mailbox;
            drop(state.lock().expect("preview mailbox lock"));
            signal.notify_all();
        }
        drained
    }

    pub fn metrics(&self) -> PreviewMetrics {
        PreviewMetrics {
            active_workers: *self.active.0.lock().expect("preview activity lock"),
            peak_workers: self.peak_workers.load(Ordering::Acquire),
            outcome_bytes: self.outcome_bytes.load(Ordering::Acquire),
            peak_outcome_bytes: self.peak_outcome_bytes.load(Ordering::Acquire),
            renders_started: self.counts.started.load(Ordering::Acquire),
            renders_finished: self.counts.finished.load(Ordering::Acquire),
            outcomes_dropped: self.counts.dropped.load(Ordering::Acquire),
        }
    }

    /// Cancels current work and drops any unconsumed result before another
    /// background job begins. The returned wait object is never used on UI.
    pub fn quiesce(&self) -> PreviewQuiescence {
        let (state, signal) = &*self.mailbox;
        let mut queue = state.lock().expect("preview mailbox lock");
        queue.cancel_running();
        queue.requests.clear();
        queue.waiting = None;
        signal.notify_all();
        drop(queue);
        clear_outcomes(&self.outcome, &self.outcome_bytes, &self.counts);
        PreviewQuiescence(Arc::clone(&self.active))
    }
}

impl Default for PreviewWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PreviewWorker {
    fn drop(&mut self) {
        let (state, signal) = &*self.mailbox;
        let mut queue = state.lock().expect("preview mailbox lock");
        queue.cancel_running();
        queue.requests.clear();
        queue.waiting = None;
        queue.shutdown = true;
        signal.notify_all();
        drop(queue);
        clear_outcomes(&self.outcome, &self.outcome_bytes, &self.counts);
    }
}

/// Drops every parked outcome and its byte count under the outcome lock, the
/// lock the worker holds while it publishes.
fn clear_outcomes(
    outcome: &Mutex<Vec<PreviewOutcome>>,
    outcome_bytes: &AtomicU64,
    counts: &RenderCounts,
) {
    let mut parked = outcome.lock().expect("preview outcome lock");
    counts
        .dropped
        .fetch_add(parked.len() as u64, Ordering::AcqRel);
    parked.clear();
    outcome_bytes.store(0, Ordering::Release);
}

#[allow(clippy::too_many_arguments)]
fn worker_loop(
    mailbox: Arc<(Mutex<Queue>, Condvar)>,
    outcome: Arc<Mutex<Vec<PreviewOutcome>>>,
    active: Arc<(Mutex<u64>, Condvar)>,
    peak_workers: Arc<AtomicU64>,
    outcome_bytes: Arc<AtomicU64>,
    peak_outcome_bytes: Arc<AtomicU64>,
    renderer: Arc<PreviewRenderer>,
    wake: Arc<PreviewWake>,
    hold: Arc<JobControl>,
    counts: Arc<RenderCounts>,
    workers: usize,
) {
    let publish_active = |queue: &Queue| {
        let count = queue.running.len() as u64;
        *active.0.lock().expect("preview activity lock") = count;
        peak_workers.fetch_max(count, Ordering::AcqRel);
        if count == 0 {
            active.1.notify_all();
        }
    };
    let (state, signal) = &*mailbox;
    // This worker's last render and the request to retry alone with the grant
    // it was refused on, released under the same lock that claims the next.
    let mut finished: Option<(Arc<AtomicBool>, Option<Refused>)> = None;
    loop {
        let (request, admitted, reduced, cancel) = {
            let mut queue = state.lock().expect("preview mailbox lock");
            if let Some((cancel, retry)) = finished.take() {
                queue
                    .running
                    .retain(|running| !Arc::ptr_eq(&running.cancel, &cancel));
                if let Some(retry) = retry {
                    match queue.waiting {
                        None => queue.waiting = Some(retry),
                        Some(_) => queue.requests.push_front(retry.0),
                    }
                }
                signal.notify_all();
            }
            let claimed = loop {
                if queue.shutdown {
                    break None;
                }
                if let Some(claimed) = queue.claim(workers, outcome_bytes.load(Ordering::Acquire)) {
                    break Some(claimed);
                }
                publish_active(&queue);
                queue = signal.wait(queue).expect("preview mailbox lock");
            };
            let Some((request, grant)) = claimed else {
                publish_active(&queue);
                break;
            };
            let cancel = Arc::new(AtomicBool::new(false));
            queue.running.push(Running {
                request: request.clone(),
                cancel: Arc::clone(&cancel),
                grant,
            });
            publish_active(&queue);
            let budget = queue.budget;
            let admitted = budget.reduced_by(budget.bytes().saturating_sub(grant));
            (request, admitted, grant < budget.bytes(), cancel)
        };
        while hold.held() && !cancel.load(Ordering::Acquire) {
            std::thread::sleep(HOLD_SLICE);
        }
        if cancel.load(Ordering::Acquire) {
            finished = Some((cancel, None));
            continue;
        }
        counts.started.fetch_add(1, Ordering::AcqRel);
        let rendered = renderer(&request.source, admitted, &cancel);
        // Only a refusal on the whole allowance is final; any other runs again
        // alone once more of it is free.
        if matches!(rendered, Err(PreviewError::OverBudget))
            && reduced
            && !cancel.load(Ordering::Acquire)
        {
            finished = Some((cancel, Some((request, admitted.bytes()))));
            continue;
        }
        if let Ok((_, reservation)) = &rendered {
            counts.finished.fetch_add(1, Ordering::AcqRel);
            tracing::debug!(
                source = %request.source,
                configured_cap = admitted.bytes(),
                decoder_cache = reservation.decoder_cache,
                read_scratch = reservation.read_scratch,
                band = reservation.band,
                accumulator = reservation.accumulator,
                reduced_samples = reservation.reduced_samples,
                result = reservation.result,
                resident_and_conversion = reservation.resident_and_conversion,
                total = reservation.total,
                step = reservation.step,
                "source preview render reservation"
            );
        }
        let reservation = rendered.as_ref().ok().map(|(_, reservation)| *reservation);
        let result = rendered.map(|(pixels, _)| Arc::new(pixels));
        let mut parked = outcome.lock().expect("preview outcome lock");
        let published = !cancel.load(Ordering::Acquire);
        if published {
            let bytes = reservation.map_or(0, |reservation| reservation.total);
            let total = outcome_bytes.fetch_add(bytes, Ordering::AcqRel) + bytes;
            peak_outcome_bytes.fetch_max(total, Ordering::AcqRel);
            parked.push(PreviewOutcome {
                request,
                result,
                reservation,
            });
        } else if result.is_ok() {
            counts.dropped.fetch_add(1, Ordering::AcqRel);
        }
        drop(parked);
        finished = Some((cancel, None));
        if published {
            wake.parked();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewReservation {
    pub decoder_cache: u64,
    pub read_scratch: u64,
    pub band: u64,
    pub accumulator: u64,
    pub reduced_samples: u64,
    pub result: u64,
    pub resident_and_conversion: u64,
    pub total: u64,
    pub band_rows: u32,
    /// Row and column stride of the sampled grid read from frame 0.
    pub step: u32,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum PreviewError {
    #[error("source preview exceeds its available memory allowance")]
    OverBudget,
    #[error("source preview exceeds its cache allowance")]
    CacheLimit,
    #[error("source preview was cancelled")]
    Cancelled,
    #[error("source preview could not read {0}")]
    Read(String),
}

fn target_dimensions(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let longest = width.max(height).max(1);
    let scale = (f64::from(max_edge) / f64::from(longest)).min(1.0);
    (
        (f64::from(width) * scale).round().max(1.0) as u32,
        (f64::from(height) * scale).round().max(1.0) as u32,
    )
}

/// Shows grey for fewer than three samples per pixel and the first three
/// (red, green, blue) otherwise; any channel past those, such as alpha, is
/// not shown.
fn tonemap_source(samples: &[u16], width: u32, height: u32, spp: u32, rgba: &mut [u8]) {
    let shown = if spp >= 3 { 3 } else { 1 };
    let shown_samples: Cow<[u16]> = if spp == shown {
        Cow::Borrowed(samples)
    } else {
        samples
            .chunks_exact(spp as usize)
            .flat_map(|pixel| pixel[..shown as usize].iter().copied())
            .collect::<Vec<_>>()
            .into()
    };
    if shown == 3 {
        display::tonemap_cpu(&shown_samples, width, height, 3, 0, rgba);
        return;
    }
    for (index, pixel) in rgba.chunks_exact_mut(4).enumerate() {
        let x = index as u32 % width;
        let y = index as u32 / width;
        let value = display::reduce16to8(shown_samples[index], x, y);
        pixel.copy_from_slice(&[value, value, value, 255]);
    }
}

/// The largest stride whose sampled grid is still at least `target_width x
/// target_height`, so the final reduction averages real samples in every cell.
fn sample_step(width: u32, height: u32, target_width: u32, target_height: u32) -> u32 {
    let along = |length: u32, target: u32| {
        if target <= 1 {
            length
        } else {
            (length - 1) / (target - 1)
        }
    };
    along(width, target_width)
        .min(along(height, target_height))
        .max(1)
}

/// Bytes of the reduction to `target_width x target_height`: the accumulator,
/// the reduced samples, the raw result and the resident image plus UI
/// conversion that coexist with it. One worker owns the raw result while
/// those two exist, so all are reserved before any read.
fn reduction_bytes(target_width: u32, target_height: u32, spp: u32) -> (u64, u64, u64, u64) {
    let target_cells = u64::from(target_width) * u64::from(target_height);
    let accumulator = target_cells
        .saturating_mul(u64::from(spp))
        .saturating_mul(8)
        .saturating_add(target_cells.saturating_mul(4));
    let reduced_samples = target_cells
        .saturating_mul(u64::from(spp))
        .saturating_mul(2);
    let result = target_cells.saturating_mul(4);
    (
        accumulator,
        reduced_samples,
        result,
        result.saturating_mul(2),
    )
}

/// Renders what `source` names on the caller's worker thread.
pub fn render_source(
    source: &PreviewSource,
    host_budget: HostBudget,
    cancelled: &AtomicBool,
) -> Result<(PreviewPixels, PreviewReservation), PreviewError> {
    match source {
        PreviewSource::Frame(path) => render_cancellable(path, host_budget, cancelled),
        PreviewSource::Checkpoint {
            project,
            key,
            held,
            planes,
            ..
        } => render_checkpoint_cancellable(
            project.as_ref().map(|project| &project.0),
            key,
            (&held.0, planes.0.as_deref()),
            (MAX_EDGE, MAX_CACHE_BYTES),
            host_budget,
            cancelled,
        ),
    }
}

/// A checkpoint's rendered result reduced to at most `edge` for a result
/// preview. Only a checkpoint is a result.
fn render_result(
    source: &PreviewSource,
    edge: u32,
    host_budget: HostBudget,
    cancelled: &AtomicBool,
) -> Result<(PreviewPixels, PreviewReservation), PreviewError> {
    let _scope = crate::diagnostics::measurement_scope("gui_result_preview_render");
    match source {
        PreviewSource::Frame(path) => Err(PreviewError::Read(format!(
            "{} is a frame, not a result",
            path.display()
        ))),
        PreviewSource::Checkpoint {
            project,
            key,
            held,
            planes,
            ..
        } => render_checkpoint_cancellable(
            project.as_ref().map(|project| &project.0),
            key,
            (&held.0, planes.0.as_deref()),
            (edge, u64::MAX),
            host_budget,
            cancelled,
        ),
    }
}

/// A checkpoint's rendered result reduced to at most `max_edge` on the long
/// edge, keeping its aspect, and refused past `cache_cap` bytes of result.
/// A held row renders from `held` over its saved or held base; a saved row
/// whose render the plane cache under `planes` holds streams from that TIFF.
/// Bands stream into the reduction, so the full image is never held; source
/// frames open under what remains of `host_budget`, and cancellation is
/// checked between bands.
fn render_checkpoint_cancellable(
    project: Option<&ProjectSnapshot>,
    key: &str,
    (held, planes): (&[InMemoryCheckpoint], Option<&Path>),
    (max_edge, cache_cap): (u32, u64),
    host_budget: HostBudget,
    cancelled: &AtomicBool,
) -> Result<(PreviewPixels, PreviewReservation), PreviewError> {
    let read = |error: ProjectError| PreviewError::Read(error.to_string());
    if cancelled.load(Ordering::Acquire) {
        return Err(PreviewError::Cancelled);
    }
    let mut project = project
        .map(ProjectSnapshot::open)
        .transpose()
        .map_err(read)?;
    let image = match held_index(key) {
        Some(index) => CheckpointImage::prepare_unsaved(held, index, project.as_ref()),
        None => match project.as_ref() {
            Some(project) => {
                let cached = planes.and_then(|root| {
                    match crate::job::cached_checkpoint_planes(project, root, key) {
                        Ok(crate::job::CheckpointPlanes::Ready(composite, _)) => {
                            CheckpointImage::prepare_materialized(project, key, &composite).ok()
                        }
                        _ => None,
                    }
                });
                cached.map_or_else(|| CheckpointImage::prepare(project, key), Ok)
            }
            None => {
                return Err(PreviewError::Read(format!(
                    "checkpoint {key} is not in an open project"
                )));
            }
        },
    }
    .map_err(read)?;
    let spp = image.samples_per_pixel;
    let (target_width, target_height) = target_dimensions(image.width, image.height, max_edge);
    let (accumulator, reduced_samples, result, resident_and_conversion) =
        reduction_bytes(target_width, target_height, spp);
    if result.saturating_add(resident_and_conversion) > cache_cap {
        return Err(PreviewError::CacheLimit);
    }
    let total = accumulator
        .saturating_add(reduced_samples)
        .saturating_add(result)
        .saturating_add(resident_and_conversion);
    if total > host_budget.bytes() {
        return Err(PreviewError::OverBudget);
    }
    let image = image
        .with_memory_cap(Some(host_budget.reduced_by(total).bytes()))
        .with_develop_root(planes.map(|root| root.join("developed")));
    let mut reducer =
        Downsampler::new_full_source(image.width, image.height, spp, target_width, target_height);
    let rendered = image.render(project.as_mut(), image.full(), &mut |band, rect| {
        if cancelled.load(Ordering::Acquire) {
            return Err(ProjectError::Io {
                path: PathBuf::new(),
                source: std::io::ErrorKind::Interrupted.into(),
            });
        }
        reducer.add_band(band, rect);
        Ok(())
    });
    match rendered {
        Err(_) if cancelled.load(Ordering::Acquire) => return Err(PreviewError::Cancelled),
        Err(error) => return Err(read(error)),
        Ok(()) => {}
    }
    let samples = reducer.finish();
    let mut rgba = vec![0; result as usize];
    tonemap_source(&samples, target_width, target_height, spp, &mut rgba);
    Ok((
        PreviewPixels {
            width: target_width,
            height: target_height,
            rgba,
        },
        PreviewReservation {
            decoder_cache: 0,
            read_scratch: 0,
            band: 0,
            accumulator,
            reduced_samples,
            result,
            resident_and_conversion,
            total,
            band_rows: 0,
            step: 1,
        },
    ))
}

/// Renders one original source on the caller's worker thread.  This function
/// opens and reads only here; callers on the UI thread only enqueue identities.
pub fn render(
    path: &Path,
    host_budget: HostBudget,
) -> Result<(PreviewPixels, PreviewReservation), PreviewError> {
    render_cancellable(path, host_budget, &AtomicBool::new(false))
}

/// [`render`]'s cancellation-aware worker entry point.  Cancellation is
/// checked between bounded bands, never by a UI caller.
pub fn render_cancellable(
    path: &Path,
    host_budget: HostBudget,
    cancelled: &AtomicBool,
) -> Result<(PreviewPixels, PreviewReservation), PreviewError> {
    render_with_max_step(path, host_budget, cancelled, u32::MAX)
}

/// Where a preview reads its source samples.
enum Samples {
    /// A RAW frame's 2 x 2-binned read and the plan it was admitted on.
    Binned {
        plan: focusforge_core::io::raw::BinnedReadPlan,
        frame: focusforge_core::io::raw::BinnedFrame,
    },
    /// The frame set's reader, with the share of the budget its decoded-frame
    /// cache takes.
    Reader {
        reader: Box<dyn focusforge_core::io::FrameReader>,
        decoder_share: u64,
    },
}

/// The binned read of a RAW source more than twice the preview size, when
/// its own peak and the reduction fit `cap`. It is admitted before any
/// frame-set open, whose reservation covers the full develop. `None` takes
/// the full read: another file, a smaller source, a refusal or a peak over
/// `cap`.
fn binned_samples(
    path: &Path,
    cap: u64,
    cancelled: &AtomicBool,
    max_step: u32,
) -> Result<Option<Samples>, PreviewError> {
    if !crate::canvas::is_raw_frame(path) {
        return Ok(None);
    }
    let Ok(plan) = focusforge_core::io::raw::binned_read_plan(path) else {
        return Ok(None);
    };
    let (target_width, target_height) = target_dimensions(plan.width, plan.height, MAX_EDGE);
    let (accumulator, reduced_samples, result, resident_and_conversion) =
        reduction_bytes(target_width, target_height, 3);
    let reduction = accumulator
        .saturating_add(reduced_samples)
        .saturating_add(result)
        .saturating_add(resident_and_conversion);
    let step =
        sample_step(plan.width, plan.height, target_width, target_height).min(max_step.max(1));
    if step < 2
        || result.saturating_add(resident_and_conversion) > MAX_CACHE_BYTES
        || plan.peak_bytes.saturating_add(reduction) > cap
    {
        return Ok(None);
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(PreviewError::Cancelled);
    }
    match focusforge_core::io::raw::read_binned(path) {
        Ok(frame) => Ok(Some(Samples::Binned { plan, frame })),
        Err(focusforge_core::io::raw::RawError::Unsupported { .. }) => Ok(None),
        Err(error) => Err(PreviewError::Read(error.to_string())),
    }
}

fn render_with_max_step(
    path: &Path,
    host_budget: HostBudget,
    cancelled: &AtomicBool,
    max_step: u32,
) -> Result<(PreviewPixels, PreviewReservation), PreviewError> {
    let cap = host_budget.bytes();
    let input = match binned_samples(path, cap, cancelled, max_step)? {
        Some(binned) => binned,
        None => {
            let frame_set = open_frame_set(&[path.to_path_buf()], host_budget).map_err(
                |error| match error {
                    // The RAW open refuses a budget below one frame's decode reservation.
                    focusforge_core::io::FrameError::Raw(
                        focusforge_core::io::RawError::CacheTooSmall { .. },
                    ) => PreviewError::OverBudget,
                    error => PreviewError::Read(error.to_string()),
                },
            )?;
            Samples::Reader {
                decoder_share: cap.saturating_sub(frame_set.scheduler_budget.bytes()),
                reader: frame_set.reader,
            }
        }
    };
    let (width, height, spp, format) = match &input {
        Samples::Binned { plan, .. } => (plan.width, plan.height, 3, SampleFormat::F32),
        Samples::Reader { reader, .. } => {
            let frame = reader.frame(0);
            let format = reader.sample_format();
            (frame.width, frame.height, frame.samples_per_pixel, format)
        }
    };
    // A RAW frame is read as f32 and narrowed through the highlight clip, so a
    // saturated highlight shows neutral; any other frame reads plain u16.
    let clip = focusforge_core::io::raw::document_clip(Some(path), &[], format, spp);
    let (target_width, target_height) = target_dimensions(width, height, MAX_EDGE);
    let (accumulator, reduced_samples, result, resident_and_conversion) =
        reduction_bytes(target_width, target_height, spp);
    if result.saturating_add(resident_and_conversion) > MAX_CACHE_BYTES {
        return Err(PreviewError::CacheLimit);
    }
    let reduction = accumulator
        .saturating_add(reduced_samples)
        .saturating_add(result)
        .saturating_add(resident_and_conversion);
    let (decoder_cache, step, source_width, source_height, bin) = match &input {
        Samples::Binned { plan, frame } => (
            plan.peak_bytes,
            sample_step(frame.width, frame.height, target_width, target_height),
            frame.width,
            frame.height,
            2,
        ),
        Samples::Reader { decoder_share, .. } => (
            *decoder_share,
            sample_step(width, height, target_width, target_height).min(max_step.max(1)),
            width,
            height,
            1,
        ),
    };
    let base = decoder_cache.saturating_add(reduction);
    let nz_step = NonZeroU32::new(step).expect("the sampling step is at least 1");
    let grid_width = source_width.div_ceil(step);
    let grid_height = source_height.div_ceil(step);
    // A clip, or the binned read's f32 samples, add the f32 band the u16 band
    // is narrowed from.
    let wide_band = clip.is_some() || matches!(input, Samples::Binned { .. });
    let sample_bytes: u64 = if wide_band { 2 + 4 } else { 2 };
    let band_samples_per_row = u64::from(grid_width).saturating_mul(u64::from(spp));
    let bytes_per_row = band_samples_per_row.saturating_mul(sample_bytes);
    // A stepped read of a row-at-a-time reader holds one full-width source row,
    // in f32 when a clip is applied.
    let step_row = if step > 1 && matches!(input, Samples::Reader { .. }) {
        u64::from(width)
            .saturating_mul(u64::from(spp))
            .saturating_mul(if clip.is_some() { 4 } else { 2 })
    } else {
        0
    };
    let mut band_rows = 64u32.min(grid_height.max(1));
    let reservation = loop {
        let band = bytes_per_row.saturating_mul(u64::from(band_rows));
        let read_scratch = match &input {
            Samples::Binned { .. } => 0,
            Samples::Reader { reader, .. } if step > 1 => {
                reader.read_scratch_bytes(width, 1).saturating_add(step_row)
            }
            Samples::Reader { reader, .. } => reader.read_scratch_bytes(width, band_rows),
        };
        let total = base.saturating_add(band).saturating_add(read_scratch);
        if total <= cap {
            break PreviewReservation {
                decoder_cache,
                read_scratch,
                band,
                accumulator,
                reduced_samples,
                result,
                resident_and_conversion,
                total,
                band_rows,
                step: step * bin,
            };
        }
        if band_rows == 1 {
            return Err(PreviewError::OverBudget);
        }
        band_rows = (band_rows / 2).max(1);
    };

    let mut reducer =
        Downsampler::new_full_source(grid_width, grid_height, spp, target_width, target_height);
    let band_samples = (band_samples_per_row * u64::from(reservation.band_rows)) as usize;
    let mut band = vec![0u16; band_samples];
    let mut wide = vec![0f32; if wide_band { band_samples } else { 0 }];
    let mut grid_row = 0;
    let bands = crate::diagnostics::measurement_scope("source_preview_bands");
    while grid_row < grid_height {
        if cancelled.load(Ordering::Acquire) {
            return Err(PreviewError::Cancelled);
        }
        let rows = reservation.band_rows.min(grid_height - grid_row);
        let source_y = grid_row * step;
        let source = Rect::new(
            0,
            source_y,
            source_width,
            (rows * step).min(source_height - source_y),
        );
        let grid = Rect::new(0, grid_row, grid_width, rows);
        let samples = grid.width as usize * grid.height as usize * spp as usize;
        match (&input, &clip) {
            (Samples::Binned { frame, .. }, clip) => {
                let row_len = source_width as usize * 3;
                let grid_rows = wide[..samples].chunks_exact_mut(grid_width as usize * 3);
                for (row, target) in grid_rows.enumerate() {
                    let line = (source_y as usize + row * step as usize) * row_len;
                    for (column, pixel) in target.chunks_exact_mut(3).enumerate() {
                        let at = line + column * step as usize * 3;
                        pixel.copy_from_slice(&frame.samples[at..at + 3]);
                    }
                }
                match clip {
                    Some(clip) => clip.narrow_band(&wide[..samples], &mut band[..samples]),
                    None => {
                        for (sample, value) in band.iter_mut().zip(&wide[..samples]) {
                            *sample = focusforge_core::tile::Sample::narrow(*value);
                        }
                    }
                }
            }
            (Samples::Reader { reader, .. }, Some(clip)) => {
                reader
                    .read(
                        ReadReq::plain(0, source).stepped(nz_step, spp),
                        ReadBuf::F32(&mut wide[..samples]),
                    )
                    .map_err(|error| PreviewError::Read(error.to_string()))?;
                clip.narrow_band(&wide[..samples], &mut band[..samples]);
            }
            (Samples::Reader { reader, .. }, None) => {
                reader
                    .read(
                        ReadReq::plain(0, source).stepped(nz_step, spp),
                        ReadBuf::U16(&mut band[..samples]),
                    )
                    .map_err(|error| PreviewError::Read(error.to_string()))?;
            }
        }
        reducer.add_band(&band[..samples], grid);
        grid_row += rows;
    }
    drop(bands);
    let samples = reducer.finish();
    let mut rgba = vec![0; result as usize];
    tonemap_source(&samples, target_width, target_height, spp, &mut rgba);
    Ok((
        PreviewPixels {
            width: target_width,
            height: target_height,
            rgba,
        },
        reservation,
    ))
}

#[cfg(test)]
#[path = "../../core/tests/common/raw_dng.rs"]
mod raw_dng_fixture;

#[cfg(test)]
#[path = "../../core/tests/common/reference_stack.rs"]
mod reference_stack_fixture;

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};

    use focusforge_core::tile::HostBudget;

    use super::{
        MAX_EDGE, PreviewError, PreviewOutcome, PreviewPixels, PreviewRequest, PreviewReservation,
        PreviewSource, PreviewWorker, target_dimensions, tonemap_source,
    };

    fn frame(name: &str) -> PreviewSource {
        PreviewSource::Frame(PathBuf::from(name))
    }

    fn request(name: &str) -> PreviewRequest {
        PreviewRequest {
            tab_id: 1,
            source: frame(name),
        }
    }

    fn reservation() -> PreviewReservation {
        PreviewReservation {
            decoder_cache: 0,
            read_scratch: 0,
            band: 0,
            accumulator: 0,
            reduced_samples: 0,
            result: 4,
            resident_and_conversion: 8,
            total: 12,
            band_rows: 1,
            step: 1,
        }
    }

    #[test]
    fn preview_refusal_names_free_ram() {
        use focusforge_core::host::HostFacts;

        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/mantis-64-deflate-p1-strip-ii/frames/00.tif");
        let budget = HostBudget::host_derived(&HostFacts::new(1 << 30, 1, None, None, 1));
        let error = super::render(&path, budget).expect_err("no free RAM refuses");
        let PreviewError::Read(text) = &error else {
            panic!("expected a read refusal, got {error:?}");
        };
        assert!(text.contains("free RAM"), "{text}");
        assert!(!text.contains("memory limit"), "{text}");
    }

    #[test]
    fn target_dimensions_keep_original_aspect_under_the_edge_limit() {
        assert_eq!(target_dimensions(800, 200, MAX_EDGE), (256, 64));
        assert_eq!(target_dimensions(200, 800, MAX_EDGE), (64, 256));
        assert_eq!(target_dimensions(1, 1, MAX_EDGE), (1, 1));
    }

    #[test]
    fn mono_sources_use_neutral_display_values_not_zmap_sentinel_handling() {
        let mut rgba = [0u8; 12];
        tonemap_source(&[0, u16::MAX, 32_768], 3, 1, 1, &mut rgba);
        assert_eq!(&rgba[0..4], &[0, 0, 0, 255]);
        assert_eq!(&rgba[4..8], &[255, 255, 255, 255]);
        assert!(rgba[8] > 0 && rgba[8] < 255);
        assert_eq!(rgba[8], rgba[9]);
        assert_eq!(rgba[9], rgba[10]);
    }

    #[test]
    fn real_tiff_previews_keep_full_edges_for_both_readers_and_small_sources() {
        use focusforge_core::io::{
            ReaderKind, StripCompression, StripSpec, StripWriter, open_frame_set,
        };

        let directory = tempfile::tempdir().unwrap();
        let cap = 32 * 1024 * 1024;
        for (width, height, spp, expected_size) in [
            (1u32, 1u32, 1u32, (1, 1)),
            (3, 2, 3, (3, 2)),
            (513, 127, 3, (256, 63)),
            (127, 513, 1, (63, 256)),
        ] {
            let mut bytes = Vec::new();
            for y in 0..height {
                for x in 0..width {
                    let edge = if width > height {
                        x < 4 || x >= width.saturating_sub(4)
                    } else {
                        y < 4 || y >= height.saturating_sub(4)
                    };
                    for channel in 0..spp {
                        let value = if edge && (spp == 1 || channel == 1) {
                            u16::MAX
                        } else {
                            0
                        };
                        bytes.extend_from_slice(&value.to_le_bytes());
                    }
                }
            }
            let mut previous = None;
            for (compression, kind) in [
                (StripCompression::None, ReaderKind::Mmap),
                (StripCompression::Deflate, ReaderKind::Decoded),
            ] {
                let path = directory.path().join("source.tif");
                let mut writer = StripWriter::create(
                    &path,
                    StripSpec {
                        width,
                        height,
                        samples_per_pixel: spp,
                        bits_per_sample: 16,
                        compression,
                        description: None,
                        metadata: Default::default(),
                    },
                )
                .unwrap();
                writer.write_rows(&bytes).unwrap();
                writer.finish().unwrap();
                let original = std::fs::read(&path).unwrap();
                assert_eq!(
                    open_frame_set(std::slice::from_ref(&path), HostBudget::explicit(cap))
                        .unwrap()
                        .kind,
                    kind
                );
                let (preview, reservation) = super::render(&path, HostBudget::explicit(cap))
                    .expect("supported original TIFF renders within its host allowance");
                assert_eq!((preview.width, preview.height), expected_size);
                let edge_pixel = if spp == 1 {
                    [255, 255, 255, 255]
                } else {
                    [0, 255, 0, 255]
                };
                assert_eq!(&preview.rgba[..4], &edge_pixel);
                assert_eq!(&preview.rgba[preview.rgba.len() - 4..], &edge_pixel);
                if width > 8 || height > 8 {
                    let center =
                        ((preview.height / 2 * preview.width + preview.width / 2) * 4) as usize;
                    assert_eq!(&preview.rgba[center..center + 4], &[0, 0, 0, 255]);
                }
                assert!(reservation.total <= cap);
                assert_eq!(
                    reservation.band,
                    u64::from(width.div_ceil(reservation.step))
                        * u64::from(spp)
                        * 2
                        * u64::from(reservation.band_rows),
                    "a plain read reserves no f32 band"
                );
                assert_eq!(reservation.decoder_cache == 0, kind == ReaderKind::Mmap);
                if width == 513 && kind == ReaderKind::Mmap {
                    let (smaller_band, smaller_reservation) =
                        super::render(&path, HostBudget::explicit(800_000)).unwrap();
                    assert!(smaller_reservation.band_rows < reservation.band_rows);
                    assert!(smaller_reservation.total <= 800_000);
                    assert_eq!(smaller_band, preview);
                    assert!(matches!(
                        super::render(&path, HostBudget::explicit(1)),
                        Err(PreviewError::OverBudget)
                    ));
                }
                assert_eq!(std::fs::read(&path).unwrap(), original);
                if let Some(previous) = previous.replace(preview.clone()) {
                    assert_eq!(
                        preview, previous,
                        "compression must not change preview pixels"
                    );
                }
            }
        }
    }

    fn write_gradient_tiff(
        path: &Path,
        width: u32,
        height: u32,
        spp: u32,
        compression: focusforge_core::io::StripCompression,
    ) {
        let mut bytes = Vec::new();
        for y in 0..height {
            for x in 0..width {
                for channel in 0..spp {
                    let value = ((x * 7 + y * 13 + channel * 1000) % 60_000) as u16;
                    bytes.extend_from_slice(&value.to_le_bytes());
                }
            }
        }
        write_tiff(path, width, height, spp, compression, &bytes);
    }

    fn write_tiff(
        path: &Path,
        width: u32,
        height: u32,
        spp: u32,
        compression: focusforge_core::io::StripCompression,
        bytes: &[u8],
    ) {
        use focusforge_core::io::{StripSpec, StripWriter};

        let mut writer = StripWriter::create(
            path,
            StripSpec {
                width,
                height,
                samples_per_pixel: spp,
                bits_per_sample: 16,
                compression,
                description: None,
                metadata: Default::default(),
            },
        )
        .unwrap();
        writer.write_rows(bytes).unwrap();
        writer.finish().unwrap();
    }

    #[test]
    fn stepped_preview_follows_the_target_in_both_axes() {
        use focusforge_core::io::{ReaderKind, StripCompression, open_frame_set};

        let directory = tempfile::tempdir().unwrap();
        let cap = 32 * 1024 * 1024;
        // (width, height, step, grid width, grid height)
        for (width, height, step, grid_width, grid_height) in [
            (1000u32, 37u32, 3u32, 334u32, 13u32),
            (37, 1000, 3, 13, 334),
            (200, 120, 1, 200, 120),
        ] {
            for spp in [1u32, 3] {
                for (compression, kind) in [
                    (StripCompression::None, ReaderKind::Mmap),
                    (StripCompression::Deflate, ReaderKind::Decoded),
                ] {
                    let path = directory.path().join("source.tif");
                    write_gradient_tiff(&path, width, height, spp, compression);
                    assert_eq!(
                        open_frame_set(std::slice::from_ref(&path), HostBudget::explicit(cap))
                            .unwrap()
                            .kind,
                        kind
                    );
                    let label = format!("{width}x{height} spp {spp} {kind:?}");
                    let (preview, reservation) =
                        super::render(&path, HostBudget::explicit(cap)).expect(&label);
                    assert_eq!(
                        (preview.width, preview.height),
                        target_dimensions(width, height, MAX_EDGE),
                        "{label}"
                    );
                    assert_eq!(reservation.step, step, "{label}");
                    assert_eq!(
                        reservation.band,
                        u64::from(grid_width)
                            * u64::from(spp)
                            * 2
                            * u64::from(reservation.band_rows),
                        "{label}: the band is sized from the sampled grid width"
                    );
                    assert_eq!(reservation.band_rows, 64.min(grid_height), "{label}");
                    assert!(reservation.total <= cap, "{label}");
                    assert!(
                        preview.rgba.chunks_exact(4).all(|pixel| pixel[3] == 255),
                        "{label}"
                    );
                }
            }
        }
    }

    #[test]
    fn stepped_preview_keeps_a_flat_source_flat() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("flat.tif");
        let (width, height) = (1500u32, 900u32);
        let bytes: Vec<u8> =
            std::iter::repeat_n(40_000u16.to_le_bytes(), (width * height * 3) as usize)
                .flatten()
                .collect();
        write_tiff(
            &path,
            width,
            height,
            3,
            focusforge_core::io::StripCompression::None,
            &bytes,
        );

        let cap = 32 * 1024 * 1024;
        let (stepped, stepped_reservation) =
            super::render(&path, HostBudget::explicit(cap)).unwrap();
        let (full, full_reservation) = super::render_with_max_step(
            &path,
            HostBudget::explicit(cap),
            &AtomicBool::new(false),
            1,
        )
        .unwrap();
        assert!(stepped_reservation.step > 1);
        assert_eq!(full_reservation.step, 1);
        assert_eq!(
            stepped, full,
            "a flat source reduces to the same pixels at any step"
        );
    }

    /// Per-thumbnail time of the full read (stride 1) against the stepped read on
    /// one reference-stack frame: `FOCUSFORGE_REFERENCE_STACK=<subject dir>`.
    #[test]
    #[ignore = "reads a reference-stack frame; set FOCUSFORGE_REFERENCE_STACK"]
    fn reference_thumbnail_timing() {
        let Some(directory) = super::reference_stack_fixture::reference_stack_dir() else {
            return;
        };
        let mut frames: Vec<_> = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "tif"))
            .collect();
        frames.sort();
        let frame = frames
            .first()
            .expect("the reference directory holds a .tif");
        let budget = HostBudget::explicit(512 * 1024 * 1024);
        let time = |max_step: u32| {
            let cancelled = AtomicBool::new(false);
            let (_, reservation) =
                super::render_with_max_step(frame, budget, &cancelled, max_step).unwrap();
            let mut runs: Vec<_> = (0..5)
                .map(|_| {
                    let start = std::time::Instant::now();
                    super::render_with_max_step(frame, budget, &cancelled, max_step).unwrap();
                    start.elapsed()
                })
                .collect();
            runs.sort();
            (runs[runs.len() / 2], reservation)
        };
        let (full, full_reservation) = time(1);
        let (stepped, stepped_reservation) = time(u32::MAX);
        println!(
            "thumbnail of {}: step {} {:.1} ms, step {} {:.1} ms",
            frame.display(),
            full_reservation.step,
            full.as_secs_f64() * 1e3,
            stepped_reservation.step,
            stepped.as_secs_f64() * 1e3,
        );
        assert!(
            stepped < full,
            "the stepped read is faster than the full read"
        );
    }

    #[test]
    fn supported_raw_preview_is_bounded_colored_and_leaves_original_untouched() {
        let source = unsaturated_dng();
        let original = std::fs::read(source.path()).unwrap();
        let cap = 4 * 1024 * 1024;
        let (preview, reservation) = super::render(source.path(), HostBudget::explicit(cap))
            .expect("supported Bayer DNG renders with bounded development");
        assert_eq!((preview.width, preview.height), (32, 16));
        assert_eq!(
            preview.rgba.len(),
            (preview.width * preview.height * 4) as usize
        );
        assert!(preview.rgba.chunks_exact(4).all(|pixel| pixel[3] == 255));
        assert!(
            preview
                .rgba
                .chunks_exact(4)
                .any(|pixel| pixel[0] != pixel[1])
        );
        assert!(reservation.decoder_cache > 0);
        assert!(reservation.total <= cap);
        assert_eq!(std::fs::read(source.path()).unwrap(), original);
    }

    /// A 32 x 16 DNG with no saturated sample.
    fn unsaturated_dng() -> tempfile::NamedTempFile {
        use super::raw_dng_fixture::{DngSpec, write_dng};

        let mut spec = DngSpec::new(12, 64, 4095, [0, 1, 1, 2], Vec::new());
        spec.width = 32;
        spec.height = 16;
        spec.samples = (0..16)
            .flat_map(|y| (0..32).map(move |x| [2048, 1024, 1024, 512][(y % 2) * 2 + x % 2]))
            .collect();
        write_dng(&spec, false)
    }

    #[test]
    fn raw_preview_without_highlights_matches_the_plain_read() {
        let source = unsaturated_dng();
        let (preview, _) = super::render(source.path(), HostBudget::explicit(4 * 1024 * 1024))
            .expect("the RAW frame renders");
        let reader = focusforge_core::io::open_frame_set(
            &[source.path().to_path_buf()],
            HostBudget::explicit(4 * 1024 * 1024),
        )
        .unwrap()
        .reader;
        let whole = focusforge_core::tile::Rect::new(0, 0, 32, 16);
        let mut plain = vec![0u16; 32 * 16 * 3];
        let req = focusforge_core::algorithm::ReadReq::plain(0, whole);
        reader.read(req, (&mut plain[..]).into()).unwrap();
        let mut reducer = focusforge_core::display::Downsampler::new_full_source(32, 16, 3, 32, 16);
        reducer.add_band(&plain, whole);
        let mut expected = vec![0u8; 32 * 16 * 4];
        tonemap_source(&reducer.finish(), 32, 16, 3, &mut expected);
        assert_eq!(preview.rgba, expected);
    }

    /// A 600 x 300 DNG whose body is a checker around 2700 with a saturated
    /// patch over x 200..400, y 100..200.
    fn saturated_patch_dng() -> tempfile::NamedTempFile {
        use super::raw_dng_fixture::{DngSpec, write_dng};

        let mut spec = DngSpec::new(12, 64, 4095, [0, 1, 1, 2], Vec::new());
        spec.width = 600;
        spec.height = 300;
        spec.as_shot_neutral = Some([0.5, 1.0, 0.625]);
        spec.samples = (0..300u32)
            .flat_map(|y| {
                (0..600u32).map(move |x| {
                    if (200..400).contains(&x) && (100..200).contains(&y) {
                        4095
                    } else {
                        2700 + 380 * ((x / 2 + y / 2) % 2) as u16
                    }
                })
            })
            .collect();
        write_dng(&spec, false)
    }

    #[test]
    fn raw_preview_of_a_saturated_patch_is_neutral() {
        let source = saturated_patch_dng();
        let reader = focusforge_core::io::open_frame_set(
            &[source.path().to_path_buf()],
            HostBudget::explicit(64 * 1024 * 1024),
        )
        .unwrap()
        .reader;
        let clip = focusforge_core::io::raw::highlight_clip(source.path(), &[])
            .unwrap()
            .expect("a three-channel RAW frame has a highlight clip");
        let mut wide = [0f32; 3];
        let centre = focusforge_core::tile::Rect::new(300, 150, 1, 1);
        let req = focusforge_core::algorithm::ReadReq::plain(0, centre);
        reader.read(req, (&mut wide[..]).into()).unwrap();
        let mut expected = [0u8; 4];
        tonemap_source(&clip.narrow(wide), 1, 1, 3, &mut expected);
        assert!(
            expected[..3].iter().all(|&c| c.abs_diff(expected[0]) <= 1),
            "the clip narrows the patch to a neutral colour: {expected:?}"
        );

        let cap = 8 * 1024 * 1024;
        for max_step in [u32::MAX, 1] {
            let (preview, reservation) = super::render_with_max_step(
                source.path(),
                HostBudget::explicit(cap),
                &AtomicBool::new(false),
                max_step,
            )
            .unwrap();
            assert_eq!(reservation.step, if max_step == 1 { 1 } else { 2 });
            let at = ((preview.height / 2 * preview.width + preview.width / 2) * 4) as usize;
            let pixel = &preview.rgba[at..at + 3];
            assert!(
                pixel.iter().all(|&c| c.abs_diff(pixel[0]) <= 1),
                "step {}: the patch interior is neutral, got {pixel:?}",
                reservation.step
            );
            assert_eq!(pixel, &expected[..3], "step {}", reservation.step);
            let grid_width = u64::from(600u32.div_ceil(reservation.step));
            assert_eq!(
                reservation.band,
                grid_width * 3 * 6 * u64::from(reservation.band_rows)
            );
            assert!(reservation.total <= cap);
        }
    }

    #[test]
    fn large_bayer_raw_previews_from_the_binned_read() {
        use super::raw_dng_fixture::{DngSpec, write_dng};

        let cap = 8 * 1024 * 1024;
        let decoder_cache = |path: &Path| {
            super::render(path, HostBudget::explicit(cap))
                .expect("the RAW frame renders")
                .1
                .decoder_cache
        };
        let large = saturated_patch_dng();
        let plan = focusforge_core::io::raw::binned_read_plan(large.path())
            .expect("a Bayer DNG plans a binned read");
        assert_eq!(decoder_cache(large.path()), plan.peak_bytes);
        let grant = below_the_open_reservation(large.path(), 600 * 300);
        let (_, reservation) = super::render(large.path(), HostBudget::explicit(grant))
            .expect("the binned read fits below the full read's open reservation");
        assert_eq!(reservation.decoder_cache, plan.peak_bytes);
        assert!(reservation.total <= grant);
        let small = unsaturated_dng();
        assert_eq!(decoder_cache(small.path()), cap / 4);
        let mut mono = DngSpec::new(12, 64, 4095, [0, 1, 1, 2], vec![1500; 600 * 300]);
        (mono.width, mono.height, mono.monochrome) = (600, 300, true);
        let mono = write_dng(&mono, false);
        // The full read refuses this monochrome DNG; the preview keeps that
        // read and its outcome.
        let outcome = |max_step| {
            super::render_with_max_step(
                mono.path(),
                HostBudget::explicit(cap),
                &AtomicBool::new(false),
                max_step,
            )
            .map(|(_, reservation)| reservation.decoder_cache)
        };
        assert_eq!(
            format!("{:?}", outcome(u32::MAX)),
            format!("{:?}", outcome(1))
        );
    }

    /// One byte below the reservation the full read's open takes for a RAW
    /// file of `raw_pixels`: 30 bytes per raw pixel plus the file.
    fn below_the_open_reservation(path: &Path, raw_pixels: u64) -> u64 {
        let file_size = std::fs::metadata(path).expect("RAW file size").len();
        let grant = raw_pixels * 30 + file_size - 1;
        assert!(
            matches!(
                focusforge_core::io::open_frame_set(
                    &[path.to_path_buf()],
                    HostBudget::explicit(grant)
                ),
                Err(focusforge_core::io::FrameError::Raw(
                    focusforge_core::io::RawError::CacheTooSmall { .. }
                ))
            ),
            "the open refuses {grant} bytes"
        );
        grant
    }

    /// A `width x height` LinearRaw DNG of one flat colour, three 16-bit
    /// samples per pixel.
    fn flat_linear_dng(width: u32, height: u32, truncate: bool) -> tempfile::NamedTempFile {
        use super::raw_dng_fixture::{DngSpec, write_dng};

        let pixels = (width * height) as usize;
        let mut spec = DngSpec::linear(3, 256, 65535, [20000, 30000, 12000].repeat(pixels));
        (spec.width, spec.height) = (width, height);
        write_dng(&spec, truncate)
    }

    #[test]
    fn linear_dng_preview_reads_reduced() {
        let cap = 16 * 1024 * 1024;
        let large = flat_linear_dng(600, 300, false);
        let plan = focusforge_core::io::raw::binned_read_plan(large.path())
            .expect("a LinearRaw DNG plans a binned read");
        let (reduced, reservation) = super::render(large.path(), HostBudget::explicit(cap))
            .expect("the LinearRaw frame renders");
        assert_eq!(reservation.decoder_cache, plan.peak_bytes);
        assert_eq!(reservation.step, 2);
        let (full, full_reservation) = super::render_with_max_step(
            large.path(),
            HostBudget::explicit(cap),
            &AtomicBool::new(false),
            1,
        )
        .expect("the full read renders");
        assert_eq!(full_reservation.step, 1);
        assert_eq!(
            (reduced.width, reduced.height),
            (full.width, full.height),
            "the reduced read keeps the preview size"
        );
        assert_eq!(reduced.rgba, full.rgba, "a flat colour previews alike");

        let grant = below_the_open_reservation(large.path(), 600 * 300);
        let (_, reservation) = super::render(large.path(), HostBudget::explicit(grant))
            .expect("the reduced read fits below the full read's open reservation");
        assert_eq!(reservation.decoder_cache, plan.peak_bytes);
        assert!(reservation.total <= grant);

        // At most twice the preview size, the full read and its decode share.
        let small = flat_linear_dng(32, 16, false);
        let budget = HostBudget::explicit(cap);
        let held = cap
            - focusforge_core::io::open_frame_set(&[small.path().to_path_buf()], budget)
                .expect("the small DNG opens")
                .scheduler_budget
                .bytes();
        let (_, reservation) = super::render(small.path(), budget).expect("the small DNG renders");
        assert_eq!((reservation.step, reservation.decoder_cache), (1, held));

        let truncated = flat_linear_dng(600, 300, true);
        let failed = super::render(truncated.path(), budget);
        assert!(
            matches!(failed, Err(PreviewError::Read(_))),
            "a truncated LinearRaw DNG fails the row: {failed:?}"
        );
    }

    #[test]
    fn a_raw_source_below_its_decode_reservation_is_refused_as_over_budget() {
        let source = unsaturated_dng();
        let refused = super::render(source.path(), HostBudget::explicit(1024)).err();
        assert!(
            matches!(refused, Some(PreviewError::OverBudget)),
            "{refused:?}"
        );
    }

    #[test]
    fn raw_preview_reserves_the_decode_share_the_open_holds() {
        let source = saturated_patch_dng();
        let budget = HostBudget::explicit(8 * 1024 * 1024);
        let held = budget.bytes()
            - focusforge_core::io::open_frame_set(&[source.path().to_path_buf()], budget)
                .unwrap()
                .scheduler_budget
                .bytes();
        assert!(
            held > budget.bytes() / 4,
            "one frame's decode takes more than a quarter of the budget"
        );
        let (_, reservation) =
            super::render_with_max_step(source.path(), budget, &AtomicBool::new(false), 1)
                .expect("the full read fits the budget");
        assert_eq!(reservation.decoder_cache, held);
        assert!(reservation.total <= budget.bytes());
    }

    fn one_pixel() -> PreviewPixels {
        PreviewPixels {
            width: 1,
            height: 1,
            rgba: vec![0, 0, 0, 255],
        }
    }

    /// Drains until `count` outcomes arrived or ten seconds passed.
    fn collect_outcomes(worker: &PreviewWorker, count: usize) -> Vec<PreviewOutcome> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut outcomes = Vec::new();
        while outcomes.len() < count && std::time::Instant::now() < deadline {
            outcomes.extend(worker.drain());
            std::thread::yield_now();
        }
        outcomes
    }

    /// Longest a test waits on a channel or a worker condition before failing.
    const WAIT_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

    /// Spins until `done` holds for the worker's metrics; panics naming `what`
    /// after [`WAIT_BOUND`].
    fn wait_until(
        worker: &PreviewWorker,
        what: &str,
        done: impl Fn(&super::PreviewMetrics) -> bool,
    ) {
        let deadline = std::time::Instant::now() + WAIT_BOUND;
        while !done(&worker.metrics()) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out after {WAIT_BOUND:?} waiting for {what}"
            );
            std::thread::yield_now();
        }
    }

    fn wait_until_idle(worker: &PreviewWorker) {
        wait_until(worker, "the worker to go idle", |metrics| {
            metrics.active_workers == 0
        });
    }

    #[test]
    fn a_held_worker_starts_no_render_before_the_deadline_and_then_starts_it_unprompted() {
        let (started_tx, started_rx) = mpsc::channel();
        let worker = PreviewWorker::new_with_renderer(Arc::new(move |_, _, _| {
            started_tx
                .send(std::time::Instant::now())
                .expect("the test waits for renderer entry");
            Ok((one_pixel(), reservation()))
        }));
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
        worker.hold_until(deadline);
        worker.set_visible(vec![request("held")], HostBudget::explicit(1024));

        let started = started_rx
            .recv_timeout(WAIT_BOUND)
            .expect("the render starts once the interval has passed");
        assert!(started >= deadline, "no render starts inside the interval");
        assert_eq!(collect_outcomes(&worker, 1).len(), 1);

        let later = std::time::Instant::now() + std::time::Duration::from_millis(300);
        worker.hold_until(later);
        worker.hold_until(std::time::Instant::now());
        worker.set_visible(vec![request("a")], HostBudget::explicit(1024));
        let again = started_rx.recv_timeout(WAIT_BOUND).expect("a starts");
        assert!(again >= later, "an earlier deadline does not shorten it");
    }

    #[test]
    fn one_request_renders_visible_rows_first() {
        let rendered = Arc::new(std::sync::Mutex::new(Vec::new()));
        let worker = PreviewWorker::new_with_renderer(Arc::new({
            let rendered = Arc::clone(&rendered);
            move |path, _, _| {
                rendered.lock().unwrap().push(path.clone());
                Ok((one_pixel(), reservation()))
            }
        }));
        let names = [
            "visible-0",
            "visible-1",
            "prefetch-0",
            "prefetch-1",
            "prefetch-2",
        ];
        worker.set_visible(
            names.iter().map(|name| request(name)).collect(),
            HostBudget::explicit(1024),
        );

        let outcomes = collect_outcomes(&worker, names.len());
        assert_eq!(
            outcomes
                .iter()
                .map(|outcome| outcome.request.clone())
                .collect::<Vec<_>>(),
            names.iter().map(|name| request(name)).collect::<Vec<_>>(),
            "one set_visible yields every request, in request order"
        );
        assert_eq!(
            *rendered.lock().unwrap(),
            names.iter().map(|name| frame(name)).collect::<Vec<_>>()
        );
        assert_eq!(worker.metrics().peak_workers, 1);
        assert!(worker.metrics().peak_outcome_bytes >= 12);
    }

    #[test]
    fn visible_requests_render_concurrently_in_order_within_the_bound() {
        use std::sync::atomic::AtomicUsize;

        for workers in [1, 2] {
            for count in [1, 3] {
                let started = Arc::new(std::sync::Mutex::new(Vec::new()));
                let live = Arc::new(AtomicUsize::new(0));
                let worker = PreviewWorker::new_with_workers(
                    Arc::new({
                        let (started, live) = (Arc::clone(&started), Arc::clone(&live));
                        move |path, _, _| {
                            started.lock().unwrap().push(path.clone());
                            live.fetch_add(1, Ordering::AcqRel);
                            // Each render holds its worker until the bound is
                            // reached or every request has started.
                            let deadline = std::time::Instant::now() + WAIT_BOUND;
                            while live.load(Ordering::Acquire) < workers
                                && started.lock().unwrap().len() < count
                            {
                                assert!(std::time::Instant::now() < deadline, "renders overlap");
                                std::thread::yield_now();
                            }
                            live.fetch_sub(1, Ordering::AcqRel);
                            Ok((one_pixel(), reservation()))
                        }
                    }),
                    workers,
                );
                let names: Vec<String> = (0..count).map(|index| format!("row-{index}")).collect();
                worker.set_visible(
                    names.iter().map(|name| request(name)).collect(),
                    HostBudget::explicit(1024),
                );
                assert_eq!(collect_outcomes(&worker, count).len(), count);
                let mut started = started.lock().unwrap().clone();
                let bound = count.min(workers);
                started[..bound].sort_by_key(|source| source.to_string());
                assert_eq!(
                    started,
                    names.iter().map(|name| frame(name)).collect::<Vec<_>>(),
                    "{workers} workers, {count} requests: the first {bound} start together, \
                     the rest after them in request order"
                );
                assert_eq!(worker.metrics().peak_workers, bound as u64);
            }
        }
    }

    #[test]
    fn a_render_waits_for_budget_held_by_running_renders() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let (attempt_tx, attempt_rx) = mpsc::channel();
        let a_done = Arc::new(AtomicBool::new(false));
        let worker = PreviewWorker::new_with_workers(
            Arc::new({
                let a_done = Arc::clone(&a_done);
                move |path, budget: HostBudget, _| {
                    let needs = if *path == frame("a") { 30 } else { 60 };
                    if *path == frame("a") {
                        release_rx.lock().unwrap().recv_timeout(WAIT_BOUND).unwrap();
                        a_done.store(true, Ordering::Release);
                    } else {
                        attempt_tx
                            .send((budget.bytes(), a_done.load(Ordering::Acquire)))
                            .unwrap();
                    }
                    if needs > budget.bytes() {
                        return Err(PreviewError::OverBudget);
                    }
                    Ok((
                        one_pixel(),
                        PreviewReservation {
                            total: needs,
                            ..reservation()
                        },
                    ))
                }
            }),
            2,
        );
        worker.set_visible(["a", "b"].map(request).to_vec(), HostBudget::explicit(100));

        let (first_budget, a_finished) = attempt_rx.recv_timeout(WAIT_BOUND).unwrap();
        assert_eq!(first_budget, 50, "two renders share the allowance");
        assert!(!a_finished);
        assert!(
            attempt_rx
                .recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "the refused render waits while the other runs"
        );
        release_tx.send(()).unwrap();
        let (second_budget, a_finished) = attempt_rx.recv_timeout(WAIT_BOUND).unwrap();
        assert!(
            a_finished,
            "the waiting render starts once the other finishes"
        );
        assert_eq!(second_budget, 100 - 30, "the parked outcome still counts");

        let outcomes = collect_outcomes(&worker, 2);
        assert!(outcomes.iter().all(|outcome| outcome.result.is_ok()));
        assert!(worker.metrics().peak_outcome_bytes <= 100);
    }

    /// Refuses a grant below 60 bytes, as a RAW open refuses one below its
    /// frame's decode reservation, and reports 50 bytes for each render. Sends
    /// every attempt's source and grant.
    fn refusing_below_60(
        attempts: mpsc::Sender<(PreviewSource, u64)>,
    ) -> Arc<super::PreviewRenderer> {
        Arc::new(move |source, budget: HostBudget, _| {
            let _ = attempts.send((source.clone(), budget.bytes()));
            if budget.bytes() < 60 {
                return Err(PreviewError::OverBudget);
            }
            Ok((
                one_pixel(),
                PreviewReservation {
                    total: 50,
                    ..reservation()
                },
            ))
        })
    }

    #[test]
    fn split_grant_refusals_render_once_the_whole_budget_is_free() {
        let (attempts, _seen) = mpsc::channel();
        let worker = PreviewWorker::new_with_workers(refusing_below_60(attempts), 2);
        let names = ["a", "b", "c", "d"];
        worker.set_visible(names.map(request).to_vec(), HostBudget::explicit(100));
        // Drained a poll at a time, as the UI does, never in a spin.
        let deadline = std::time::Instant::now() + WAIT_BOUND;
        let mut outcomes = Vec::new();
        while outcomes.len() < names.len() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            outcomes.extend(worker.drain());
        }
        assert_eq!(outcomes.len(), names.len(), "every request settles");
        for outcome in &outcomes {
            assert!(
                outcome.result.is_ok(),
                "{}: {:?}",
                outcome.request.source,
                outcome.result.as_ref().err()
            );
        }
    }

    #[test]
    fn parked_outcomes_hold_back_a_refused_retry_until_taken() {
        let (attempts, seen) = mpsc::channel();
        let worker = PreviewWorker::new_with_workers(refusing_below_60(attempts), 2);
        worker.set_visible(["a", "b"].map(request).to_vec(), HostBudget::explicit(100));
        // Both 50-byte shares are refused; one source then renders alone and
        // parks 50 bytes, and the other is refused on the 50 left.
        let rendered = loop {
            let (source, grant) = seen.recv_timeout(WAIT_BOUND).unwrap();
            if grant >= 60 {
                break source;
            }
        };
        let other = if rendered == frame("a") {
            frame("b")
        } else {
            frame("a")
        };
        while seen.recv_timeout(WAIT_BOUND).unwrap() != (other.clone(), 50) {}
        assert!(
            seen.recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "the refused source waits while 50 bytes are parked"
        );
        let parked: Vec<_> = worker
            .drain()
            .into_iter()
            .map(|outcome| (outcome.request.source, outcome.result.is_ok()))
            .collect();
        assert_eq!(
            parked,
            vec![(rendered, true)],
            "a refusal on less than the whole budget is not final"
        );
        assert_eq!(
            seen.recv_timeout(WAIT_BOUND).unwrap(),
            (other, 100),
            "taking the parked outcome frees the whole budget"
        );
        let last = collect_outcomes(&worker, 1);
        assert!(last.len() == 1 && last[0].result.is_ok());
    }

    #[test]
    fn concurrent_renders_match_the_single_render_bytes() {
        let tiff =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-64/frames/00.tif");
        let raw = saturated_patch_dng();
        let budget = HostBudget::explicit(64 * 1024 * 1024);
        // Neither render starts before both are claimed, however fast one is.
        let entered = std::sync::atomic::AtomicUsize::new(0);
        let worker = PreviewWorker::new_with_workers(
            Arc::new(move |source, budget, cancelled| {
                entered.fetch_add(1, Ordering::AcqRel);
                let deadline = std::time::Instant::now() + WAIT_BOUND;
                while entered.load(Ordering::Acquire) < 2 {
                    assert!(std::time::Instant::now() < deadline, "renders overlap");
                    std::thread::yield_now();
                }
                super::render_source(source, budget, cancelled)
            }),
            2,
        );
        let sources = [tiff, raw.path().to_path_buf()];
        worker.set_visible(
            sources
                .iter()
                .map(|path| PreviewRequest {
                    tab_id: 1,
                    source: PreviewSource::Frame(path.clone()),
                })
                .collect(),
            budget,
        );
        let outcomes = collect_outcomes(&worker, sources.len());
        for path in &sources {
            let alone = super::render(path, budget).expect("the source renders").0;
            let outcome = outcomes
                .iter()
                .find(|outcome| outcome.request.source == PreviewSource::Frame(path.clone()))
                .expect("every source has an outcome");
            let concurrent = outcome.result.as_ref().expect("the source renders");
            assert_eq!(concurrent.rgba, alone.rgba, "{}", path.display());
        }
        assert_eq!(worker.metrics().peak_workers, 2);
    }

    #[test]
    fn parked_outcomes_wake_once_per_drain() {
        let wakes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let worker =
            PreviewWorker::new_with_renderer(Arc::new(|_, _, _| Ok((one_pixel(), reservation()))));
        worker.set_wake(Arc::new({
            let wakes = Arc::clone(&wakes);
            move || {
                wakes.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            }
        }));
        let parked = |count: usize| {
            let deadline = std::time::Instant::now() + WAIT_BOUND;
            while worker.outcome.lock().unwrap().len() < count {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{count} outcomes park"
                );
                std::thread::yield_now();
            }
        };

        worker.set_visible(["a", "b"].map(request).to_vec(), HostBudget::explicit(1024));
        parked(2);
        assert_eq!(
            wakes.load(std::sync::atomic::Ordering::Acquire),
            1,
            "two parks, one wake"
        );
        assert_eq!(worker.drain().len(), 2);

        worker.set_visible(["c"].map(request).to_vec(), HostBudget::explicit(1024));
        parked(1);
        let deadline = std::time::Instant::now() + WAIT_BOUND;
        while wakes.load(std::sync::atomic::Ordering::Acquire) < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "a park after a drain wakes again"
            );
            std::thread::yield_now();
        }
        assert_eq!(wakes.load(std::sync::atomic::Ordering::Acquire), 2);
    }

    #[test]
    fn batch_isolates_failed_rows_and_stops_on_replace() {
        let (slow_started_tx, slow_started_rx) = mpsc::channel();
        let (slow_release_tx, slow_release_rx) = mpsc::channel();
        let slow_release_rx = Arc::new(std::sync::Mutex::new(slow_release_rx));
        let worker = PreviewWorker::new_with_renderer(Arc::new(move |path, _, _| {
            if *path == frame("bad") {
                return Err(PreviewError::Read("unreadable".to_string()));
            }
            if *path == frame("slow") {
                slow_started_tx
                    .send(())
                    .expect("test waits for the slow row");
                slow_release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(WAIT_BOUND)
                    .expect("test releases the slow row");
            }
            Ok((one_pixel(), reservation()))
        }));

        worker.set_visible(
            ["first", "bad", "third", "fourth"].map(request).to_vec(),
            HostBudget::explicit(1024),
        );
        let outcomes = collect_outcomes(&worker, 4);
        assert_eq!(outcomes.len(), 4, "a failed row does not end the batch");
        assert!(matches!(outcomes[1].result, Err(PreviewError::Read(_))));
        assert!(outcomes[1].reservation.is_none());
        for index in [0, 2, 3] {
            assert!(outcomes[index].result.is_ok());
        }

        worker.set_visible(
            ["parked", "slow", "stale-a", "stale-b"]
                .map(request)
                .to_vec(),
            HostBudget::explicit(1024),
        );
        slow_started_rx
            .recv_timeout(WAIT_BOUND)
            .expect("the second row is rendering");
        wait_until(&worker, "the second row to park an outcome", |metrics| {
            metrics.outcome_bytes != 0
        });
        worker.set_visible(
            ["fresh-a", "fresh-b"].map(request).to_vec(),
            HostBudget::explicit(1024),
        );
        assert_eq!(
            worker.metrics().outcome_bytes,
            0,
            "the old set's parked row is dropped by the replacement"
        );
        slow_release_tx.send(()).expect("release the slow row");

        let outcomes = collect_outcomes(&worker, 2);
        wait_until_idle(&worker);
        let mut requests: Vec<_> = outcomes
            .iter()
            .map(|outcome| outcome.request.clone())
            .collect();
        requests.extend(worker.drain().into_iter().map(|outcome| outcome.request));
        assert_eq!(requests, ["fresh-a", "fresh-b"].map(request).to_vec());
    }

    #[test]
    fn quiesce_waits_for_an_already_claimed_render_without_leaving_active_stuck() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
        let worker = PreviewWorker::new_with_renderer(Arc::new(move |_, _, cancelled| {
            started_tx
                .send(())
                .expect("the test waits for renderer entry");
            release_rx
                .lock()
                .expect("renderer release lock")
                .recv_timeout(WAIT_BOUND)
                .expect("the test releases renderer");
            if cancelled.load(Ordering::Acquire) {
                return Err(PreviewError::Cancelled);
            }
            Ok((
                PreviewPixels {
                    width: 1,
                    height: 1,
                    rgba: vec![0, 0, 0, 255],
                },
                reservation(),
            ))
        }));
        worker.set_visible(vec![request("claimed")], HostBudget::explicit(1024));
        started_rx
            .recv_timeout(WAIT_BOUND)
            .expect("render was claimed before quiesce");
        assert_eq!(worker.metrics().active_workers, 1);
        assert_eq!(worker.metrics().peak_workers, 1);

        let barrier = worker.quiesce();
        let (released_tx, released_rx) = mpsc::channel();
        std::thread::spawn(move || {
            barrier.wait();
            released_tx
                .send(())
                .expect("quiesce completion reaches test");
        });
        assert!(
            released_rx.try_recv().is_err(),
            "render remains active until it observes cancellation"
        );
        release_tx.send(()).expect("renderer release sends");
        released_rx
            .recv_timeout(WAIT_BOUND)
            .expect("quiesce completes after renderer releases");
        assert_eq!(worker.metrics().outcome_bytes, 0);
    }

    #[test]
    fn replacing_a_visible_set_drops_the_parked_result_before_new_decode() {
        let (first_published_tx, first_published_rx) = mpsc::channel();
        let (second_started_tx, second_started_rx) = mpsc::channel();
        let (second_release_tx, second_release_rx) = mpsc::channel();
        let second_release_rx = Arc::new(std::sync::Mutex::new(second_release_rx));
        let worker = PreviewWorker::new_with_renderer(Arc::new(move |path, _, _| {
            if *path == frame("first") {
                first_published_tx.send(()).expect("first renderer entered");
            } else {
                second_started_tx.send(()).expect("second renderer entered");
                second_release_rx
                    .lock()
                    .expect("second renderer release lock")
                    .recv_timeout(WAIT_BOUND)
                    .expect("test releases second renderer");
            }
            Ok((
                PreviewPixels {
                    width: 1,
                    height: 1,
                    rgba: vec![0, 0, 0, 255],
                },
                reservation(),
            ))
        }));
        worker.set_visible(vec![request("first")], HostBudget::explicit(1024));
        first_published_rx
            .recv_timeout(WAIT_BOUND)
            .expect("first render completes");
        wait_until(&worker, "the first render to park its outcome", |metrics| {
            metrics.outcome_bytes != 0
        });

        worker.set_visible(vec![request("second")], HostBudget::explicit(1024));
        second_started_rx
            .recv_timeout(WAIT_BOUND)
            .expect("second decode starts only after replacement");
        assert_eq!(
            worker.metrics().outcome_bytes,
            0,
            "the parked first result was dropped before second admission"
        );
        second_release_tx.send(()).expect("release second renderer");
        wait_until(
            &worker,
            "the second render to park its outcome",
            |metrics| metrics.outcome_bytes != 0,
        );
        let outcomes = worker.drain();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].request, request("second"));
    }

    #[test]
    fn dropping_a_worker_with_a_parked_outcome_releases_its_thread() {
        let (rendered_tx, rendered_rx) = mpsc::channel();
        let (exited_tx, exited_rx) = mpsc::channel();
        let worker = PreviewWorker::new_with_exit_probe(
            Arc::new(move |_, _, _| {
                rendered_tx.send(()).expect("renderer finishes before drop");
                Ok((
                    PreviewPixels {
                        width: 1,
                        height: 1,
                        rgba: vec![0, 0, 0, 255],
                    },
                    reservation(),
                ))
            }),
            Arc::new(move || exited_tx.send(()).expect("worker exit reaches test")),
        );
        worker.set_visible(vec![request("parked")], HostBudget::explicit(1024));
        rendered_rx
            .recv_timeout(WAIT_BOUND)
            .expect("renderer completed");
        wait_until(&worker, "the rendered outcome to park", |metrics| {
            metrics.outcome_bytes != 0
        });

        drop(worker);

        exited_rx
            .recv_timeout(WAIT_BOUND)
            .expect("drop releases the worker thread");
    }

    #[test]
    fn set_visible_keeps_the_running_render_and_wanted_outcomes() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
        let renders = Arc::new(std::sync::Mutex::new(Vec::new()));
        let worker = PreviewWorker::new_with_renderer(Arc::new({
            let renders = Arc::clone(&renders);
            move |source, _, cancelled| {
                renders.lock().unwrap().push(source.clone());
                if source.to_string().starts_with("slow") {
                    started_tx
                        .send(source.clone())
                        .expect("the test waits for the slow row");
                    release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(WAIT_BOUND)
                        .expect("the test releases the slow row");
                }
                if cancelled.load(Ordering::Acquire) {
                    return Err(PreviewError::Cancelled);
                }
                Ok((one_pixel(), reservation()))
            }
        }));
        let budget = HostBudget::explicit(1024);

        worker.set_visible(["parked", "slow", "dropped"].map(request).to_vec(), budget);
        assert_eq!(started_rx.recv_timeout(WAIT_BOUND).unwrap(), frame("slow"));
        wait_until(&worker, "the first row to park", |metrics| {
            metrics.outcome_bytes != 0
        });
        worker.set_visible(["new", "slow", "parked"].map(request).to_vec(), budget);
        release_tx.send(()).expect("release the slow row");
        let mut outcomes = collect_outcomes(&worker, 3);
        wait_until_idle(&worker);
        outcomes.extend(worker.drain());
        assert_eq!(
            outcomes
                .iter()
                .map(|outcome| outcome.request.clone())
                .collect::<Vec<_>>(),
            ["parked", "slow", "new"].map(request).to_vec(),
            "the parked outcome and the running render stay, the new row queues behind"
        );
        assert!(outcomes.iter().all(|outcome| outcome.result.is_ok()));
        assert_eq!(
            *renders.lock().unwrap(),
            ["parked", "slow", "new"].map(frame).to_vec(),
            "nothing renders twice and the row the new list left out never renders"
        );
        assert_eq!(worker.metrics().outcomes_dropped, 0);

        worker.set_visible(vec![request("slow-gone")], budget);
        assert_eq!(
            started_rx.recv_timeout(WAIT_BOUND).unwrap(),
            frame("slow-gone")
        );
        worker.set_visible(vec![request("after")], budget);
        release_tx.send(()).expect("release the dropped row");
        let mut outcomes = collect_outcomes(&worker, 1);
        wait_until_idle(&worker);
        outcomes.extend(worker.drain());
        assert_eq!(
            outcomes
                .iter()
                .map(|outcome| outcome.request.clone())
                .collect::<Vec<_>>(),
            vec![request("after")],
            "a list without the running request cancels it"
        );
        let metrics = worker.metrics();
        assert_eq!(
            (metrics.renders_started, metrics.renders_finished),
            (5, 4),
            "the cancelled render returned no pixels"
        );
    }
}
