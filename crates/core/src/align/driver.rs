// SPDX-License-Identifier: GPL-3.0-only

//! [`align_stack`]: the whole-stack driver an [`AlignAlgorithm`] cannot be,
//! because its per-frame trait carries no state between calls. A **free
//! function**, never a trait method -- adding it to the trait would grow the
//! trait one method per driver concern.
//!
//! # Reference policy
//!
//! `reference-policy` (`anchor` or `chain`) and `reference-frame` (`first`,
//! `middle` or `last`) are read out of the resolved `cfg` as well-known
//! keys with a default when absent, so an algorithm that declares neither
//! still runs, anchored on the middle frame. `Middle` resolves to
//! `(frame_count - 1) / 2`.
//!
//! **Anchor** builds one [`AlignContext`] against the reference, calling `align_frame` for every
//! other frame across a driver-owned rayon pool sized from [`AlignDriverOptions::budget`],
//! built and dropped here so it never overlaps the tile scheduler's pool. **Chain** walks outward
//! both ways, building an `AlignContext` per hop against the hop's raw neighbour and composing
//! `T_i = T_hop.compose(&T_previous)` -- hop **after** prefix, since [`Transform::compose`] applies
//! its right operand first. A hop's solve needs only its neighbour's pixels, so the hops are solved
//! in parallel on the same kind of pool, within the budget-derived worker count, and composed
//! serially in hop order on the calling thread.
//!
//! ## Prepared state lives for one run
//!
//! `align_stack_with` calls [`AlignAlgorithm::prepare_run`] once per run, in either arm; the result
//! lives in **this function's own stack frame** as an `Arc`, never as state on the `&'static`
//! algorithm, so overlapping runs hold separate `Arc`s. It reaches every `align_frame` call through
//! [`AlignContext::prepared`], by `&`. In the anchor arm it is the already-finished, never-mutated
//! reference every worker shares. In the chain arm the reference changes every hop, so what it
//! holds is a frame store: each frame's pyramid and level-0 window are built once, by the first
//! hop to need them, shared by the two hops that touch the frame and released after the last of
//! them finishes.
//!
//! # Failure policy
//!
//! A frame whose outcome is [`AlignStatus::Diverged`] is a failure. **Both**
//! [`FailurePolicy`] branches produce the same complete report -- only the
//! caller's exit policy differs. Under [`FailurePolicy::Strict`] a failed
//! frame keeps the best-ρ transform the solver returned; under
//! [`FailurePolicy::IdentityFallback`] that frame's transform is replaced
//! by [`Transform::identity`] and `fallback` is set. In chain mode an
//! identity fallback substitutes identity for **that hop only** before
//! composing onto the prefix, rather than inheriting the neighbour's
//! transform outright.
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::algorithm::{
    AlgorithmError, AlignAlgorithm, AlignContext, AlignOutcome, AlignStatus, TileReader,
};
use crate::align::ecc_algorithm::{
    level0_cache_bytes, retained_template_bytes, seed_scratch_bytes, solve_scratch_bytes,
};
use crate::align::{Transform, TransformSlots};
use crate::display::preview::AlignedFrameSink;
use crate::gpu::{AlignBackend, EccMomentSession, EccSessionRequest};
use crate::job::{ControlState, JobControl};
use crate::params::{ParamValue, ParamValues, StackContext};
use crate::tile::control::ADMISSION_RECHECK;
use crate::tile::plan::DEFAULT_TILE_SIZE;
use crate::tile::{HostBudget, TileControl};
use crate::timing::{TimingCounter, measurement_scope, observe_timing_max, record_timing};

/// Whether every frame registers against one anchor frame, or chains
/// hop-by-hop through its neighbours toward the reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReferencePolicy {
    Anchor,
    Chain,
}

/// Which frame [`align_stack`] treats as the reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReferenceFrame {
    First,
    Middle,
    Last,
}

/// What [`align_stack`] does with a frame whose outcome is
/// [`AlignStatus::Diverged`]. See the module docs' "Failure policy".
///
/// Serialized as `"strict"` / `"identity-fallback"`; part of the
/// alignment cache key [`crate::job::record::AlignIdentity`] carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailurePolicy {
    Strict,
    IdentityFallback,
}

/// One frame's place in a [`StackAlignment`].
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FrameAlignment {
    pub frame: usize,
    pub transform: Transform,
    /// `#[serde(flatten)]`ed: [`AlignStatus`] is itself adjacently tagged
    /// (`{"status":..,"reason":..}`), and flattening it here is what makes
    /// `status`/`reason` siblings of `frame`/`transform`/... on this
    /// struct, rather than a nested `"status": {"status":..}` object one
    /// level down.
    #[serde(flatten)]
    pub status: AlignStatus,
    pub iterations: u32,
    pub residual: f64,
    /// `true` when [`FailurePolicy::IdentityFallback`] substituted identity
    /// for this frame's own (diverged) hop.
    pub fallback: bool,
}

/// The result of one [`align_stack`] run: every frame's outcome, plus which
/// frame was the reference and under which policy.
///
/// Serializable so a resumed run can reuse a recorded alignment instead of
/// calling [`align_stack`] again. `PartialEq` is additive, for the
/// round-trip test comparing a deserialized value against the one that
/// produced it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StackAlignment {
    pub reference: usize,
    pub policy: ReferencePolicy,
    /// One entry per frame, index == frame index.
    pub frames: Vec<FrameAlignment>,
}

impl StackAlignment {
    /// How many frames diverged.
    pub fn failure_count(&self) -> usize {
        self.failed().count()
    }

    /// Every frame whose status is [`AlignStatus::Diverged`].
    pub fn failed(&self) -> impl Iterator<Item = &FrameAlignment> {
        self.frames
            .iter()
            .filter(|f| matches!(f.status, AlignStatus::Diverged(_)))
    }
}

/// The library default alignment budget: 2 GiB, used by
/// [`AlignDriverOptions::default`]. The pipeline and the CLI pass the host
/// budget they resolved instead.
pub const DEFAULT_ALIGN_MAX_BYTES_IN_FLIGHT: usize = 2 * (1 << 30);

/// The alignment driver's own options -- the model is
/// `crate::tile::TileSchedulerOptions`, minus its `scratch_base`. Unlike that
/// type it carries a `Default`: an explicit
/// [`DEFAULT_ALIGN_MAX_BYTES_IN_FLIGHT`] budget and no control hooks.
pub struct AlignDriverOptions<'a> {
    /// The host memory this driver may account: for an anchor run the shared
    /// reference data once plus [`bytes_per_registration`] per worker, for a
    /// chain run one frame build plus [`bytes_per_chain_hop`] per worker. A
    /// host-derived budget below one registration (anchor) or one frame build
    /// and hop (chain) refuses the run ([`AlgorithmError::HostMemoryTooSmall`]); any other
    /// budget floors to one worker.
    pub budget: HostBudget,
    /// Bumped once per frame whose registration has completed, reference
    /// frame included, in completion order -- `None` when the caller has
    /// nowhere to report it.
    pub frames_done: Option<Arc<AtomicUsize>>,
    /// The run's control, read at the top of every frame's registration:
    /// once it reads `CancelRequested`, no further registration starts, the
    /// ones in flight finish, and the run returns
    /// [`AlgorithmError::Cancelled`]. Once it reads `PauseRequested` **and**
    /// [`Self::on_pause`] is set, the same boundary calls the hook and
    /// re-checks after it returns, holding again while the state is still
    /// `PauseRequested`. With no hook a pause is not honoured at all: the
    /// run registers straight through it. The control is also read once after
    /// the last registration returns, before the driver returns, so a pause
    /// or cancel raised in the last registration is not missed.
    pub control: Option<Arc<JobControl>>,
    /// Called once per pause, at the same frame boundary as `control` and
    /// at the final read after the last registration, **on the thread that
    /// called [`align_stack_with`]** -- never from a pool worker.
    pub on_pause: Option<&'a (dyn Fn(&JobControl) + Sync)>,
    /// An accelerator the registration may offer its large solves to; `None`
    /// solves everything on the CPU.
    pub align_backend: Option<&'a dyn AlignBackend>,
    /// Receives each non-reference frame's final transform as its
    /// registration completes; `None` records nothing.
    pub preview: Option<&'a AlignedFrameSink>,
    /// Receives every frame's final transform as it exists, the reference's
    /// identity included, so a reader can use a frame before the run ends.
    /// Invalidated before the CPU rerun that follows a lost accelerator.
    pub publish: Option<&'a TransformSlots>,
}

impl Default for AlignDriverOptions<'_> {
    fn default() -> Self {
        AlignDriverOptions {
            budget: HostBudget::explicit(DEFAULT_ALIGN_MAX_BYTES_IN_FLIGHT as u64),
            frames_done: None,
            control: None,
            on_pause: None,
            align_backend: None,
            preview: None,
            publish: None,
        }
    }
}

/// The bytes an anchor run holds live once, however many workers there are:
/// the reference's coarse pyramid, the reference templates the solver retains
/// for every level, the off-centre patch templates and the reference's feature
/// set, detected at most once per run.
///
/// ```text
/// plane                   = width * height * 4   // f32 luma
/// coarse                  = plane / 3            // levels 1..N, ratio 1/4 each
/// bytes_shared_reference  = coarse + retained_template_bytes(width, height)
/// ```
///
/// The `1/3` is the infinite geometric sum `1/4 + 1/16 + ...`, so the
/// pyramid figure is an upper bound independent of pyramid depth; level 0 is
/// never resident. At 8192x5464x3 the coarse pyramid is ~59.7 MB, the level
/// templates ~161.4 MB, the patch templates ~33.0 MB and the feature set
/// 0.14 MB, ~254.3 MB together; at the 512x512x3 fixture ~15.3 MB. The
/// templates are priced in rotation-scale mode; a translation run retains
/// less.
pub fn bytes_shared_reference(stack: StackContext) -> u64 {
    let plane = stack.width as u64 * stack.height as u64 * 4;
    plane / 3 + retained_template_bytes(stack.width, stack.height)
}

/// The bytes one anchor-mode registration holds live **on top of** the
/// shared term ([`bytes_shared_reference`]) -- the sibling of
/// the scheduler's per-tile accounting, `pub` because the memory test sizes
/// its budgets from it.
///
/// ```text
/// plane      = width * height * 4                      // f32 luma
/// coarse     = plane / 3                               // the frame's own levels 1..N
/// rows       = band_rows + 5                           // priced rows of the streamed build (an over-bound)
/// stream     = width * rows * (2 * spp + 7)            // u16 rows, f32 luma and reduced rows
/// solve      = solve_scratch_bytes(width, height, spp) // per-solve vectors and windows
/// seed       = seed_scratch_bytes(width, height, spp)  // detector scale space, frame features
/// bytes_per_registration = coarse + max(stream, solve, seed)
/// ```
///
/// `band_rows` is `DEFAULT_TILE_SIZE`. The streaming pyramid build holds at
/// most `2 * AlignPyramid::BAND_ROWS + 5` raw rows (plus the reader's `u16`
/// widening scratch for an `f32` read), a ring of reduced rows at half width
/// and one luma row, so the term is an upper bound.
///
/// The streaming buffers are dropped before the solve allocates its own, and
/// the escalation runs after the solve's buffers are gone. At 8192x5464x3 this
/// is ~199.3 MB (coarse 59.7 MB plus the solve's 139.6 MB; the stream term is
/// 55.1 MB, the detector searching level 4, 512x342, 33.8 MB); at the
/// 512x512x3 fixture ~53.4 MB, nearly all of it the detector's scale space on
/// the whole frame.
pub fn bytes_per_registration(stack: StackContext, band_rows: u32) -> u64 {
    let plane = stack.width as u64 * stack.height as u64 * 4;
    let rows = band_rows as u64 + 5;
    let stream = stack.width as u64 * rows * (2 * stack.samples_per_pixel as u64 + 7);
    plane / 3
        + stream
            .max(solve_scratch_bytes(
                stack.width,
                stack.height,
                stack.samples_per_pixel,
            ))
            .max(seed_scratch_bytes(
                stack.width,
                stack.height,
                stack.samples_per_pixel,
            ))
}

/// The bytes one chain hop holds live, reader scratch aside: its neighbour
/// reference ([`bytes_shared_reference`]), its moving registration
/// ([`bytes_per_registration`]) and the two level-0 windows its two frames'
/// shared builds hold. A hop's two frame pyramids are already inside the first
/// two terms.
pub fn bytes_per_chain_hop(stack: StackContext, band_rows: u32) -> u64 {
    bytes_shared_reference(stack)
        + bytes_per_registration(stack, band_rows)
        + 2 * level0_cache_bytes(stack.width, stack.height)
}

/// The bytes one chain run holds live once, whatever the worker count: the
/// reference frame's shared build (coarse pyramid and level-0 window), which
/// both legs' first hops use while a worker's own two builds are in flight.
/// Hops finish in any order, so `2K + 1` builds can be held at once for `K`
/// hops.
pub fn bytes_per_frame_build(stack: StackContext) -> u64 {
    let plane = stack.width as u64 * stack.height as u64 * 4;
    plane / 3 + level0_cache_bytes(stack.width, stack.height)
}

/// The pure arithmetic behind both arms' worker counts: mirrors
/// `crate::tile::scheduler::in_flight_for_budget` clamp for clamp -- floored
/// at 1 (never 0, so a budget smaller than one registration still makes
/// progress), capped at `available_parallelism` -- plus one clamp the
/// scheduler has no equivalent for: capped at `registrations`, the number of
/// non-reference frames there are to register.
///
/// `shared_bytes` (the run's one shared reference data, the pyramid plus the
/// retained templates, [`bytes_shared_reference`]) is subtracted from
/// `budget_bytes` **once**, before dividing by the per-worker
/// `bytes_per_registration` -- `saturating_sub`, so a budget smaller than the
/// shared data floors to one worker instead of underflowing.
fn workers_for_budget(
    shared_bytes: u64,
    bytes_per_registration: u64,
    budget_bytes: u64,
    available_parallelism: usize,
    registrations: usize,
) -> usize {
    let available_parallelism = available_parallelism.max(1);
    let registrations = registrations.max(1);
    let remaining = budget_bytes.saturating_sub(shared_bytes);
    let raw = remaining
        .checked_div(bytes_per_registration)
        .map(|quotient| quotient.max(1))
        .unwrap_or(available_parallelism as u64);
    raw.min(available_parallelism as u64)
        .min(registrations as u64) as usize
}

/// The result of one [`align_stack_with`] run: the [`StackAlignment`] plus how many workers the
/// run was allowed and how many it reached; both are `1` for a run whose budget floors to one
/// worker. Not stored on [`StackAlignment`] itself: a worker count
/// is a property of *this run*, not of the alignment, and `StackAlignment` is round-tripped
/// verbatim by the resume ledger and the stage cache as an exhaustive struct literal -- a cached or
/// resumed alignment would otherwise carry a previous run's worker count as if it were this run's.
#[derive(Debug, Clone)]
pub struct AlignRun {
    pub alignment: StackAlignment,
    pub worker_limit: usize,
    pub peak_workers: usize,
    /// The bytes this run accounted for: for an anchor run the shared reference
    /// data plus `worker_limit` registrations, for a chain run one frame build
    /// ([`bytes_per_frame_build`]) plus `worker_limit` hops
    /// ([`bytes_per_chain_hop`]). An explicit budget below one registration or
    /// hop still runs one worker, so this can exceed the budget.
    pub accounted_bytes: u64,
    /// Whether the accelerator opened at least one session and the result is
    /// its run's, not a CPU rerun's.
    pub backend_used: bool,
    /// Why the whole stage reran on the CPU after the accelerator was lost;
    /// `None` when it did not.
    pub rerun_reason: Option<String>,
}

fn reference_policy_from_cfg(cfg: &ParamValues) -> ReferencePolicy {
    match cfg.get("reference-policy").and_then(ParamValue::as_enum) {
        Some("chain") => ReferencePolicy::Chain,
        _ => ReferencePolicy::Anchor,
    }
}

fn reference_frame_from_cfg(cfg: &ParamValues) -> ReferenceFrame {
    match cfg.get("reference-frame").and_then(ParamValue::as_enum) {
        Some("first") => ReferenceFrame::First,
        Some("last") => ReferenceFrame::Last,
        _ => ReferenceFrame::Middle,
    }
}

/// `First -> 0`, `Last -> frame_count - 1`, `Middle -> (frame_count - 1) /
/// 2` -- the lower middle on an even count, pinned rather than arbitrary
/// (on the eight-frame fixture this selects frame 3, the sharpest frame).
fn reference_index(frame: ReferenceFrame, frame_count: usize) -> usize {
    match frame {
        ReferenceFrame::First => 0,
        ReferenceFrame::Middle => (frame_count - 1) / 2,
        ReferenceFrame::Last => frame_count - 1,
    }
}

/// Bumps `counter`, if there is one -- the one place every registration
/// (anchor, pooled or chain hop) credits [`AlignDriverOptions::frames_done`].
fn credit_frame_done(counter: Option<&AtomicUsize>) {
    if let Some(counter) = counter {
        counter.fetch_add(1, Ordering::SeqCst);
    }
}

/// Tells the preview sink and the transform slots, if any, that `frame`
/// registered with `transform`.
fn record_preview(options: &AlignDriverOptions<'_>, frame: usize, transform: Transform) {
    if let Some(sink) = options.preview {
        sink.complete(frame, transform);
    }
    if let Some(slots) = options.publish {
        slots.publish(frame, transform);
    }
}

/// The frame-boundary check every registration site in every arm makes
/// before it starts: [`AlgorithmError::Cancelled`] once `options.control`
/// reads `CancelRequested`; a hold, calling `options.on_pause` and
/// re-checking, for as long as it reads `PauseRequested` and a hook is set.
/// A `control` with no hook set does not hold -- see
/// [`AlignDriverOptions::on_pause`]. The driver makes the same check once
/// more on the calling thread after the last registration has returned.
fn wait_at_boundary(options: &AlignDriverOptions<'_>) -> Result<(), AlgorithmError> {
    let Some(control) = options.control.as_deref() else {
        return Ok(());
    };
    loop {
        match control.state() {
            ControlState::CancelRequested => return Err(AlgorithmError::Cancelled),
            ControlState::PauseRequested => match options.on_pause {
                Some(hook) => hook(control),
                None => return Ok(()),
            },
            ControlState::Running => return Ok(()),
        }
    }
}

/// Takes one slot of `live` and returns the new count, waiting while the
/// control's admission cap is full. The wait ends early, taking the slot past
/// the cap, once the control is not `Running`, so a pause or cancel is seen
/// without waiting for the cap to lift; the caller releases the slot on those
/// paths.
fn reserve_live(live: &AtomicUsize, control: Option<&JobControl>) -> usize {
    loop {
        let now = live.load(Ordering::SeqCst);
        let cap = control.map_or(usize::MAX, TileControl::admission_cap);
        if now < cap {
            if live
                .compare_exchange(now, now + 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return now + 1;
            }
        } else if control.is_some_and(|c| c.state() != ControlState::Running) {
            return live.fetch_add(1, Ordering::SeqCst) + 1;
        } else {
            std::thread::sleep(ADMISSION_RECHECK);
        }
    }
}

/// The identity [`FrameAlignment`] every reference frame gets, without a
/// solver call.
fn identity_alignment(frame: usize) -> FrameAlignment {
    FrameAlignment {
        frame,
        transform: Transform::identity(),
        status: AlignStatus::Converged,
        iterations: 0,
        residual: 1.0,
        fallback: false,
    }
}

/// Applies [`FailurePolicy`] to one `align_frame` outcome, in the anchor
/// case where the outcome's own transform already is the frame's final
/// transform (no chain composition needed).
fn anchored_alignment(
    frame: usize,
    outcome: crate::algorithm::AlignOutcome,
    failure: FailurePolicy,
) -> FrameAlignment {
    let diverged = matches!(outcome.status, AlignStatus::Diverged(_));
    let fallback = diverged && failure == FailurePolicy::IdentityFallback;
    FrameAlignment {
        frame,
        transform: if fallback {
            Transform::identity()
        } else {
            outcome.transform
        },
        status: outcome.status,
        iterations: outcome.iterations,
        residual: outcome.residual,
        fallback,
    }
}

/// Folds one solved chain hop into `frames[i]`: `failure` is applied to the hop alone, which is
/// then composed onto `prefix` (hop **after** prefix). Reports the preview and the credit. Returns
/// the composed transform, the next hop's prefix.
fn finish_chain_hop(
    frames: &mut [Option<FrameAlignment>],
    i: usize,
    outcome: AlignOutcome,
    prefix: Transform,
    failure: FailurePolicy,
    options: &AlignDriverOptions<'_>,
) -> Transform {
    let mut alignment = anchored_alignment(i, outcome, failure);
    alignment.transform = alignment.transform.compose(&prefix);
    let composed = alignment.transform;
    frames[i] = Some(alignment);
    record_preview(options, i, composed);
    credit_frame_done(options.frames_done.as_deref());
    composed
}

/// Runs one chain leg (either every frame above the reference, ascending,
/// or every frame below it, descending), writing each hop's
/// [`FrameAlignment`] into `frames[i]`.
#[allow(clippy::too_many_arguments)]
fn run_chain_leg(
    algorithm: &dyn AlignAlgorithm,
    stack: StackContext,
    reader: &dyn TileReader,
    cfg: &ParamValues,
    failure: FailurePolicy,
    frames: &mut [Option<FrameAlignment>],
    indices: impl Iterator<Item = usize>,
    reference: usize,
    prepared: Option<&(dyn std::any::Any + Send + Sync)>,
    options: &AlignDriverOptions<'_>,
) -> Result<(), AlgorithmError> {
    let mut previous = reference;
    let mut prefix = Transform::identity();
    for i in indices {
        wait_at_boundary(options)?;
        let ctx = AlignContext::new(stack, previous, reader)
            .with_align_backend(options.align_backend)
            .with_preview(options.preview)
            .with_prepared(prepared);
        let outcome = algorithm.align_frame(&ctx, i, cfg)?;
        prefix = finish_chain_hop(frames, i, outcome, prefix, failure, options);
        previous = i;
    }
    Ok(())
}

/// The driver-owned alignment pool, built per call so it never overlaps the tile scheduler's.
fn build_align_pool(workers: usize) -> Result<rayon::ThreadPool, AlgorithmError> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .thread_name(|i| format!("focusforge-align-{i}"))
        .panic_handler(crate::pool::log_worker_panic)
        .build()
        .map_err(|source| AlgorithmError::Failed {
            algorithm: "align_stack".to_string(),
            detail: format!("alignment thread pool: {source}"),
        })
}

/// Solves every chain hop on a pool of `workers` threads and composes them on the calling thread,
/// one cursor over the visiting list (lower leg descending, then upper leg ascending): a hop is
/// folded once it and every hop before it are solved, so previews, progress credits and the first
/// error arrive in the serial run's order. Returns the peak number of hops in flight.
#[allow(clippy::too_many_arguments)]
fn run_chain_pooled(
    algorithm: &dyn AlignAlgorithm,
    stack: StackContext,
    reader: &dyn TileReader,
    cfg: &ParamValues,
    failure: FailurePolicy,
    frames: &mut [Option<FrameAlignment>],
    reference: usize,
    workers: usize,
    prepared: Option<&(dyn std::any::Any + Send + Sync)>,
    options: &AlignDriverOptions<'_>,
) -> Result<usize, AlgorithmError> {
    // (frame, its raw neighbour, whether it opens a leg), in serial visiting order: the lower leg
    // first, since a fuse reads frame 0 first.
    let visits: Vec<(usize, usize, bool)> = (0..reference)
        .rev()
        .map(|i| (i, i + 1, i + 1 == reference))
        .chain(((reference + 1)..stack.frame_count).map(|i| (i, i - 1, i == reference + 1)))
        .collect();
    let pool = build_align_pool(workers)?;
    let live = AtomicUsize::new(0);
    let peak = AtomicUsize::new(0);
    let parent = tracing::Span::current();

    // One slot per visit; a pause leaves its slots empty for the next round.
    let mut solved: Vec<Option<Result<AlignOutcome, AlgorithmError>>> =
        visits.iter().map(|_| None).collect();
    let mut cursor = 0;
    let mut prefix = Transform::identity();

    let solve = |position: usize| -> Option<Result<AlignOutcome, AlgorithmError>> {
        let (i, neighbour, _) = visits[position];
        let cur = reserve_live(&live, options.control.as_deref());
        match options.control.as_deref().map(JobControl::state) {
            Some(ControlState::CancelRequested) => {
                live.fetch_sub(1, Ordering::SeqCst);
                Some(Err(AlgorithmError::Cancelled))
            }
            Some(ControlState::PauseRequested) if options.on_pause.is_some() => {
                live.fetch_sub(1, Ordering::SeqCst);
                None
            }
            _ => {
                let frame_span = tracing::debug_span!(parent: &parent, "frame", index = i);
                let _frame = frame_span.enter();
                peak.fetch_max(cur, Ordering::SeqCst);
                let _solve = measurement_scope("align_solve");
                let ctx = AlignContext::new(stack, neighbour, reader)
                    .with_align_backend(options.align_backend)
                    .with_preview(options.preview)
                    .with_prepared(prepared);
                let result = algorithm.align_frame(&ctx, i, cfg);
                live.fetch_sub(1, Ordering::SeqCst);
                Some(result)
            }
        }
    };

    let mut pending: Vec<usize> = (0..visits.len()).collect();
    loop {
        let (tx, rx) = std::sync::mpsc::channel();
        pool.in_place_scope_fifo(|scope| {
            for &position in &pending {
                let tx = tx.clone();
                let solve = &solve;
                scope.spawn_fifo(move |_| {
                    let _ = tx.send((position, solve(position)));
                });
            }
            drop(tx);
            // Ends when every task has dropped its sender, a panicking one included.
            while let Ok((position, outcome)) = rx.recv() {
                solved[position] = outcome;
                while let Some(Some(Ok(outcome))) = solved.get(cursor) {
                    let (i, _, opens_leg) = visits[cursor];
                    if opens_leg {
                        prefix = Transform::identity();
                    }
                    prefix = finish_chain_hop(frames, i, *outcome, prefix, failure, options);
                    cursor += 1;
                }
            }
        });

        // A device loss reaches concurrent hops in different shapes; any hop that saw it makes the
        // whole run rerunnable, whichever failed first.
        if let Some(lost) = solved
            .iter()
            .position(|slot| matches!(slot, Some(Err(AlgorithmError::BackendLost { .. }))))
            && let Some(Some(Err(err))) = solved.get_mut(lost).map(Option::take)
        {
            return Err(err);
        }
        // The first slot that is not an `Ok` is where the serial run would stop.
        match solved.get_mut(cursor).map(Option::take) {
            Some(Some(Err(err))) => return Err(err),
            Some(Some(Ok(_))) => unreachable!("every solved hop at the cursor was composed"),
            Some(None) => {}
            None => break,
        }
        pending = (cursor..visits.len())
            .filter(|&position| solved[position].is_none())
            .collect();
        // Every hop above has returned (the scope only comes back once they all have), so the hold
        // runs on the calling thread, never a pool worker.
        wait_at_boundary(options)?;
    }
    Ok(peak.load(Ordering::SeqCst))
}

/// Registers every frame of `stack` against a reference frame, under
/// `algorithm`, `cfg`'s reference policy and `failure`'s failure policy, at
/// [`AlignDriverOptions::default`]'s worker budget. A thin defaulting
/// wrapper over [`align_stack_with`]. See the module docs.
pub fn align_stack(
    algorithm: &dyn AlignAlgorithm,
    stack: StackContext,
    reader: &dyn TileReader,
    cfg: &ParamValues,
    failure: FailurePolicy,
) -> Result<StackAlignment, AlgorithmError> {
    align_stack_with(
        algorithm,
        stack,
        reader,
        cfg,
        failure,
        &AlignDriverOptions::default(),
    )
    .map(|run| run.alignment)
}

/// Registers every frame of `stack` against a reference frame, under
/// `algorithm`, `cfg`'s reference policy and `failure`'s failure policy, with
/// the worker count bounded by `options`. See the module docs.
///
/// Both arms run across a driver-owned rayon pool sized from
/// `options.budget` and [`bytes_per_registration`], built and
/// dropped inside this call -- it never coexists with the tile scheduler's
/// own pool, which (on the `stack` path) is not built until after this call
/// returns. When the budget floors to one worker, this runs a serial loop
/// rather than building a pool at all, which is also what keeps the
/// byte-identity tests' reference side alive.
///
/// Chain mode solves its hops in parallel and composes them serially in hop
/// order, so its output, the first error it reports and the order of its
/// previews and progress credits do not depend on the worker count.
///
/// When `options.align_backend` loses its device or runs out of memory
/// mid-run ([`AlgorithmError::BackendLost`]), every result computed so far is
/// discarded and the whole stage reruns on the CPU, so one alignment never
/// mixes backends; [`AlignRun::rerun_reason`] carries the loss.
pub fn align_stack_with(
    algorithm: &dyn AlignAlgorithm,
    stack: StackContext,
    reader: &dyn TileReader,
    cfg: &ParamValues,
    failure: FailurePolicy,
    options: &AlignDriverOptions<'_>,
) -> Result<AlignRun, AlgorithmError> {
    let Some(backend) = options.align_backend else {
        return align_stack_once(algorithm, stack, reader, cfg, failure, options);
    };
    let counting = CountingBackend {
        inner: backend,
        opened: AtomicUsize::new(0),
    };
    match align_stack_once(
        algorithm,
        stack,
        reader,
        cfg,
        failure,
        &rebound(options, Some(&counting)),
    ) {
        Ok(run) => Ok(AlignRun {
            backend_used: counting.opened.load(Ordering::SeqCst) > 0,
            ..run
        }),
        Err(lost @ AlgorithmError::BackendLost { .. }) => {
            let reason = lost.to_string();
            tracing::warn!(%reason, "rerunning the whole align stage on the CPU");
            if let Some(slots) = options.publish {
                slots.invalidate();
            }
            if let Some(control) = &options.control {
                control.restart_align();
            }
            if let Some(done) = &options.frames_done {
                done.store(0, Ordering::SeqCst);
            }
            align_stack_once(
                algorithm,
                stack,
                reader,
                cfg,
                failure,
                &rebound(options, None),
            )
            .map(|run| AlignRun {
                rerun_reason: Some(reason),
                ..run
            })
        }
        Err(other) => Err(other),
    }
}

/// `options` with its accelerator replaced by `backend`.
fn rebound<'a>(
    options: &AlignDriverOptions<'a>,
    backend: Option<&'a dyn AlignBackend>,
) -> AlignDriverOptions<'a> {
    AlignDriverOptions {
        budget: options.budget,
        frames_done: options.frames_done.clone(),
        control: options.control.clone(),
        on_pause: options.on_pause,
        align_backend: backend,
        preview: options.preview,
        publish: options.publish,
    }
}

/// Delegates to an accelerator and counts the sessions it opens.
struct CountingBackend<'a> {
    inner: &'a dyn AlignBackend,
    opened: AtomicUsize,
}

impl AlignBackend for CountingBackend<'_> {
    fn min_ecc_region_px(&self) -> u64 {
        self.inner.min_ecc_region_px()
    }

    fn open_ecc(
        &self,
        request: &EccSessionRequest<'_>,
    ) -> Result<Option<Box<dyn EccMomentSession>>, AlgorithmError> {
        let session = self.inner.open_ecc(request)?;
        if session.is_some() {
            self.opened.fetch_add(1, Ordering::SeqCst);
        }
        Ok(session)
    }
}

/// The bytes a pass holds live once and the bytes each worker adds: for an
/// anchor run the shared reference data and one registration, for a chain run
/// one frame build and one hop. One worker's total is what a host-derived
/// budget must hold.
fn worker_split(
    policy: ReferencePolicy,
    stack: StackContext,
    reader: &dyn TileReader,
) -> (u64, u64) {
    let scratch = reader.read_scratch_bytes(stack.width, DEFAULT_TILE_SIZE);
    match policy {
        ReferencePolicy::Anchor => (
            bytes_shared_reference(stack),
            bytes_per_registration(stack, DEFAULT_TILE_SIZE) + scratch,
        ),
        ReferencePolicy::Chain => (
            bytes_per_frame_build(stack),
            bytes_per_chain_hop(stack, DEFAULT_TILE_SIZE) + scratch,
        ),
    }
}

/// The host bytes one align worker needs under `cfg`'s policy, the sum the run
/// refuses to start below; `None` when frame 0 is composed last (a chain run
/// from the last frame), where no frame becomes available before the end.
pub fn align_overlap_bytes(
    cfg: &ParamValues,
    stack: StackContext,
    reader: &dyn TileReader,
) -> Option<u64> {
    let policy = reference_policy_from_cfg(cfg);
    if policy == ReferencePolicy::Chain && reference_frame_from_cfg(cfg) == ReferenceFrame::Last {
        return None;
    }
    let (fixed, per_worker) = worker_split(policy, stack, reader);
    Some(fixed + per_worker)
}

/// One pass over the stack with `options.align_backend` as given.
fn align_stack_once(
    algorithm: &dyn AlignAlgorithm,
    stack: StackContext,
    reader: &dyn TileReader,
    cfg: &ParamValues,
    failure: FailurePolicy,
    options: &AlignDriverOptions<'_>,
) -> Result<AlignRun, AlgorithmError> {
    let policy = reference_policy_from_cfg(cfg);
    let reference = reference_index(reference_frame_from_cfg(cfg), stack.frame_count);

    let mut frames: Vec<Option<FrameAlignment>> = vec![None; stack.frame_count];
    let frame_bytes = frames.capacity() * std::mem::size_of::<Option<FrameAlignment>>();
    if frame_bytes != 0 {
        record_timing(TimingCounter::AllocationBytes, frame_bytes as u64);
        record_timing(TimingCounter::AllocationOperations, 1);
    }
    frames[reference] = Some(identity_alignment(reference));
    if let Some(slots) = options.publish {
        slots.publish(reference, Transform::identity());
    }

    let available_parallelism = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let registrations = stack.frame_count.saturating_sub(1);
    let budget_bytes = options.budget.bytes();
    let (worker_limit, peak_workers, accounted_bytes) = match policy {
        ReferencePolicy::Anchor => {
            let (shared_bytes, registration_bytes) = worker_split(policy, stack, reader);
            if options.budget.refuses_below_one_tile()
                && budget_bytes < shared_bytes + registration_bytes
            {
                return Err(AlgorithmError::HostMemoryTooSmall {
                    budget_bytes,
                    required_bytes: shared_bytes + registration_bytes,
                });
            }
            let workers = workers_for_budget(
                shared_bytes,
                registration_bytes,
                budget_bytes,
                available_parallelism,
                registrations,
            );

            // `prepare_run` is called exactly here for an anchor run, so both
            // sub-arms below share the same prepared reference pyramid from
            // this single line. The `Arc` binding lives in this stack frame
            // and drops when this function returns.
            let ctx = AlignContext::new(stack, reference, reader)
                .with_align_backend(options.align_backend)
                .with_preview(options.preview);
            let prepared = {
                let _prepare = measurement_scope("align_prepare");
                algorithm.prepare_run(&ctx, cfg)?
            };
            let ctx = ctx.with_prepared(prepared.as_deref());
            credit_frame_done(options.frames_done.as_deref());

            if workers <= 1 {
                // Single worker: serial loop, no pool built. This is the
                // byte-identity tests' reference side.
                for (i, slot) in frames.iter_mut().enumerate() {
                    if i == reference {
                        continue;
                    }
                    wait_at_boundary(options)?;
                    let _solve = measurement_scope("align_solve");
                    let outcome = algorithm.align_frame(&ctx, i, cfg)?;
                    let alignment = anchored_alignment(i, outcome, failure);
                    record_preview(options, i, alignment.transform);
                    *slot = Some(alignment);
                    credit_frame_done(options.frames_done.as_deref());
                }
                (1, 1, shared_bytes + registration_bytes)
            } else {
                let pool = build_align_pool(workers)?;

                let live = AtomicUsize::new(0);
                let peak = AtomicUsize::new(0);

                // Span context does not cross onto a pool thread by itself:
                // the caller's span is captured here and each frame span is
                // parented to it explicitly, so an event raised while one
                // frame registers still names the run it belongs to.
                let parent = tracing::Span::current();

                // Every non-reference frame, ascending -- what one
                // `pool.install` round below registers. A pause leaves some
                // entries unregistered; they stay `pending` for the next
                // round on the same pool, so no rayon worker ever blocks
                // waiting out a hold.
                let mut pending: Vec<usize> =
                    (0..stack.frame_count).filter(|&i| i != reference).collect();

                loop {
                    // One `Result` per still-pending frame, in `pending`'s own
                    // (ascending) order, so the scan below matches what the
                    // serial loop's `?` would have hit first. Workers claim
                    // frames from an ascending cursor, so claims are in frame
                    // order; the starts that follow can interleave.
                    let next = AtomicUsize::new(0);
                    let claimed = pool.broadcast(|_| {
                        let mut done = Vec::new();
                        loop {
                            let position = next.fetch_add(1, Ordering::SeqCst);
                            let Some(&i) = pending.get(position) else {
                                break;
                            };
                            let cur = reserve_live(&live, options.control.as_deref());
                            let outcome = match options.control.as_deref().map(JobControl::state) {
                                Some(ControlState::CancelRequested) => {
                                    live.fetch_sub(1, Ordering::SeqCst);
                                    Some(Err(AlgorithmError::Cancelled))
                                }
                                Some(ControlState::PauseRequested)
                                    if options.on_pause.is_some() =>
                                {
                                    live.fetch_sub(1, Ordering::SeqCst);
                                    None
                                }
                                _ => {
                                    let frame_span =
                                        tracing::debug_span!(parent: &parent, "frame", index = i);
                                    let _frame = frame_span.enter();
                                    peak.fetch_max(cur, Ordering::SeqCst);
                                    let _solve = measurement_scope("align_solve");
                                    let result = algorithm
                                        .align_frame(&ctx, i, cfg)
                                        .map(|outcome| anchored_alignment(i, outcome, failure));
                                    live.fetch_sub(1, Ordering::SeqCst);
                                    if let Ok(alignment) = &result {
                                        record_preview(options, i, alignment.transform);
                                    }
                                    credit_frame_done(options.frames_done.as_deref());
                                    Some(result)
                                }
                            };
                            done.push((position, outcome));
                        }
                        done
                    });
                    let mut outcomes: Vec<Option<Result<FrameAlignment, AlgorithmError>>> =
                        pending.iter().map(|_| None).collect();
                    for (position, outcome) in claimed.into_iter().flatten() {
                        outcomes[position] = outcome;
                    }

                    // A device loss reaches concurrent workers in different
                    // shapes; any frame that saw it as one makes the whole
                    // batch rerunnable, whichever frame failed first.
                    if let Some(lost) = outcomes.iter().position(|outcome| {
                        matches!(outcome, Some(Err(AlgorithmError::BackendLost { .. })))
                    }) && let Some(Err(err)) = outcomes.swap_remove(lost)
                    {
                        return Err(err);
                    }
                    let mut next_pending = Vec::new();
                    for (&i, outcome) in pending.iter().zip(outcomes) {
                        match outcome {
                            Some(Ok(alignment)) => frames[i] = Some(alignment),
                            Some(Err(err)) => return Err(err),
                            None => next_pending.push(i),
                        }
                    }
                    pending = next_pending;
                    if pending.is_empty() {
                        break;
                    }
                    // Every in-flight registration above has already
                    // returned (`install` only comes back once the whole
                    // batch has), so this holds on the caller's thread,
                    // never a pool worker.
                    wait_at_boundary(options)?;
                }

                (
                    workers,
                    peak.load(Ordering::SeqCst),
                    shared_bytes + workers as u64 * registration_bytes,
                )
            }
        }
        ReferencePolicy::Chain => {
            // Each hop builds its own neighbour reference, so one hop is charged the shared data
            // too, and the frame store holds the reference frame's build on top of the hops'.
            let (frame_bytes, hop_bytes) = worker_split(policy, stack, reader);
            if options.budget.refuses_below_one_tile() && budget_bytes < frame_bytes + hop_bytes {
                return Err(AlgorithmError::HostMemoryTooSmall {
                    budget_bytes,
                    required_bytes: frame_bytes + hop_bytes,
                });
            }
            let workers = workers_for_budget(
                frame_bytes,
                hop_bytes,
                budget_bytes,
                available_parallelism,
                registrations,
            );

            // The frame store `prepare_run` returns lives in this stack frame and is handed to
            // every hop; an algorithm that returns `None` has each hop build both its frames.
            let ctx = AlignContext::new(stack, reference, reader)
                .with_align_backend(options.align_backend)
                .with_preview(options.preview);
            let prepared = {
                let _prepare = measurement_scope("align_prepare");
                algorithm.prepare_run(&ctx, cfg)?
            };
            credit_frame_done(options.frames_done.as_deref());
            if workers <= 1 {
                run_chain_leg(
                    algorithm,
                    stack,
                    reader,
                    cfg,
                    failure,
                    &mut frames,
                    (0..reference).rev(),
                    reference,
                    prepared.as_deref(),
                    options,
                )?;
                run_chain_leg(
                    algorithm,
                    stack,
                    reader,
                    cfg,
                    failure,
                    &mut frames,
                    (reference + 1)..stack.frame_count,
                    reference,
                    prepared.as_deref(),
                    options,
                )?;
                (1, 1, frame_bytes + hop_bytes)
            } else {
                let peak = run_chain_pooled(
                    algorithm,
                    stack,
                    reader,
                    cfg,
                    failure,
                    &mut frames,
                    reference,
                    workers,
                    prepared.as_deref(),
                    options,
                )?;
                (workers, peak, frame_bytes + workers as u64 * hop_bytes)
            }
        }
    };

    // A pause or cancel raised in the last registration is read here, on the
    // calling thread, before the run returns.
    wait_at_boundary(options)?;

    let frames = frames
        .into_iter()
        .enumerate()
        .map(|(i, f)| f.unwrap_or_else(|| panic!("frame {i} was never visited by align_stack")))
        .collect();

    observe_timing_max(TimingCounter::WorkerLimit, worker_limit as u64);
    observe_timing_max(TimingCounter::PeakWorkers, peak_workers as u64);

    Ok(AlignRun {
        alignment: StackAlignment {
            reference,
            policy,
            frames,
        },
        worker_limit,
        peak_workers,
        accounted_bytes,
        backend_used: false,
        rerun_reason: None,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;
    use crate::algorithm::AlignOutcome;
    use crate::align::TransformSlots;
    use crate::params::ParamDesc;
    use crate::tile::Rect;

    struct NullReader;

    impl TileReader for NullReader {
        fn read_plain(
            &self,
            _frame: usize,
            _rect: Rect,
            _out: &mut [u16],
        ) -> Result<(), AlgorithmError> {
            Ok(())
        }
    }

    /// A stub [`AlignAlgorithm`] returning a pre-scripted [`AlignOutcome`]
    /// per queried frame index -- exercises [`align_stack`]'s composition
    /// and failure-policy logic without a real solve.
    struct StubAlign {
        outcomes: HashMap<usize, AlignOutcome>,
    }

    impl AlignAlgorithm for StubAlign {
        fn id(&self) -> &str {
            "stub-align"
        }
        fn display_name(&self) -> &str {
            "Stub Align"
        }
        fn params(&self) -> &[ParamDesc] {
            &[]
        }
        fn align_frame(
            &self,
            _ctx: &AlignContext<'_>,
            frame: usize,
            _cfg: &ParamValues,
        ) -> Result<AlignOutcome, AlgorithmError> {
            Ok(*self
                .outcomes
                .get(&frame)
                .unwrap_or_else(|| panic!("test did not script frame {frame}")))
        }
    }

    fn converged(transform: Transform) -> AlignOutcome {
        AlignOutcome {
            transform,
            status: AlignStatus::Converged,
            iterations: 3,
            residual: 0.95,
        }
    }

    fn diverged(transform: Transform) -> AlignOutcome {
        AlignOutcome {
            transform,
            status: AlignStatus::Diverged(crate::align::DivergenceReason::TooFewValidSamples),
            iterations: 5,
            residual: 0.1,
        }
    }

    fn cfg_with(policy: &str, frame: &str) -> ParamValues {
        let mut cfg = ParamValues::new();
        cfg.insert(
            "reference-policy".to_string(),
            ParamValue::Enum(policy.to_string()),
        );
        cfg.insert(
            "reference-frame".to_string(),
            ParamValue::Enum(frame.to_string()),
        );
        cfg
    }

    #[test]
    fn reference_index_for_each_policy() {
        assert_eq!(reference_index(ReferenceFrame::First, 7), 0);
        assert_eq!(reference_index(ReferenceFrame::First, 8), 0);
        assert_eq!(reference_index(ReferenceFrame::Last, 7), 6);
        assert_eq!(reference_index(ReferenceFrame::Last, 8), 7);
        // Odd count: exact middle. Even count: the lower middle.
        assert_eq!(reference_index(ReferenceFrame::Middle, 7), 3);
        assert_eq!(reference_index(ReferenceFrame::Middle, 8), 3);
    }

    #[test]
    fn chained_hops_compose_to_the_anchor() {
        // Non-commuting transforms (similarity, not pure translation) --
        // pure translations compose the same regardless of argument order,
        // so they cannot catch a flipped composition.
        let hop1 = Transform::similarity(2.0, 0.3, 1.0, -0.5);
        let hop2 = Transform::translation(0.0, 3.0);
        let hop3 = Transform::similarity(0.9, -0.1, 2.0, 0.0);

        let mut outcomes = HashMap::new();
        outcomes.insert(1, converged(hop1));
        outcomes.insert(2, converged(hop2));
        outcomes.insert(3, converged(hop3));
        let algo = StubAlign { outcomes };
        let reader = NullReader;
        let stack = StackContext::new(4, 8, 8, 1);
        let cfg = cfg_with("chain", "first");

        let result = align_stack(&algo, stack, &reader, &cfg, FailurePolicy::Strict)
            .expect("stub algorithm never errors");

        let expected_1 = hop1;
        let expected_2 = hop2.compose(&expected_1);
        let expected_3 = hop3.compose(&expected_2);

        assert_eq!(result.frames[0].transform, Transform::identity());
        assert_eq!(result.frames[1].transform, expected_1);
        assert_eq!(result.frames[2].transform, expected_2);
        assert_eq!(result.frames[3].transform, expected_3);
    }

    #[test]
    fn failure_policy_strict_keeps_the_best_rho_transform() {
        let bad = Transform::translation(99.0, 99.0);
        let mut outcomes = HashMap::new();
        outcomes.insert(1, diverged(bad));
        outcomes.insert(2, converged(Transform::translation(1.0, 0.0)));
        let algo = StubAlign { outcomes };
        let reader = NullReader;
        let stack = StackContext::new(3, 8, 8, 1);
        let cfg = cfg_with("anchor", "first");

        let result = align_stack(&algo, stack, &reader, &cfg, FailurePolicy::Strict).unwrap();

        assert_eq!(result.failure_count(), 1);
        let failed = result.frames[1];
        assert_eq!(
            failed.transform, bad,
            "strict keeps the solver's own best-ρ transform"
        );
        assert!(!failed.fallback);
    }

    #[test]
    fn failure_policy_identity_fallback_substitutes_identity() {
        let bad = Transform::translation(99.0, 99.0);
        let mut outcomes = HashMap::new();
        outcomes.insert(1, diverged(bad));
        outcomes.insert(2, converged(Transform::translation(1.0, 0.0)));
        let algo = StubAlign { outcomes };
        let reader = NullReader;
        let stack = StackContext::new(3, 8, 8, 1);
        let cfg = cfg_with("anchor", "first");

        let result =
            align_stack(&algo, stack, &reader, &cfg, FailurePolicy::IdentityFallback).unwrap();

        assert_eq!(result.failure_count(), 1);
        let reference = result.frames[0];
        assert_eq!(
            (reference.transform, reference.residual, reference.fallback),
            (Transform::identity(), 1.0, false),
            "the reference is identity with a residual of 1.0"
        );
        assert!(
            !result.frames[2].fallback,
            "a converged frame keeps its fit"
        );
        let failed = result.frames[1];
        assert_eq!(failed.transform, Transform::identity());
        assert!(failed.fallback);
        // The status is preserved, unchanged, under either policy.
        assert!(matches!(failed.status, AlignStatus::Diverged(_)));
    }

    #[test]
    fn worker_budget_arithmetic() {
        // The scheduler's own `budget_arithmetic_at_the_reference_scale`
        // shape: a plain division that floors, not yet clamped by anything.
        // `shared_bytes = 0` is what proves the parameter additive.
        let workers = workers_for_budget(0, 100, 250, 32, 60);
        assert_eq!(workers, 2);
    }

    #[test]
    fn worker_budget_floors_at_one_never_zero() {
        let workers = workers_for_budget(0, 1_000_000, 1, 32, 60);
        assert_eq!(workers, 1);
    }

    #[test]
    fn worker_budget_caps_at_available_parallelism() {
        let workers = workers_for_budget(0, 1, u64::MAX, 4, 60);
        assert_eq!(workers, 4);
    }

    #[test]
    fn worker_budget_caps_at_registrations() {
        // The scheduler has no equivalent of this clamp: a tile plan always
        // outnumbers its workers, an 8-frame fixture on a 32-core host does
        // not.
        let workers = workers_for_budget(0, 1, u64::MAX, 32, 7);
        assert_eq!(workers, 7);
    }

    #[test]
    fn worker_budget_zero_divisor_does_not_panic() {
        let workers = workers_for_budget(0, 0, 100, 8, 60);
        assert_eq!(workers, 8);
    }

    #[test]
    fn worker_budget_never_exceeds_the_raw_ratio() {
        // The bound is never looser than the arithmetic itself allows, even
        // when neither clamp binds.
        let bytes = 1_000u64;
        let budget = 250_000u64;
        let workers = workers_for_budget(0, bytes, budget, 1_000, 1_000);
        assert!(workers as u64 <= budget / bytes);
    }

    #[test]
    fn worker_budget_accounts_for_the_shared_reference() {
        // `workers_for_budget` subtracts `shared_bytes` once, up front, then
        // divides the remainder by the per-worker figure -- never the other
        // way around, and never per-worker.
        let workers = workers_for_budget(100, 100, 300, 32, 60);
        // remaining = 300 - 100 = 200; 200 / 100 = 2.
        assert_eq!(workers, 2);
    }

    #[test]
    fn the_split_sums_to_592_mb_at_the_reference_scale() {
        // Shared: the reference's coarse pyramid, the retained level templates,
        // the patch templates and the feature set. Per registration: the
        // frame's coarse pyramid (59.7 MB) plus the solve scratch and windows
        // (139.6 MB), which outweigh the streaming band (55.1 MB).
        let stack = StackContext::new(61, 8192, 5464, 3);
        let shared = bytes_shared_reference(stack);
        let per_registration = bytes_per_registration(stack, DEFAULT_TILE_SIZE);
        assert_eq!(shared, 59_681_450 + 299_706_264 + 33_030_144 + 2000 * 72);
        assert_eq!(
            per_registration,
            59_681_450 + 16 * 2507 * 1672 + 3031 * 2196 * 10 + 772 * 772 * 10
        );
        let ratio = (shared + per_registration) as f64 / 592_000_000f64;
        assert!(
            (ratio - 1.0).abs() < 0.01,
            "shared + per registration = {} is not within 1% of 592 MB",
            shared + per_registration
        );
    }

    #[test]
    fn worker_budget_at_the_reference_scale() {
        // Pinned with an explicit `available_parallelism` and registration
        // count, so this assertion never depends on the host: the library
        // default budget yields 8 workers at the reference scale: the 4x
        // level-0 solve region leaves room for fewer concurrent registrations.
        let stack = StackContext::new(61, 8192, 5464, 3);
        let shared = bytes_shared_reference(stack);
        let bytes = bytes_per_registration(stack, DEFAULT_TILE_SIZE);
        let workers = workers_for_budget(
            shared,
            bytes,
            DEFAULT_ALIGN_MAX_BYTES_IN_FLIGHT as u64,
            32,
            60,
        );
        assert_eq!(workers, 8);
    }

    #[test]
    fn single_sample_stacks_are_priced_by_templates_and_pyramids() {
        // At 6000x4000x1 the 2508x1672 solve region costs 67.1 MB of scratch,
        // on top of its window (53.3 MB) and a patch window (3.6 MB); the
        // 9 B per pixel stream term is 27.9 MB.
        let stack = StackContext::new(20, 6000, 4000, 1);
        let shared = bytes_shared_reference(stack);
        let per_registration = bytes_per_registration(stack, DEFAULT_TILE_SIZE);
        let patches = 8 * 384 * 384 * 28;
        assert_eq!(shared, 32_000_000 + 280_153_808 + patches + 2000 * 72);
        let solve = 16 * 2508 * 1672 + 3032 * 2196 * 8 + 772 * 772 * 6;
        let stream = 6000 * (DEFAULT_TILE_SIZE as u64 + 5) * 9;
        assert!(solve > stream);
        assert_eq!(per_registration, 32_000_000 + solve);
        assert!(shared < 128_000_000 + 280_153_808);
        assert!(per_registration < 128_000_000 + 67_094_016);
        let workers = workers_for_budget(shared, per_registration, 2 << 30, 32, 19);
        assert_eq!(workers, 11);
    }

    #[test]
    fn full_colour_frames_are_priced_by_the_larger_of_streaming_band_and_solve() {
        let stack = StackContext::new(61, 8192, 5464, 3);
        let shared = bytes_shared_reference(stack);
        let per_registration = bytes_per_registration(stack, DEFAULT_TILE_SIZE);
        let plane = 8192u64 * 5464 * 4;
        let patches = 8 * 384 * 384 * 28;
        assert_eq!(shared, plane / 3 + 299_706_264 + patches + 2000 * 72);
        let stream = 8192 * (DEFAULT_TILE_SIZE as u64 + 5) * 13;
        let solve = 16 * 2507 * 1672 + 3031 * 2196 * 10 + 772 * 772 * 10;
        assert!(solve > stream);
        assert_eq!(per_registration, plane / 3 + solve);
        assert!(shared < 400_100_000, "shared {shared} B");
        assert!(
            per_registration < 263_900_000,
            "per registration {per_registration} B"
        );
    }

    #[test]
    fn bytes_per_registration_matches_the_pyramid() {
        let width = 512u32;
        let height = 512u32;
        let spp = 3u32;
        let depth = crate::align::max_levels(width, height).min(4);
        let samples = vec![0u16; (width * height * spp) as usize];
        let pyramid = crate::align::AlignPyramid::stream(
            (width, height, spp),
            depth,
            crate::align::AlignPyramid::BAND_ROWS,
            |rect, out| -> Result<(), ()> {
                let row = (width * spp) as usize;
                let start = rect.y as usize * row;
                out.copy_from_slice(&samples[start..start + rect.height as usize * row]);
                Ok(())
            },
        )
        .unwrap_or_else(|_| panic!("streaming the pyramid"));
        let pyramid_bytes: u64 = (1..=depth as usize)
            .map(|k| pyramid.level(k).data().len() as u64 * 4)
            .sum();
        // The solve term: two 8-byte vectors, 16 bytes per pixel, over the
        // 384 x 384 level-0 solve region, the frame window (the whole 512 px
        // frame) and one 260 px patch window at 10 bytes per pixel.
        let solve = 16 * 384 * 384u64 + 512 * 512 * 10 + 260 * 260 * 10;
        // The streaming build's real peak: the raw rows of its first band, the
        // reduced-row ring at half width and one luma row.
        let band = crate::align::AlignPyramid::BAND_ROWS as u64;
        let stream = width as u64 * (2 * band + 3) * spp as u64 * 2
            + width.div_ceil(2) as u64 * (2 * band + 5) * 4
            + width as u64 * 4;
        // The escalation's detector runs on the whole frame: 192 bytes of
        // scale space per pixel, the frame read in and 2000 features.
        let seed = 512 * 512 * (192 + 10) + 2000 * 72;
        let floor = pyramid_bytes + stream.max(solve).max(seed);

        let stack = StackContext::new(8, width, height, spp);
        let bpr = bytes_per_registration(stack, DEFAULT_TILE_SIZE);

        assert!(
            bpr >= floor,
            "budget {bpr} must be >= the real frame pyramid + scratch figure {floor}"
        );
        let ratio = bpr as f64 / floor as f64;
        assert!(
            ratio <= 1.05,
            "budget {bpr} must be within 5% of the real figure {floor} (ratio {ratio})"
        );

        let shared = bytes_shared_reference(stack);
        assert!(
            shared >= pyramid_bytes,
            "bytes_shared_reference {shared} must be >= the real pyramid figure {pyramid_bytes}"
        );
    }

    fn anchor_stack() -> StackContext {
        StackContext::new(4, 512, 512, 3)
    }

    /// What one chain hop is charged over [`NullReader`]: its neighbour
    /// reference, its moving registration, its two level-0 windows and the
    /// reader's scratch.
    fn chain_hop_bytes(stack: StackContext) -> u64 {
        bytes_per_chain_hop(stack, DEFAULT_TILE_SIZE)
            + NullReader.read_scratch_bytes(stack.width, DEFAULT_TILE_SIZE)
    }

    /// An explicit budget that holds the frame build and exactly `hops` chain hops.
    fn chain_budget(stack: StackContext, hops: u64) -> usize {
        (bytes_per_frame_build(stack) + hops * chain_hop_bytes(stack)) as usize
    }

    #[test]
    fn a_host_derived_budget_below_the_minimum_refuses_before_any_registration() {
        let stack = anchor_stack();
        let anchor_minimum =
            bytes_shared_reference(stack) + bytes_per_registration(stack, DEFAULT_TILE_SIZE);
        for (policy, required) in [
            ("anchor", anchor_minimum),
            (
                "chain",
                bytes_per_frame_build(stack) + chain_hop_bytes(stack),
            ),
        ] {
            // 100 B beyond the fixed part, so the budget is 65 B.
            let facts = crate::host::HostFacts::new(
                1 << 31,
                crate::tile::HOST_FIXED_BYTES + 100,
                None,
                None,
                4,
            );
            let algo = RecordingAlign {
                counter: Arc::new(AtomicUsize::new(0)),
                seen: Mutex::new(Vec::new()),
            };
            let options = AlignDriverOptions {
                budget: HostBudget::host_derived(&facts),
                ..Default::default()
            };
            let error = align_stack_with(
                &algo,
                stack,
                &NullReader,
                &cfg_with(policy, "middle"),
                FailurePolicy::Strict,
                &options,
            )
            .expect_err("a budget of 65 B cannot hold one registration");
            assert!(
                matches!(
                    error,
                    AlgorithmError::HostMemoryTooSmall { budget_bytes: 65, required_bytes }
                        if required_bytes == required
                ),
                "{policy}: {error:?}"
            );
            assert!(
                algo.seen.lock().unwrap().is_empty(),
                "{policy}: no registration ran"
            );
        }
    }

    #[test]
    fn align_overlap_bytes_is_the_one_worker_refusal_sum_and_none_for_chain_last() {
        let stack = anchor_stack();
        for (policy, frame) in [
            ("anchor", "first"),
            ("anchor", "middle"),
            ("anchor", "last"),
            ("chain", "first"),
            ("chain", "middle"),
            ("chain", "last"),
        ] {
            let cfg = cfg_with(policy, frame);
            let overlap = align_overlap_bytes(&cfg, stack, &NullReader);
            if (policy, frame) == ("chain", "last") {
                assert_eq!(overlap, None, "frame 0 is composed last");
                continue;
            }
            let facts = crate::host::HostFacts::new(
                1 << 31,
                crate::tile::HOST_FIXED_BYTES + 100,
                None,
                None,
                4,
            );
            let refusal = align_stack_with(
                &RecordingAlign {
                    counter: Arc::new(AtomicUsize::new(0)),
                    seen: Mutex::new(Vec::new()),
                },
                stack,
                &NullReader,
                &cfg,
                FailurePolicy::Strict,
                &AlignDriverOptions {
                    budget: HostBudget::host_derived(&facts),
                    ..Default::default()
                },
            )
            .expect_err("a budget of 65 B cannot hold one registration");
            let AlgorithmError::HostMemoryTooSmall { required_bytes, .. } = refusal else {
                panic!("{policy}/{frame}: {refusal:?}");
            };
            assert_eq!(overlap, Some(required_bytes), "{policy}/{frame}");
        }
    }

    #[test]
    fn an_explicit_budget_below_the_minimum_floors_to_one_worker_and_completes() {
        let algo = ConstAlign;
        let options = AlignDriverOptions {
            budget: HostBudget::explicit(1),
            ..Default::default()
        };
        let run = align_stack_with(
            &algo,
            anchor_stack(),
            &NullReader,
            &cfg_with("anchor", "middle"),
            FailurePolicy::Strict,
            &options,
        )
        .expect("an explicit budget is floored, never refused");
        assert_eq!(run.worker_limit, 1);
    }

    #[test]
    fn a_host_derived_budget_above_the_minimum_runs() {
        // usable_available = 2 GiB, so the budget is about 380 MB.
        let facts = crate::host::HostFacts::new(1 << 32, 1 << 31, None, None, 4);
        let options = AlignDriverOptions {
            budget: HostBudget::host_derived(&facts),
            ..Default::default()
        };
        let run = align_stack_with(
            &ConstAlign,
            anchor_stack(),
            &NullReader,
            &cfg_with("anchor", "middle"),
            FailurePolicy::Strict,
            &options,
        )
        .expect("the budget covers the shared term and one registration");
        assert_eq!(run.alignment.frames.len(), 4);
        assert_eq!(run.alignment.failure_count(), 0);
    }

    #[test]
    fn the_run_reports_the_bytes_it_accounted() {
        let stack = StackContext::new(8, 512, 512, 3);
        let shared = bytes_shared_reference(stack);
        let per_registration = bytes_per_registration(stack, DEFAULT_TILE_SIZE);
        let hop = chain_hop_bytes(stack);
        // (policy, budget, workers at most, bytes one worker adds, fixed part)
        let arms = [
            (
                "anchor",
                shared + 2 * per_registration,
                2,
                per_registration,
                shared,
            ),
            (
                "chain",
                chain_budget(stack, 2) as u64,
                2,
                hop,
                bytes_per_frame_build(stack),
            ),
        ];
        for (policy, budget, workers_at_most, per_worker, fixed) in arms {
            let options = AlignDriverOptions {
                budget: HostBudget::explicit(budget),
                ..Default::default()
            };
            let run = align_stack_with(
                &ConstAlign,
                stack,
                &NullReader,
                &cfg_with(policy, "middle"),
                FailurePolicy::Strict,
                &options,
            )
            .unwrap();
            assert!(run.worker_limit <= workers_at_most, "{policy}");
            assert_eq!(
                run.accounted_bytes,
                fixed + run.worker_limit as u64 * per_worker,
                "{policy}"
            );
        }
    }

    /// Records the shared counter's value as seen from inside each
    /// `align_frame` call, and always converges.
    struct RecordingAlign {
        counter: Arc<AtomicUsize>,
        seen: Mutex<Vec<usize>>,
    }

    impl AlignAlgorithm for RecordingAlign {
        fn id(&self) -> &str {
            "recording-align"
        }
        fn display_name(&self) -> &str {
            "Recording Align"
        }
        fn params(&self) -> &[ParamDesc] {
            &[]
        }
        fn align_frame(
            &self,
            _ctx: &AlignContext<'_>,
            _frame: usize,
            _cfg: &ParamValues,
        ) -> Result<AlignOutcome, AlgorithmError> {
            self.seen
                .lock()
                .expect("no panic while recording")
                .push(self.counter.load(Ordering::SeqCst));
            Ok(converged(Transform::identity()))
        }
    }

    /// Converges every frame it is asked about, with no bookkeeping of its
    /// own -- for tests that only care about the driver's own counter.
    struct ConstAlign;

    impl AlignAlgorithm for ConstAlign {
        fn id(&self) -> &str {
            "const-align"
        }
        fn display_name(&self) -> &str {
            "Const Align"
        }
        fn params(&self) -> &[ParamDesc] {
            &[]
        }
        fn align_frame(
            &self,
            _ctx: &AlignContext<'_>,
            _frame: usize,
            _cfg: &ParamValues,
        ) -> Result<AlignOutcome, AlgorithmError> {
            Ok(converged(Transform::identity()))
        }
    }

    /// Converges every frame and counts its calls; the call numbered
    /// `cancel_on` requests a cancel on `control` before it returns.
    struct CancellingAlign {
        control: Arc<JobControl>,
        cancel_on: usize,
        calls: AtomicUsize,
    }

    impl AlignAlgorithm for CancellingAlign {
        fn id(&self) -> &str {
            "cancelling-align"
        }
        fn display_name(&self) -> &str {
            "Cancelling Align"
        }
        fn params(&self) -> &[ParamDesc] {
            &[]
        }
        fn align_frame(
            &self,
            _ctx: &AlignContext<'_>,
            _frame: usize,
            _cfg: &ParamValues,
        ) -> Result<AlignOutcome, AlgorithmError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) + 1 == self.cancel_on {
                self.control.cancel();
            }
            Ok(converged(Transform::identity()))
        }
    }

    #[test]
    fn cancel_stops_registering_at_a_frame_boundary_in_every_arm() {
        const CANCEL_ON: usize = 2;
        let reader = NullReader;
        let stack = StackContext::new(20, 8, 8, 1);
        let two_workers = bytes_shared_reference(stack) as usize
            + 2 * bytes_per_registration(stack, DEFAULT_TILE_SIZE) as usize;
        // (policy, budget, most calls allowed): the cancelling call, plus
        // the one registration the other pooled worker may hold.
        let arms = [
            ("anchor", 1, CANCEL_ON),
            ("anchor", two_workers, CANCEL_ON + 1),
            ("chain", 1, CANCEL_ON),
            ("chain", chain_budget(stack, 2), CANCEL_ON + 1),
        ];
        for (policy, max_bytes_in_flight, bound) in arms {
            let control = JobControl::new();
            let algo = CancellingAlign {
                control: Arc::clone(&control),
                cancel_on: CANCEL_ON,
                calls: AtomicUsize::new(0),
            };
            let options = AlignDriverOptions {
                budget: HostBudget::explicit(max_bytes_in_flight as u64),
                control: Some(control),
                ..Default::default()
            };
            let result = align_stack_with(
                &algo,
                stack,
                &reader,
                &cfg_with(policy, "middle"),
                FailurePolicy::Strict,
                &options,
            );
            assert!(
                matches!(result, Err(AlgorithmError::Cancelled)),
                "{policy} at {max_bytes_in_flight} bytes must report the cancel, got {:?}",
                result.as_ref().err()
            );
            let calls = algo.calls.load(Ordering::SeqCst);
            assert!(
                calls <= bound,
                "{policy} at {max_bytes_in_flight} bytes: {calls} registrations ran, at most {bound} may"
            );
        }
    }

    /// Converges every frame with a transform that is a pure translation by
    /// the frame index -- a skipped, repeated or mis-slotted frame, or a
    /// chain hop composed against the wrong predecessor, changes the result
    /// -- and counts its `align_frame` calls; the call numbered `pause_on`
    /// requests a pause on `control` before it returns, and no other call can
    /// be counted between its own count and that request.
    struct PausingAlign {
        control: Arc<JobControl>,
        pause_on: usize,
        calls: Mutex<usize>,
    }

    impl PausingAlign {
        fn new(control: Arc<JobControl>, pause_on: usize) -> Self {
            Self {
                control,
                pause_on,
                calls: Mutex::new(0),
            }
        }

        fn calls(&self) -> usize {
            *self.calls.lock().expect("no panic while counting")
        }
    }

    impl AlignAlgorithm for PausingAlign {
        fn id(&self) -> &str {
            "pausing-align"
        }
        fn display_name(&self) -> &str {
            "Pausing Align"
        }
        fn params(&self) -> &[ParamDesc] {
            &[]
        }
        fn align_frame(
            &self,
            _ctx: &AlignContext<'_>,
            frame: usize,
            _cfg: &ParamValues,
        ) -> Result<AlignOutcome, AlgorithmError> {
            let mut calls = self.calls.lock().expect("no panic while counting");
            *calls += 1;
            if *calls == self.pause_on {
                // Holds the count-to-pause window open so that concurrent
                // calls run into it every time, not only on a loaded host.
                std::thread::sleep(Duration::from_millis(5));
                self.control.pause();
            }
            drop(calls);
            Ok(converged(Transform::translation(frame as f64, 0.0)))
        }
    }

    /// Converges every frame after a short solve, counting how often each
    /// frame was registered.
    struct CountingAlign {
        registrations: Mutex<Vec<usize>>,
    }

    impl AlignAlgorithm for CountingAlign {
        fn id(&self) -> &str {
            "counting-align"
        }
        fn display_name(&self) -> &str {
            "Counting Align"
        }
        fn params(&self) -> &[ParamDesc] {
            &[]
        }
        fn align_frame(
            &self,
            _ctx: &AlignContext<'_>,
            frame: usize,
            _cfg: &ParamValues,
        ) -> Result<AlignOutcome, AlgorithmError> {
            std::thread::sleep(Duration::from_millis(3));
            self.registrations.lock().expect("no panic while counting")[frame] += 1;
            Ok(converged(Transform::identity()))
        }
    }

    #[test]
    fn a_cap_bounds_live_registrations_and_skips_no_frame() {
        const FRAMES: usize = 13;
        let stack = StackContext::new(FRAMES, 8, 8, 1);
        let four_workers =
            bytes_shared_reference(stack) + 4 * bytes_per_registration(stack, DEFAULT_TILE_SIZE);
        let algo = CountingAlign {
            registrations: Mutex::new(vec![0; FRAMES]),
        };
        let control = JobControl::new();
        control.set_admission_cap(Some(1));
        let options = AlignDriverOptions {
            budget: HostBudget::explicit(four_workers),
            control: Some(control),
            ..Default::default()
        };
        let run = align_stack_with(
            &algo,
            stack,
            &NullReader,
            &cfg_with("anchor", "middle"),
            FailurePolicy::Strict,
            &options,
        )
        .unwrap();
        assert!(
            run.worker_limit >= 2,
            "the parallel arm needs at least two workers, got {}",
            run.worker_limit
        );
        assert_eq!(run.peak_workers, 1, "a cap of 1 admits one registration");
        let reference = (FRAMES - 1) / 2;
        for (frame, count) in algo.registrations.lock().unwrap().iter().enumerate() {
            let expected = usize::from(frame != reference);
            assert_eq!(*count, expected, "frame {frame} registered {count} times");
        }
    }

    #[test]
    fn pause_holds_at_a_frame_boundary_in_every_arm() {
        const PAUSE_ON: usize = 2;
        let reader = NullReader;
        let stack = StackContext::new(20, 8, 8, 1);
        let two_workers = bytes_shared_reference(stack) as usize
            + 2 * bytes_per_registration(stack, DEFAULT_TILE_SIZE) as usize;
        // The most `align_frame` calls that may have run when the hook is
        // entered: the pausing call itself, plus one in-flight registration
        // per other worker. A call is counted under the lock that requests the
        // pause, so none beyond those can start before the pause is visible.
        let arms = [
            ("anchor", 1usize, PAUSE_ON),
            ("anchor", two_workers, PAUSE_ON + 1),
            ("chain", 1usize, PAUSE_ON),
            ("chain", chain_budget(stack, 2), PAUSE_ON + 1),
        ];
        for (policy, max_bytes_in_flight, bound) in arms {
            let control = JobControl::new();
            // Two admitted registrations leave the pooled arm's bound as is.
            control.set_admission_cap(Some(2));
            let algo = PausingAlign::new(Arc::clone(&control), PAUSE_ON);
            let hook_entries = AtomicUsize::new(0);
            let on_pause = |control: &JobControl| {
                hook_entries.fetch_add(1, Ordering::SeqCst);
                let before = algo.calls();
                assert!(
                    (PAUSE_ON..=bound).contains(&before),
                    "{policy} at {max_bytes_in_flight} bytes: the hook entered after {before} \
                     registrations, it must enter after {PAUSE_ON}..={bound}"
                );
                std::thread::sleep(Duration::from_millis(500));
                assert_eq!(
                    algo.calls(),
                    before,
                    "{policy} at {max_bytes_in_flight} bytes: a registration started during \
                     the hold"
                );
                control.clear();
            };
            let options = AlignDriverOptions {
                budget: HostBudget::explicit(max_bytes_in_flight as u64),
                control: Some(Arc::clone(&control)),
                on_pause: Some(&on_pause),
                ..Default::default()
            };
            align_stack_with(
                &algo,
                stack,
                &reader,
                &cfg_with(policy, "middle"),
                FailurePolicy::Strict,
                &options,
            )
            .unwrap_or_else(|err| {
                panic!("{policy} at {max_bytes_in_flight} bytes must not error: {err}")
            });
            assert_eq!(
                hook_entries.load(Ordering::SeqCst),
                1,
                "{policy} at {max_bytes_in_flight} bytes: the pause hook must be entered exactly \
                 once"
            );
        }
    }

    #[test]
    fn paused_alignment_resumes_to_the_same_result() {
        let reader = NullReader;
        let stack = StackContext::new(20, 8, 8, 1);
        let two_workers = bytes_shared_reference(stack) as usize
            + 2 * bytes_per_registration(stack, DEFAULT_TILE_SIZE) as usize;
        // (policy, budget, pause_on): an interior call and the last
        // registration, in each arm.
        let arms = [
            ("anchor", 1usize, 5usize),
            ("anchor", 1usize, 19usize),
            ("anchor", two_workers, 5usize),
            ("anchor", two_workers, 19usize),
            ("chain", 1usize, 5usize),
            ("chain", 1usize, 19usize),
            ("chain", chain_budget(stack, 2), 5usize),
            ("chain", chain_budget(stack, 2), 19usize),
        ];
        for (policy, max_bytes_in_flight, pause_on) in arms {
            let baseline_algo = PausingAlign::new(JobControl::new(), usize::MAX);
            let baseline_options = AlignDriverOptions {
                budget: HostBudget::explicit(max_bytes_in_flight as u64),
                ..Default::default()
            };
            let baseline = align_stack_with(
                &baseline_algo,
                stack,
                &reader,
                &cfg_with(policy, "middle"),
                FailurePolicy::Strict,
                &baseline_options,
            )
            .expect("the unpaused run must not error")
            .alignment;

            let control = JobControl::new();
            let algo = PausingAlign::new(Arc::clone(&control), pause_on);
            let on_pause = |control: &JobControl| control.clear();
            let options = AlignDriverOptions {
                budget: HostBudget::explicit(max_bytes_in_flight as u64),
                control: Some(Arc::clone(&control)),
                on_pause: Some(&on_pause),
                ..Default::default()
            };
            let resumed = align_stack_with(
                &algo,
                stack,
                &reader,
                &cfg_with(policy, "middle"),
                FailurePolicy::Strict,
                &options,
            )
            .unwrap_or_else(|err| {
                panic!(
                    "{policy} at {max_bytes_in_flight} bytes, pause_on {pause_on} must not \
                     error: {err}"
                )
            })
            .alignment;

            assert_eq!(
                resumed, baseline,
                "{policy} at {max_bytes_in_flight} bytes, pause_on {pause_on}: a \
                 paused-then-resumed run must equal the unpaused one"
            );
            assert_eq!(
                algo.calls(),
                stack.frame_count - 1,
                "{policy} at {max_bytes_in_flight} bytes, pause_on {pause_on}: every \
                 non-reference frame must register exactly once"
            );
        }
    }

    #[test]
    fn a_pause_in_the_last_registration_is_held_before_the_driver_returns() {
        let reader = NullReader;
        let stack = StackContext::new(13, 8, 8, 1);
        let last = stack.frame_count - 1;
        let two_workers = bytes_shared_reference(stack) as usize
            + 2 * bytes_per_registration(stack, DEFAULT_TILE_SIZE) as usize;
        let arms = [
            ("anchor", 1usize),
            ("anchor", two_workers),
            ("chain", 1usize),
            ("chain", chain_budget(stack, 2)),
        ];
        for (policy, max_bytes_in_flight) in arms {
            let budget = HostBudget::explicit(max_bytes_in_flight as u64);
            let baseline = align_stack_with(
                &PausingAlign::new(JobControl::new(), usize::MAX),
                stack,
                &reader,
                &cfg_with(policy, "middle"),
                FailurePolicy::Strict,
                &AlignDriverOptions {
                    budget,
                    ..Default::default()
                },
            )
            .expect("the unpaused run must not error")
            .alignment;

            let control = JobControl::new();
            let algo = PausingAlign::new(Arc::clone(&control), last);
            let hook_entries = AtomicUsize::new(0);
            let on_pause = |control: &JobControl| {
                hook_entries.fetch_add(1, Ordering::SeqCst);
                assert_eq!(
                    algo.calls(),
                    last,
                    "{policy} at {max_bytes_in_flight} bytes: the hold must come after the last \
                     registration"
                );
                control.clear();
            };
            let resumed = align_stack_with(
                &algo,
                stack,
                &reader,
                &cfg_with(policy, "middle"),
                FailurePolicy::Strict,
                &AlignDriverOptions {
                    budget,
                    control: Some(control),
                    on_pause: Some(&on_pause),
                    ..Default::default()
                },
            )
            .unwrap_or_else(|err| {
                panic!("{policy} at {max_bytes_in_flight} bytes must not error: {err}")
            })
            .alignment;
            assert_eq!(
                hook_entries.load(Ordering::SeqCst),
                1,
                "{policy} at {max_bytes_in_flight} bytes: a pause raised in the last registration \
                 must be held once before the driver returns"
            );
            assert_eq!(
                resumed, baseline,
                "{policy} at {max_bytes_in_flight} bytes: the resumed run must equal the unpaused one"
            );

            let control = JobControl::new();
            let algo = CancellingAlign {
                control: Arc::clone(&control),
                cancel_on: last,
                calls: AtomicUsize::new(0),
            };
            let result = align_stack_with(
                &algo,
                stack,
                &reader,
                &cfg_with(policy, "middle"),
                FailurePolicy::Strict,
                &AlignDriverOptions {
                    budget,
                    control: Some(control),
                    ..Default::default()
                },
            );
            assert!(
                matches!(result, Err(AlgorithmError::Cancelled)),
                "{policy} at {max_bytes_in_flight} bytes: a cancel raised in the last registration \
                 must end the run, got {:?}",
                result.as_ref().err()
            );
        }
    }

    #[test]
    fn align_progress_is_visible_mid_stage() {
        // The serial arm (`max_bytes_in_flight: 1`) over a 6-frame stack
        // anchored on the middle frame (index 2): the reference is credited
        // before the loop starts, so the five registrations that follow
        // (frames 0, 1, 3, 4, 5, in that order) each see the counter one
        // higher than the last -- strictly rising, strictly between 0 and
        // the frame count, ending at `frame_count - 1`.
        let counter = Arc::new(AtomicUsize::new(0));
        let algo = RecordingAlign {
            counter: Arc::clone(&counter),
            seen: Mutex::new(Vec::new()),
        };
        let reader = NullReader;
        let stack = StackContext::new(6, 8, 8, 1);
        let cfg = cfg_with("anchor", "middle");
        let options = AlignDriverOptions {
            budget: HostBudget::explicit(1),
            frames_done: Some(Arc::clone(&counter)),
            ..Default::default()
        };

        align_stack_with(&algo, stack, &reader, &cfg, FailurePolicy::Strict, &options)
            .expect("the recording algorithm never errors");

        let seen = algo.seen.lock().expect("no panic while recording").clone();
        assert_eq!(seen, vec![1, 2, 3, 4, 5]);
        assert_eq!(counter.load(Ordering::SeqCst), 6);
    }

    #[test]
    fn align_progress_matches_across_worker_counts() {
        let algo = ConstAlign;
        let reader = NullReader;
        for frame_count in [6usize, 9] {
            let stack = StackContext::new(frame_count, 8, 8, 1);
            for reference in ["middle", "first"] {
                let anchor_cfg = cfg_with("anchor", reference);
                let chain_cfg = cfg_with("chain", reference);

                let serial_counter = Arc::new(AtomicUsize::new(0));
                let serial = AlignDriverOptions {
                    budget: HostBudget::explicit(1),
                    frames_done: Some(Arc::clone(&serial_counter)),
                    ..Default::default()
                };
                align_stack_with(
                    &algo,
                    stack,
                    &reader,
                    &anchor_cfg,
                    FailurePolicy::Strict,
                    &serial,
                )
                .expect("const algorithm never errors");
                assert_eq!(serial_counter.load(Ordering::SeqCst), frame_count);

                let pooled_counter = Arc::new(AtomicUsize::new(0));
                let pooled = AlignDriverOptions {
                    frames_done: Some(Arc::clone(&pooled_counter)),
                    ..Default::default()
                };
                align_stack_with(
                    &algo,
                    stack,
                    &reader,
                    &anchor_cfg,
                    FailurePolicy::Strict,
                    &pooled,
                )
                .expect("const algorithm never errors");
                assert_eq!(pooled_counter.load(Ordering::SeqCst), frame_count);

                let chain_counter = Arc::new(AtomicUsize::new(0));
                let chain = AlignDriverOptions {
                    frames_done: Some(Arc::clone(&chain_counter)),
                    ..Default::default()
                };
                align_stack_with(
                    &algo,
                    stack,
                    &reader,
                    &chain_cfg,
                    FailurePolicy::Strict,
                    &chain,
                )
                .expect("const algorithm never errors");
                assert_eq!(chain_counter.load(Ordering::SeqCst), frame_count);
            }
        }
    }

    /// Fails frame 1 with a plain error and frame 2 with a backend loss while
    /// an accelerator is attached, as two pooled workers do when one device
    /// loss reaches them in different shapes; converges every frame without
    /// one.
    struct LossReachesTwoFramesAlign;

    impl AlignAlgorithm for LossReachesTwoFramesAlign {
        fn id(&self) -> &str {
            "loss-reaches-two-frames"
        }
        fn display_name(&self) -> &str {
            "Loss Reaches Two Frames"
        }
        fn params(&self) -> &[ParamDesc] {
            &[]
        }
        fn align_frame(
            &self,
            ctx: &AlignContext<'_>,
            frame: usize,
            _cfg: &ParamValues,
        ) -> Result<AlignOutcome, AlgorithmError> {
            if ctx.align_backend().is_some() {
                match frame {
                    1 => {
                        return Err(AlgorithmError::Failed {
                            algorithm: "stub".to_string(),
                            detail: "readback failed".to_string(),
                        });
                    }
                    2 => {
                        return Err(AlgorithmError::BackendLost {
                            detail: "device lost".to_string(),
                        });
                    }
                    _ => {}
                }
            }
            Ok(converged(Transform::identity()))
        }
    }

    struct DecliningBackend;

    impl AlignBackend for DecliningBackend {
        fn open_ecc(
            &self,
            _request: &EccSessionRequest<'_>,
        ) -> Result<Option<Box<dyn EccMomentSession>>, AlgorithmError> {
            Ok(None)
        }
    }

    #[test]
    fn a_backend_loss_in_a_pooled_batch_reruns_the_stage_whatever_frame_failed_first() {
        let reader = NullReader;
        let stack = StackContext::new(4, 8, 8, 1);
        let control = JobControl::new();
        let frames_done = control.begin_align(4);
        let run = align_stack_with(
            &LossReachesTwoFramesAlign,
            stack,
            &reader,
            &cfg_with("anchor", "first"),
            FailurePolicy::Strict,
            &AlignDriverOptions {
                align_backend: Some(&DecliningBackend),
                frames_done: Some(frames_done),
                control: Some(Arc::clone(&control)),
                ..Default::default()
            },
        )
        .expect("a loss anywhere in the batch reruns the stage on the CPU");
        assert!(run.rerun_reason.is_some());
        assert!(!run.backend_used);
        assert_eq!(
            control.progress().align_done,
            4,
            "the rerun restarts the count"
        );
    }

    /// Translates each frame by its index after a per-frame delay, so a hop
    /// composed on the wrong predecessor changes the result and a slow hop
    /// lets later ones finish first. Fails the frames in `failing` (on a device
    /// run only when `device_only`) and loses the device on `lost_on`. Logs the
    /// frames in the order their solves start.
    struct HopStub {
        delays_ms: HashMap<usize, u64>,
        started: Mutex<Vec<usize>>,
        failing: Vec<usize>,
        device_only: bool,
        lost_on: Option<usize>,
        in_flight: AtomicUsize,
        peak: AtomicUsize,
    }

    impl HopStub {
        fn new(delays_ms: &[(usize, u64)], failing: &[usize]) -> Self {
            HopStub {
                delays_ms: delays_ms.iter().copied().collect(),
                started: Mutex::new(Vec::new()),
                failing: failing.to_vec(),
                device_only: false,
                lost_on: None,
                in_flight: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
            }
        }

        fn peak(&self) -> usize {
            self.peak.load(Ordering::SeqCst)
        }

        fn started(&self) -> Vec<usize> {
            self.started.lock().expect("no panic while logging").clone()
        }
    }

    impl AlignAlgorithm for HopStub {
        fn id(&self) -> &str {
            "hop-stub"
        }
        fn display_name(&self) -> &str {
            "Hop Stub"
        }
        fn params(&self) -> &[ParamDesc] {
            &[]
        }
        fn align_frame(
            &self,
            ctx: &AlignContext<'_>,
            frame: usize,
            _cfg: &ParamValues,
        ) -> Result<AlignOutcome, AlgorithmError> {
            self.started
                .lock()
                .expect("no panic while logging")
                .push(frame);
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(
                self.delays_ms.get(&frame).copied().unwrap_or(0),
            ));
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            let on_device = ctx.align_backend().is_some();
            if on_device && self.lost_on == Some(frame) {
                return Err(AlgorithmError::BackendLost {
                    detail: "device lost".to_string(),
                });
            }
            if self.failing.contains(&frame) && (on_device || !self.device_only) {
                return Err(AlgorithmError::Failed {
                    algorithm: "stub".to_string(),
                    detail: format!("frame {frame}"),
                });
            }
            Ok(converged(Transform::translation(frame as f64, 0.0)))
        }
    }

    #[test]
    fn parallel_chain_reports_the_serial_first_error() {
        // Reference 4: the lower leg visits 3..=0, then the upper leg 5..=8.
        // The failing frames finish in the opposite order to the visit.
        let stack = StackContext::new(9, 8, 8, 1);
        let cfg = cfg_with("chain", "middle");
        for hops in [1, 2, 8] {
            let stub = HopStub::new(&[(6, 60), (5, 40)], &[6, 7, 1]);
            let options = AlignDriverOptions {
                budget: HostBudget::explicit(chain_budget(stack, hops) as u64),
                ..Default::default()
            };
            let error = align_stack_with(
                &stub,
                stack,
                &NullReader,
                &cfg,
                FailurePolicy::Strict,
                &options,
            )
            .expect_err("three hops fail");
            assert!(
                matches!(&error, AlgorithmError::Failed { detail, .. } if detail == "frame 1"),
                "{hops} hops in flight: {error:?}"
            );
            assert_eq!(stub.peak() > 1, hops > 1, "{hops} hops in flight");
        }

        let mut stub = HopStub::new(&[(6, 60)], &[6]);
        stub.device_only = true;
        stub.lost_on = Some(7);
        let run = align_stack_with(
            &stub,
            stack,
            &NullReader,
            &cfg,
            FailurePolicy::Strict,
            &AlignDriverOptions {
                budget: HostBudget::explicit(chain_budget(stack, 4) as u64),
                align_backend: Some(&DecliningBackend),
                ..Default::default()
            },
        )
        .expect("a loss on any hop reruns the stage on the CPU");
        assert!(run.rerun_reason.is_some());
        assert!(!run.backend_used);
    }

    #[test]
    fn parallel_chain_previews_in_hop_order() {
        let stack = StackContext::new(9, 8, 8, 1);
        let cfg = cfg_with("chain", "middle");
        let delays = [(5, 80), (6, 50), (7, 20), (3, 80), (2, 50), (1, 20)];
        let run = |hops: u64| {
            let stub = HopStub::new(&delays, &[]);
            let sink = AlignedFrameSink::new((8, 8));
            let done = Arc::new(AtomicUsize::new(0));
            let options = AlignDriverOptions {
                budget: HostBudget::explicit(chain_budget(stack, hops) as u64),
                frames_done: Some(Arc::clone(&done)),
                preview: Some(&sink),
                ..Default::default()
            };
            align_stack_with(
                &stub,
                stack,
                &NullReader,
                &cfg,
                FailurePolicy::Strict,
                &options,
            )
            .unwrap();
            assert_eq!(done.load(Ordering::SeqCst), 9);
            (sink.completions(), stub.peak())
        };
        let (serial, serial_peak) = run(1);
        let (parallel, parallel_peak) = run(4);
        assert_eq!(serial_peak, 1);
        assert!(parallel_peak > 1, "the hops must overlap");
        let order: Vec<usize> = serial.iter().map(|(frame, _)| *frame).collect();
        assert_eq!(order, [3, 2, 1, 0, 5, 6, 7, 8]);
        assert_eq!(parallel, serial);
    }

    /// An explicit budget that holds the shared reference and `workers` anchor registrations.
    fn anchor_budget(stack: StackContext, workers: u64) -> usize {
        let registration = bytes_per_registration(stack, DEFAULT_TILE_SIZE)
            + NullReader.read_scratch_bytes(stack.width, DEFAULT_TILE_SIZE);
        (bytes_shared_reference(stack) + workers * registration) as usize
    }

    #[test]
    fn anchor_pool_starts_frames_in_ascending_order() {
        let stack = StackContext::new(24, 8, 8, 1);
        let delays: Vec<(usize, u64)> = (0..24).map(|frame| (frame, 10)).collect();
        for workers in [1, 2, 8] {
            let stub = HopStub::new(&delays, &[]);
            let run = align_stack_with(
                &stub,
                stack,
                &NullReader,
                &cfg_with("anchor", "first"),
                FailurePolicy::Strict,
                &AlignDriverOptions {
                    budget: HostBudget::explicit(anchor_budget(stack, workers) as u64),
                    ..Default::default()
                },
            )
            .unwrap();
            let started = stub.started();
            assert_eq!(started.len(), 23, "{workers} workers");
            // Frame `f` is the `f - 1`th claim; the workers that claim together
            // may log in either order, but none logs a frame a full round early.
            for (position, &frame) in started.iter().enumerate() {
                assert!(
                    position.abs_diff(frame - 1) < run.worker_limit,
                    "{workers} workers: frame {frame} started at position {position} in {started:?}"
                );
            }
        }
    }

    #[test]
    fn published_transforms_are_the_alignments_for_every_policy_and_reference() {
        let stack = StackContext::new(9, 8, 8, 1);
        for policy in ["anchor", "chain"] {
            for (name, reference) in [("first", 0usize), ("middle", 4), ("last", 8)] {
                for workers in [1u64, 4] {
                    let slots = TransformSlots::new(9);
                    let budget = if policy == "chain" {
                        chain_budget(stack, workers)
                    } else {
                        anchor_budget(stack, workers)
                    };
                    let run = align_stack_with(
                        &HopStub::new(&[(1, 20), (7, 20)], &[]),
                        stack,
                        &NullReader,
                        &cfg_with(policy, name),
                        FailurePolicy::Strict,
                        &AlignDriverOptions {
                            budget: HostBudget::explicit(budget as u64),
                            publish: Some(&slots),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                    assert!(slots.all_published(), "{policy}/{name}/{workers}");
                    for (i, frame) in run.alignment.frames.iter().enumerate() {
                        // Each stub hop translates by its frame index; a chain
                        // sums the hops between the frame and the reference.
                        let expected = if i == reference {
                            Transform::identity()
                        } else if policy == "anchor" {
                            Transform::translation(i as f64, 0.0)
                        } else {
                            let hops = if i > reference {
                                reference + 1..=i
                            } else {
                                i..=reference - 1
                            };
                            Transform::translation(hops.map(|hop| hop as f64).sum(), 0.0)
                        };
                        assert_eq!(
                            frame.transform, expected,
                            "{policy}/{name}/{workers} frame {i}"
                        );
                        assert_eq!(
                            slots.get(i),
                            Some(expected),
                            "{policy}/{name}/{workers} slot {i}"
                        );
                    }
                }
            }
        }
    }
}
