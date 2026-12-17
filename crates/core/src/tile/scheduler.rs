// SPDX-License-Identifier: GPL-3.0-only

//! The out-of-core tile scheduler: walks a [`TilePlan`] in parallel with a
//! **scheduler-owned** rayon thread pool (never the global default, which is
//! sized from the machine and from `RAYON_NUM_THREADS`), and hands every tile
//! to a [`TileConsumer`] as an on-demand [`TileCtx`]: frame `f`'s matching
//! tile is read through a [`TileReader`] when the consumer reaches it and
//! overwritten by the next frame. A tile therefore holds one frame-tile and
//! one coverage mask, never one per frame.
//!
//! # A consumer that supplies its own pixels
//!
//! A [`TileConsumer`] answering [`TileConsumer::supplies_own_pixels`] `true`
//! (a GPU-backed consumer, for instance) is handed an empty context and reads
//! nothing here -- it pulls its own, possibly footprint-grown, source rects
//! instead of the scheduler's own destination read rect.
//! [`TileRunReport::frame_tiles_read`] is `0` on that path, because the
//! scheduler genuinely read no frame-tile.
//!
//! # Memory budget: an admission gate, not the thread count
//!
//! The rayon pool is sized from `std::thread::available_parallelism()`
//! unconditionally, independent of the memory budget. Concurrency
//! is instead bounded by a [`crate::tile::budget::HostBudgetGate`]: every
//! worker acquires a [`crate::tile::budget::HostPermit`] before it touches a
//! tile and the tile's buffers are gone before the permit drops, so a pool
//! much larger than the admission limit never holds more live tiles than the
//! limit allows -- a full-size pool behind a small gate blocks the excess
//! workers in the gate's own `Condvar`, not by never having been spawned.
//!
//! ```text
//! bytes_per_tile = min(tile_size, extent)^2
//!                  * (samples_per_pixel * sample_bytes + 1 + working_bytes_per_pixel)
//!                  + reader scratch
//! in_flight_limit = clamp(budget_bytes / bytes_per_tile, 1, pool_threads)
//! pool_threads = available_parallelism()  -- independent of budget_bytes
//! ```
//!
//! The terms are one frame tile at the reader's sample width (`sample_bytes`, 2
//! for `u16`, 4 for `f32`), one coverage byte per pixel, the
//! method's live heap per pixel
//! ([`TileSchedulerOptions::working_bytes_per_pixel`]) and the reader's
//! per-read allocation. The frame count enters nowhere: 8 and 600 frames
//! admit the same number of tiles.
//!
//! `tile_size` is the outer size: `TilePlan` cuts the interior down by
//! `2 * margin` and then reads it back with `margin` on every side, so a
//! read rect is `tile_size` and never more. Adding a margin term here
//! counts the same margin twice.
//!
//! Worked example: a 512^2 tile of 3 samples costs 7 B/px for the frame tile
//! and mask, 1.75 MiB; a method holding 70 B/px more brings it to 19.25 MiB,
//! so a budget of 1 GiB admits 53 tiles, further capped by the pool.
//!
//! The budget itself is [`crate::tile::budget::HostBudget`]: host-derived by
//! default (`Provenance::Host`, a share of what the host currently reports
//! available), the stated
//! [`DEFAULT_MAX_BYTES_IN_FLIGHT`] constant when the host probe degrades
//! (`Provenance::HostFallback`), or whatever a caller supplies explicitly
//! (`Provenance::Explicit`, via `TileSchedulerOptions::explicit_budget`).
//! A host-derived budget below one tile refuses the run outright
//! (`TileError::HostMemoryTooSmall`); an explicit or flag-capped budget
//! floors at 1 tile instead. During a run, the gate
//! watches this process's own RSS and shrinks the limit -- never raises it
//! back -- when observed pressure says the starting estimate was too
//! optimistic; see `crate::tile::budget`'s own module doc for the signal and
//! its cadence.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rayon::prelude::*;

use crate::algorithm::{TileCtx, TileReader};
#[cfg(feature = "test-algorithms")]
use crate::host::HostFacts;
use crate::params::{Provenance, StackContext};
use crate::tile::TileError;
use crate::tile::budget::{HostBudget, HostBudgetGate, HostSources};
use crate::tile::consumer::{TileConsumer, TileJob};
use crate::tile::control::{NoControl, TileControl};
use crate::tile::plan::{DEFAULT_TILE_SIZE, PlannedTile, TilePlan, TileSupport};
use crate::tile::scratch::ScratchDir;
use crate::timing::measurement_scope;

/// The default pyramid depth: **5, a default, never a cap**. `levels` stays
/// a live parameter -- a caller (`ParamDesc`, or a direct
/// `TileSchedulerOptions` literal, as every test in this crate already
/// does) can ask for any depth the geometry allows, up to
/// [`super::plan::margin_for_levels`]'s measured table and
/// [`crate::tile::TileError::NoInterior`]'s refusal; nothing here clamps
/// that request.
///
/// Five, not seven, because `crate::fuse::pyramid::MEASURED_MARGIN` --
/// the *measured*, not analytic, tile-overlap margin -- is
/// `[0, 4, 12, 24, 48, 96, 192, 512]` for `levels = 0..=7`. At the
/// [`super::plan::DEFAULT_TILE_SIZE`] of 512 px, and after the interior
/// stride is rounded down to the decimation grid, that leaves an interior
/// of 464 px at 3 levels and 320 px at 5 -- **the shipped default is
/// unaffected by the validity-range floor below**: 512 px at 5 levels
/// needs 448 px (`4 * 96 + 64`) and has 512.
///
/// **6 and 7 levels are both refused outright at 512 px** (`crate::tile::TileError::NoInterior`),
/// naming 832 px and 2112 px as the smallest tile that plans (`max(2 * margin + 2^levels, 4 *
/// margin + 64)`): the margin table is only established in a `4 * margin + 64` buffer per side, and
/// 512 px falls short of it at 6 levels (832 px needed) and at 7 (whose coarsest Gaussian there is
/// a 4x4 image). 5 levels keeps a healthy majority of the tile as usable interior; raising it costs
/// width fast.
pub const DEFAULT_LEVELS: u32 = 5;

/// The default in-flight memory budget: 1 GiB of accounted tile bytes.
pub const DEFAULT_MAX_BYTES_IN_FLIGHT: usize = 1 << 30;

/// Tile geometry and the memory budget, as scheduler constants plus
/// explicit constructor arguments -- **not** `ParamDesc` parameters and not
/// a second schema.
///
/// No `Default` impl: there is no honest default scratch base for a
/// library. A caller (the CLI) supplies one -- repo-relative
/// `.scratch/` for `focusforge-cli`.
///
/// `#[derive(Clone)]` only, with a manual `Debug`: `host` carries trait
/// objects (`HostSources`) that do not implement `Debug`, the same
/// treatment `ParamDesc` gives its own hooks.
#[derive(Clone)]
pub struct TileSchedulerOptions {
    pub tile_size: u32,
    pub levels: u32,
    /// The method's reach beyond the pyramid margin (`TileSupport::reach_px`).
    pub reach_px: u32,
    /// The method's own live heap per pixel of a read rect
    /// (`StackAlgorithm::working_bytes_per_pixel`), counted in each tile's
    /// accounted bytes. 0 for a consumer that holds nothing of its own.
    pub working_bytes_per_pixel: u64,
    pub budget: HostBudget,
    pub host: HostSources,
    pub scratch_base: PathBuf,
}

impl std::fmt::Debug for TileSchedulerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TileSchedulerOptions")
            .field("tile_size", &self.tile_size)
            .field("levels", &self.levels)
            .field("reach_px", &self.reach_px)
            .field("working_bytes_per_pixel", &self.working_bytes_per_pixel)
            .field("budget", &self.budget)
            .field("host", &"...")
            .field("scratch_base", &self.scratch_base)
            .finish()
    }
}

impl TileSchedulerOptions {
    /// The adaptive path: the budget is derived from
    /// [`crate::host::snapshot`] (a `OnceLock`, so the probe runs once per
    /// process) and reports `Provenance::Host`/`Provenance::HostFallback`
    /// accordingly.
    pub fn new(scratch_base: impl Into<PathBuf>) -> Self {
        TileSchedulerOptions {
            tile_size: DEFAULT_TILE_SIZE,
            levels: DEFAULT_LEVELS,
            reach_px: 0,
            working_bytes_per_pixel: 0,
            budget: HostBudget::host_derived(&crate::host::snapshot()),
            host: HostSources::default(),
            scratch_base: scratch_base.into(),
        }
    }

    /// A caller-stated budget in bytes: never probes, never arms the
    /// runtime back-off, and floors at 1 tile rather than refusing.
    /// What every existing test site uses.
    #[cfg(feature = "test-algorithms")]
    pub fn explicit_budget(scratch_base: impl Into<PathBuf>, max_bytes_in_flight: u64) -> Self {
        TileSchedulerOptions {
            tile_size: DEFAULT_TILE_SIZE,
            levels: DEFAULT_LEVELS,
            reach_px: 0,
            working_bytes_per_pixel: 0,
            budget: HostBudget::explicit(max_bytes_in_flight),
            host: HostSources::default(),
            scratch_base: scratch_base.into(),
        }
    }

    /// A fabricated [`HostFacts`] in place of a live probe -- the seam a
    /// test uses to substitute a large or a tiny host without touching the
    /// machine actually running the suite.
    #[cfg(feature = "test-algorithms")]
    pub fn with_host_facts(scratch_base: impl Into<PathBuf>, facts: &HostFacts) -> Self {
        TileSchedulerOptions {
            tile_size: DEFAULT_TILE_SIZE,
            levels: DEFAULT_LEVELS,
            reach_px: 0,
            working_bytes_per_pixel: 0,
            budget: HostBudget::host_derived(facts),
            host: HostSources::default(),
            scratch_base: scratch_base.into(),
        }
    }

    /// Plans for a method's `support`: its reach and depth, and its default
    /// tile size in place of [`DEFAULT_TILE_SIZE`]. A caller that states a
    /// tile size sets `tile_size` afterwards.
    pub fn apply_support(&mut self, support: TileSupport) {
        self.levels = support.decimation_levels;
        self.reach_px = support.reach_px;
        self.tile_size = support.default_tile_size();
    }

    /// The tile size used when none is stated: the largest candidate of
    /// `TileSupport::grid_sizes` up to `cap` that keeps at least the default's
    /// workers (`min(in-flight limit, planned tiles)`), plans at least twice as
    /// many tiles as its in-flight limit, keeps `tile_bytes(s)` times that limit
    /// within the budget (its floor of one is no escape) and passes
    /// `fits_device(s)`; else the method's default.
    pub fn derived_tile_size(
        &self,
        frame: (u32, u32),
        threads: usize,
        cap: u32,
        tile_bytes: impl Fn(u32) -> u64,
        fits_device: impl Fn(u32) -> bool,
    ) -> u32 {
        let support = self.support();
        let default = support.default_tile_size();
        let budget = self.budget.bytes();
        // (in-flight limit, planned tiles, accounted bytes) at `size`.
        let shape = |size: u32| {
            let tiles = TilePlan::new(frame.0, frame.1, size, support).ok()?.len();
            let bytes = tile_bytes(size);
            Some((in_flight_for_budget(bytes, budget, threads).0, tiles, bytes))
        };
        let Some((flight, tiles, _)) = shape(default) else {
            return default;
        };
        let baseline = flight.min(tiles);
        support
            .grid_sizes(frame.0.max(frame.1), cap)
            .skip(1)
            .filter(|&size| {
                let Some((flight, tiles, bytes)) = shape(size) else {
                    return false;
                };
                flight.min(tiles) >= baseline
                    && tiles as u64 >= 2 * flight as u64
                    && bytes.saturating_mul(flight as u64) <= budget
                    && fits_device(size)
            })
            .last()
            .unwrap_or(default)
    }

    /// The tile size used when none is stated and a device runs the tiles: the
    /// largest candidate of `TileSupport::grid_sizes` up to `cap` at which
    /// `device_tiles(s)` (the tiles the device holds at once) is at least 2, the
    /// plan has at least 4 tiles and two host tiles of `tile_bytes(s)` fit the
    /// host budget; else the method's default. With `workers` of `Some(threads)`
    /// the candidate also keeps the default size's tile concurrency,
    /// `min(device_tiles, planned tiles, threads)`, for a run whose tiles are
    /// bound by host-side work per tile. With `None` the host's thread count
    /// does not enter.
    pub fn device_derived_tile_size(
        &self,
        frame: (u32, u32),
        cap: u32,
        workers: Option<usize>,
        tile_bytes: impl Fn(u32) -> u64,
        device_tiles: impl Fn(u32) -> usize,
    ) -> u32 {
        let support = self.support();
        let default = support.default_tile_size();
        let budget = self.budget.bytes();
        let concurrency = |size: u32, threads: usize| {
            TilePlan::new(frame.0, frame.1, size, support)
                .map_or(0, |plan| plan.len().min(device_tiles(size)).min(threads))
        };
        support
            .grid_sizes(frame.0.max(frame.1), cap)
            .skip(1)
            .filter(|&size| {
                device_tiles(size) >= 2
                    && tile_bytes(size).saturating_mul(2) <= budget
                    && TilePlan::new(frame.0, frame.1, size, support)
                        .is_ok_and(|plan| plan.len() >= 4)
                    && workers.is_none_or(|threads| {
                        concurrency(size, threads) >= concurrency(default, threads)
                    })
            })
            .last()
            .unwrap_or(default)
    }

    pub(crate) fn support(&self) -> TileSupport {
        TileSupport {
            reach_px: self.reach_px,
            decimation_levels: self.levels,
        }
    }

    /// The largest read rect a run plans over a `frame`-sized stack: the tile
    /// size, never beyond the frame.
    pub(crate) fn read_extent(&self, frame: (u32, u32)) -> (u32, u32) {
        (self.tile_size.min(frame.0), self.tile_size.min(frame.1))
    }

    /// Bytes one in-flight tile is accounted at over `frame`-sized frames of
    /// `samples_per_pixel` samples: the frame tile, its coverage mask, the
    /// method's working bytes and `reader`'s per-read scratch.
    pub fn tile_bytes(
        &self,
        reader: &dyn TileReader,
        frame: (u32, u32),
        samples_per_pixel: u32,
    ) -> u64 {
        let (width, height) = self.read_extent(frame);
        bytes_per_tile(
            width,
            height,
            samples_per_pixel,
            reader.sample_format().bytes(),
            self.working_bytes_per_pixel,
        ) + reader.read_scratch_bytes(width, height)
    }
}

/// The number of tiles the host's cores can work on at once, the cap on a
/// run's in-flight limit.
pub(crate) fn pool_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// The order a run hands `tiles` to the pool, starting at the image centre.
/// With the whole stack in the file cache (`stack_cached`) it runs square
/// rings of tiles outward, plan order within a ring. Otherwise it runs whole
/// tile rows, the middle row first, so the tiles of a row share their reads.
///
/// When `band_columns` is narrower than the plan it walks vertical bands of
/// that many tile columns instead, band by band, row by row within a band, so
/// a tile's vertical neighbour starts that many tiles after it and its shared
/// pages are still cached. Columns and rows are ranked over the whole `plan`,
/// so a resume subset keeps the same order.
fn dispatch_order<'a>(
    plan: &TilePlan,
    tiles: &'a [PlannedTile],
    band_columns: Option<usize>,
    stack_cached: bool,
) -> Vec<&'a PlannedTile> {
    let origins = |axis: fn(&PlannedTile) -> u32| {
        let mut origins: Vec<u32> = plan.tiles().iter().map(axis).collect();
        origins.sort_unstable();
        origins.dedup();
        origins
    };
    let columns = origins(|t| t.interior().x);
    let rows = origins(|t| t.interior().y);
    let rank = |origins: &[u32], origin: u32| {
        origins
            .binary_search(&origin)
            .expect("a tile's origin is one of the plan's")
    };

    let mut order: Vec<&PlannedTile> = tiles.iter().collect();
    match band_columns {
        Some(width) if width < columns.len() => order.sort_by_key(|tile| {
            let band = rank(&columns, tile.interior().x) / width.max(1);
            (band, tile.interior().y, tile.interior().x)
        }),
        // Twice the distance from the middle rank, so an even tile count has
        // an integer centre too. The sort is stable.
        _ => order.sort_by_key(|tile| {
            let dx = (2 * rank(&columns, tile.interior().x)).abs_diff(columns.len() - 1);
            let dy = (2 * rank(&rows, tile.interior().y)).abs_diff(rows.len() - 1);
            if stack_cached {
                (dx.max(dy), 0, 0)
            } else {
                (dy, tile.interior().y, tile.interior().x)
            }
        }),
    }
    order
}

/// What one [`TileScheduler::run`] call measured and produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileRunReport {
    pub tiles: usize,
    pub frame_tiles_read: usize,
    pub in_flight_limit: usize,
    /// The width, in tile columns, of the vertical bands tiles were admitted
    /// in. Tiles start at the image centre instead when this is `None` or
    /// covers every column.
    pub band_columns: Option<usize>,
    pub peak_in_flight: usize,
    /// The budget's byte value, as reported by `HostBudget::bytes()` at
    /// construction.
    pub max_bytes_in_flight: u64,
    /// Where that budget came from.
    pub budget_provenance: Provenance,
    /// The admission limit in force at the end of the run -- equal to
    /// `in_flight_limit` unless the runtime back-off shrunk it.
    pub final_in_flight_limit: usize,
}

/// What one [`TileScheduler::run_tiles_controlled`] call measured, produced,
/// and -- unlike [`TileRunReport`] alone -- whether it stopped before every
/// submitted tile ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlledRun {
    /// `report.tiles` is the count of tiles *submitted* to this call, not
    /// necessarily the count that ran: on a stopped run (see `stopped`) the
    /// two can differ.
    pub report: TileRunReport,
    /// `true` if [`TileControl::should_stop`] ended this call before every
    /// submitted tile ran.
    pub stopped: bool,
    /// The sorted [`PlannedTile::index`] values that finished in this call.
    pub completed: Vec<usize>,
}

/// Internal short-circuit sentinel for
/// [`TileScheduler::run_tiles_controlled`]'s `try_for_each_init`. Never a
/// [`TileError`] variant -- every one of that type's variants already means
/// failure; a `Cancelled` variant there would make every existing `match` on
/// `TileError` read a user's pause as a broken run.
///
/// `Failed` carries no payload: `TileError` is not `Clone` (it wraps
/// `std::io::Error` and `rayon::ThreadPoolBuildError`, neither of which is),
/// so the first genuine error this run observes is recorded once in a
/// side-channel `Mutex<Option<TileError>>` instead and consulted
/// unconditionally after the loop -- a duplicate `TileError` payload here
/// would be redundant even if carrying one were possible. rayon 1.12.0 does
/// not specify which of several parallel errors `try_for_each_init` returns,
/// so that side channel, not this enum's payload, is what makes "a stop
/// never masks a real error" true.
enum RunStop {
    /// [`TileControl::should_stop`] returned `true`.
    Requested,
    /// A tile's own work failed; the real [`TileError`] lives in the run's
    /// `first_error` mutex.
    Failed,
}

/// Bytes one in-flight tile is accounted at, for a `width x height` read rect
/// at `samples_per_pixel` samples, `u16` (2 bytes) each: the frame tile being
/// fused, its coverage mask (1 byte per pixel) and the method's own
/// `working_bytes_per_pixel`. The frame count does not enter: frames are read
/// one at a time into the same buffer.
///
/// The caller passes the **outer** tile size clamped to the frame.
/// [`TilePlan::new`] derives `raw_interior = tile_size - 2 * margin`, then
/// gives each tile a read rect of `interior + margin` on every side -- so
/// the read rect reconstitutes `tile_size` and never exceeds it. A margin
/// term added here would be counting the same margin twice.
///
/// A trailing remainder smaller than the margin is absorbed into the
/// previous stride, and that stride is terminal: the frame edge clamps its
/// far side, so its read rect stays within `tile_size` too
/// (`tile::plan::tests::read_rects_never_exceed_the_tile_size`). Measured
/// over the reference partition (8192x5464, tile 512, 5 levels) the largest
/// read rect is exactly 512x512.
fn bytes_per_tile(
    width: u32,
    height: u32,
    samples_per_pixel: u32,
    sample_bytes: u64,
    working_bytes_per_pixel: u64,
) -> u64 {
    let pixels = width as u64 * height as u64;
    pixels * (samples_per_pixel as u64 * sample_bytes + 1 + working_bytes_per_pixel)
}

/// Where a run's tile size came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TileSizeSource {
    /// The caller stated it, and the device accepts the tile it plans.
    Stated,
    /// The caller stated a size whose tile the device cannot take; the
    /// device's largest is used.
    DeviceCap,
    /// Derived from the host's memory budget and thread count.
    ThreadBudget,
    /// Derived from the device's budget.
    DeviceBudget,
}

/// The term that set the initial in-flight limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InFlightBound {
    /// The memory budget allowed fewer tiles than the pool has threads, or no
    /// whole tile (the limit then floors at 1). A tie with the thread count
    /// reports this bound.
    HostBudget,
    /// The pool's thread count: the budget would have allowed more tiles.
    ThreadCap,
}

/// The pure arithmetic behind the budget: how many tiles can be live at
/// once under `max_bytes_in_flight`, floored at 1 (never 0, so a budget
/// smaller than one tile still makes forward progress) and capped at
/// `available_parallelism` (never more workers than the host has, and never
/// scaling with it either -- the cap is a ceiling, not a target), with the
/// term that set it.
///
/// `pub(crate)`, not private: `crate::tile::budget::HostBudgetGate` calls
/// this directly to compute its own initial limit.
pub(crate) fn in_flight_for_budget(
    bytes_per_tile: u64,
    max_bytes_in_flight: u64,
    available_parallelism: usize,
) -> (usize, InFlightBound) {
    let available_parallelism = available_parallelism.max(1);
    if bytes_per_tile == 0 {
        return (available_parallelism, InFlightBound::ThreadCap);
    }
    let by_budget = max_bytes_in_flight / bytes_per_tile;
    if by_budget <= available_parallelism as u64 {
        (by_budget.max(1) as usize, InFlightBound::HostBudget)
    } else {
        (available_parallelism, InFlightBound::ThreadCap)
    }
}

/// The out-of-core tile scheduler. Typed on `&dyn TileReader`, never on a
/// concrete reader: this is what lets a test drive it from an in-memory
/// reader and lets a warping reader slot in without touching this
/// module.
pub struct TileScheduler<'a> {
    reader: &'a dyn TileReader,
    frame_count: usize,
    samples_per_pixel: u32,
    plan: TilePlan,
    scratch_base: PathBuf,
    pool_threads: usize,
    bytes_per_tile: u64,
    page_cache_bytes_per_tile: u64,
    stack_cached: bool,
    budget: HostBudget,
    gate: HostBudgetGate,
}

impl<'a> TileScheduler<'a> {
    /// `samples_per_pixel` is a separate argument, not a `StackContext`
    /// field: `StackContext::new` takes three arguments, and `TileReader`
    /// exposes no geometry of its own. A value that disagrees with the reader
    /// surfaces on the first tile as that reader's own error, wrapped in
    /// [`TileError::Consumer`].
    pub fn new(
        reader: &'a dyn TileReader,
        stack: StackContext,
        samples_per_pixel: u32,
        options: &TileSchedulerOptions,
    ) -> Result<Self, TileError> {
        let plan = TilePlan::new(
            stack.width,
            stack.height,
            options.tile_size,
            options.support(),
        )?;
        let pool_threads = pool_threads();
        let (read_width, read_height) = options.read_extent((stack.width, stack.height));
        let bytes = options.tile_bytes(reader, (stack.width, stack.height), samples_per_pixel);

        if options.budget.refuses_below_one_tile() && bytes > 0 && options.budget.bytes() < bytes {
            return Err(TileError::HostMemoryTooSmall {
                budget_bytes: options.budget.bytes(),
                bytes_per_tile: bytes,
                tile_size: options.tile_size,
            });
        }

        let working_set = reader
            .read_page_cache_bytes(read_width, read_height)
            .saturating_mul(stack.frame_count as u64);
        let gate = HostBudgetGate::new(
            options.budget,
            bytes,
            working_set,
            pool_threads,
            options.host.clone(),
        );
        let stack_bytes = [
            u64::from(stack.width),
            u64::from(stack.height),
            u64::from(samples_per_pixel),
            reader.sample_format().bytes(),
            stack.frame_count as u64,
        ]
        .into_iter()
        .fold(1u64, u64::saturating_mul);
        let stack_cached = gate.cache_holds(stack_bytes);

        Ok(TileScheduler {
            reader,
            frame_count: stack.frame_count,
            samples_per_pixel,
            plan,
            scratch_base: options.scratch_base.clone(),
            pool_threads,
            bytes_per_tile: bytes,
            page_cache_bytes_per_tile: working_set,
            stack_cached,
            budget: options.budget,
            gate,
        })
    }

    pub fn plan(&self) -> &TilePlan {
        &self.plan
    }

    /// The number of tiles the scheduler allows to be in flight at once at
    /// the start of a run, derived from the memory budget alone at
    /// construction. The runtime back-off may shrink the *actual* admission
    /// limit during a run -- see `TileRunReport::final_in_flight_limit`.
    pub fn in_flight_limit(&self) -> usize {
        self.gate.initial_limit()
    }

    /// The term that set [`Self::in_flight_limit`] before the floor of 1.
    pub fn in_flight_bound(&self) -> InFlightBound {
        self.gate.initial_bound()
    }

    /// The width, in tile columns, of the vertical bands a run admits tiles
    /// in: how many tiles' page-cache working sets the host's memory limit
    /// holds. `None` when the reader reports no working set or the host
    /// facts are unavailable. Tiles start at the image centre when this
    /// is `None` or covers every column.
    pub fn band_columns(&self) -> Option<usize> {
        self.gate.band_columns()
    }

    /// The file-cache bytes one tile's reads keep hot across all frames,
    /// which sizes [`Self::band_columns`]; `None` when the reader reports
    /// none.
    pub fn page_cache_bytes_per_tile(&self) -> Option<u64> {
        (self.page_cache_bytes_per_tile > 0).then_some(self.page_cache_bytes_per_tile)
    }

    /// The bytes one in-flight tile is accounted at: one frame tile, its
    /// coverage mask, the method's working bytes and the reader's per-read
    /// scratch.
    pub fn bytes_per_tile(&self) -> u64 {
        self.bytes_per_tile
    }

    /// The rayon pool's own thread count -- `available_parallelism()`,
    /// independent of the memory budget.
    #[cfg(feature = "test-algorithms")]
    pub fn pool_threads(&self) -> usize {
        self.pool_threads
    }

    /// The memory budget this scheduler was built with.
    pub fn budget(&self) -> HostBudget {
        self.budget
    }

    /// The admission gate's current permit ceiling. Starts equal to
    /// [`Self::in_flight_limit`]; a caller that never runs anything through
    /// this scheduler's own runtime back-off will always see the two equal.
    pub fn final_in_flight_limit(&self) -> usize {
        self.gate.limit()
    }

    /// Runs every tile of this scheduler's plan.
    pub fn run(&self, consumer: &dyn TileConsumer) -> Result<TileRunReport, TileError> {
        self.run_tiles_controlled(self.plan.tiles(), consumer, &NoControl)
            .map(|controlled| controlled.report)
    }

    /// Runs exactly `tiles` (a subset of, or all of, `self.plan().tiles()`):
    /// the per-tile loop, with a control check as the very first statement of
    /// the per-tile closure (before `live.fetch_add`, so a skipped unit never
    /// counts as in flight and never perturbs `peak_in_flight`), and
    /// per-index completion bookkeeping so a caller can resume from exactly
    /// the tiles this call did not finish. [`run`](Self::run) delegates here
    /// with [`NoControl`] and `core::job::Job::run` with its own control, so
    /// output is byte-identical with and without the engine.
    ///
    /// A consumer answering [`TileConsumer::supplies_own_pixels`] `true`
    /// short-circuits the host read loop: it is handed a
    /// [`TileJob::without_frame_tiles`] and the run's `frame_tiles_read`
    /// stays at 0. Completion bookkeeping is unaffected -- such a tile is
    /// marked complete and reported through [`TileControl::unit_completed`]
    /// exactly like a normally-read one, so pause/resume behaves the same on
    /// either path.
    ///
    /// # The pause bound
    ///
    /// Once a [`TileControl::should_stop`] implementation starts returning
    /// `true`, every worker checks it immediately after acquiring its
    /// admission permit and before starting work, so at most
    /// `self.in_flight_limit()` permits already held when the request is
    /// observed can each finish the one unit admitted under it. **At most
    /// `in_flight_limit` further units complete** after
    /// a stop is requested -- exactly at most 1 when `max_bytes_in_flight =
    /// 1` pins the admission gate to a single permit via the floor in
    /// `in_flight_for_budget`. This bound rests on our own check, not on
    /// rayon's short-circuit, which is documented as best-effort rather
    /// than a guaranteed immediate stop (rayon 1.12.0 --
    /// <https://docs.rs/rayon/1.12.0/rayon/iter/trait.ParallelIterator.html#method.try_for_each_init>).
    pub fn run_tiles_controlled(
        &self,
        tiles: &[PlannedTile],
        consumer: &dyn TileConsumer,
        control: &dyn TileControl,
    ) -> Result<ControlledRun, TileError> {
        let supplies_own_pixels = consumer.supplies_own_pixels();

        let scratch = ScratchDir::create_in(&self.scratch_base)?;
        let scratch_path = scratch.path().to_path_buf();

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(self.pool_threads)
            .thread_name(|i| format!("focusforge-tile-{i}"))
            .panic_handler(crate::pool::log_worker_panic)
            .build()
            .map_err(|source| TileError::ThreadPool { source })?;

        let live = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let frame_tiles_read = AtomicUsize::new(0);
        // Completed units are recorded by index, not merely counted: rayon
        // finishes tiles out of order, so "the first N" is never the set
        // that actually ran. Sized to the
        // *whole plan*, not just this call's `tiles`, so a resume's index
        // set stays meaningful against `self.plan()`.
        let completed: Vec<AtomicBool> = (0..self.plan.len())
            .map(|_| AtomicBool::new(false))
            .collect();
        // A stop must never mask a real error: the first genuine failure this run observes, independent of
        // whichever closure's return value `try_for_each_init` itself ends
        // up propagating.
        let first_error: Mutex<Option<TileError>> = Mutex::new(None);

        let frame_count = self.frame_count;
        let spp = self.samples_per_pixel;
        let reader = self.reader;
        let gate = &self.gate;

        // Span context does not cross onto a pool thread by itself: the
        // caller's span is captured here and each tile span is parented to
        // it explicitly, so an event raised inside a tile's closure still
        // names the run it belongs to.
        let parent = tracing::Span::current();

        let order = dispatch_order(
            &self.plan,
            tiles,
            self.gate.band_columns(),
            self.stack_cached,
        );

        let install_result: Result<(), RunStop> = pool.install(|| {
            order.into_iter().par_bridge().try_for_each(
                |planned: &PlannedTile| -> Result<(), RunStop> {
                    // The budget admission permit is acquired first, above
                    // the control check below: the rayon pool's own thread
                    // count is independent of the budget (`pool_threads` is
                    // `available_parallelism()` unconditionally), so a stop
                    // check that ran *before* admission would let every pool
                    // thread past it before any of them blocks on the gate --
                    // silently widening the pause bound documented on
                    // `run_tiles_controlled` from `in_flight_limit` to
                    // `pool_threads`. Acquiring first keeps admission itself
                    // the bound: at most one further unit per outstanding
                    // permit completes after a stop is requested.
                    //
                    // Nothing below re-enters a rayon pool while the permit
                    // is held: a worker that waited on a fan-out would run
                    // another tile's job, parked in `acquire` for this
                    // permit.
                    let _permit = gate.acquire(control);

                    // The control check is the first statement after
                    // admission, above `live.fetch_add` below, so a skipped
                    // unit never counts as in flight.
                    if control.should_stop() {
                        return Err(RunStop::Requested);
                    }

                    // One span per tile, never per pixel: the finest
                    // granularity anything in this loop may cost.
                    let tile_span = tracing::debug_span!(
                        parent: &parent,
                        "tile",
                        index = planned.index(),
                        rect = ?planned.interior()
                    );
                    let _tile = tile_span.enter();
                    let _tile_total = measurement_scope("fusion_tile");

                    let cur = live.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(cur, Ordering::SeqCst);

                    let outcome = (|| -> Result<(), TileError> {
                        let read_rect = planned.read();

                        if supplies_own_pixels {
                            let job = TileJob::without_frame_tiles(planned, &scratch_path);
                            let _consume = measurement_scope("fusion_consume");
                            return consumer
                                .consume(&job)
                                .map_err(|source| TileError::Consumer {
                                    rect: planned.interior(),
                                    source,
                                });
                        }

                        let ctx = TileCtx::on_demand(read_rect, frame_count, spp, reader)
                            .warp_within(planned.cone());
                        let job = TileJob::new(planned, ctx, &scratch_path);
                        let _consume = measurement_scope("fusion_consume");
                        let consumed = consumer.consume(&job);
                        frame_tiles_read.fetch_add(job.ctx().frames_read(), Ordering::Relaxed);
                        consumed.map_err(|source| TileError::Consumer {
                            rect: planned.interior(),
                            source,
                        })
                    })();

                    live.fetch_sub(1, Ordering::SeqCst);

                    match outcome {
                        Ok(()) => {
                            completed[planned.index()].store(true, Ordering::SeqCst);
                            // Per-unit, on the worker that ran it: this is
                            // what makes a polled `JobProgress` advance
                            // during the run instead of only when the
                            // segment ends.
                            control.unit_completed(planned);
                            tracing::debug!("tile complete");
                            Ok(())
                        }
                        Err(e) => {
                            let mut guard = first_error.lock().unwrap();
                            if guard.is_none() {
                                *guard = Some(e);
                            }
                            Err(RunStop::Failed)
                        }
                    }
                },
            )
        });

        // A recorded genuine error always wins over a mere stop request.
        if let Some(err) = first_error.into_inner().unwrap() {
            return Err(err);
        }

        let stopped = match install_result {
            Ok(()) => false,
            Err(RunStop::Requested) => true,
            Err(RunStop::Failed) => {
                unreachable!(
                    "RunStop::Failed is only ever returned after recording the real error, \
                     and that recorded error already returned above"
                )
            }
        };

        let completed_indices: Vec<usize> = completed
            .iter()
            .enumerate()
            .filter_map(|(index, done)| done.load(Ordering::SeqCst).then_some(index))
            .collect();

        Ok(ControlledRun {
            report: TileRunReport {
                tiles: tiles.len(),
                frame_tiles_read: frame_tiles_read.load(Ordering::Relaxed),
                in_flight_limit: self.gate.initial_limit(),
                band_columns: self.gate.band_columns(),
                peak_in_flight: peak.load(Ordering::SeqCst),
                max_bytes_in_flight: self.budget.bytes(),
                budget_provenance: self.budget.provenance(),
                final_in_flight_limit: self.gate.limit(),
            },
            stopped,
            completed: completed_indices,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::TiffStack;

    fn _assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn tiff_stack_and_tile_reader_are_send_and_sync() {
        _assert_send_sync::<TiffStack>();
        _assert_send_sync::<&dyn TileReader>();
    }

    #[test]
    fn budget_arithmetic_at_the_reference_scale() {
        // 512x512 read rects, 3 samples/pixel, u16, plus one mask byte per
        // pixel: 7 B/px for the frame tile, whatever the frame count.
        let bytes = bytes_per_tile(512, 512, 3, 2, 0);
        assert_eq!(bytes, 1_835_008);
        // A method holding 70 B/px more floors a 1 GiB budget to 53 tiles.
        let (in_flight, _) =
            in_flight_for_budget(bytes_per_tile(512, 512, 3, 2, 70), 1u64 << 30, 64);
        assert_eq!(in_flight, 53);
        assert_eq!(in_flight_for_budget(bytes, 1u64 << 30, 32).0, 32);
    }

    #[test]
    fn budget_below_one_tile_floors_at_one_never_zero() {
        let bytes = bytes_per_tile(512, 512, 3, 2, 0);
        let (in_flight, _) = in_flight_for_budget(bytes, 1, 32);
        assert_eq!(in_flight, 1);
    }

    #[test]
    fn in_flight_never_exceeds_available_parallelism() {
        // A tiny tile (so the budget alone would allow hundreds live)
        // must still be capped by the host's reported parallelism.
        let bytes = bytes_per_tile(4, 4, 1, 2, 0);
        let (in_flight, _) = in_flight_for_budget(bytes, u64::MAX, 4);
        assert_eq!(in_flight, 4);
    }

    #[test]
    fn in_flight_bound_names_the_term_that_set_the_limit() {
        use InFlightBound::{HostBudget as Budget, ThreadCap as Threads};
        // (bytes per tile, budget, threads, limit, bound)
        for (bytes, budget, threads, limit, bound) in [
            (1_000, 5_500, 32, 5, Budget),
            (1_000, 1u64 << 30, 32, 32, Threads),
            (1_000, 4_000, 4, 4, Budget),
            (1_000, 3_999, 4, 3, Budget),
            (1_000, 4_000_000, 4, 4, Threads),
            (1_000, 1, 32, 1, Budget),
            (1_000, 0, 1, 1, Budget),
            (0, 1, 8, 8, Threads),
            (0, u64::MAX, 0, 1, Threads),
        ] {
            assert_eq!(
                in_flight_for_budget(bytes, budget, threads),
                (limit, bound),
                "{bytes} B/tile, {budget} B, {threads} threads"
            );
        }
        let bytes = bytes_per_tile(512, 512, 3, 2, 70);
        assert_eq!(
            in_flight_for_budget(bytes, 1u64 << 30, 64),
            (53, Budget),
            "reference scale"
        );
    }

    #[test]
    fn derived_tile_size_respects_both_budgets() {
        const WORKING: u64 = 70;
        const GIB: u64 = 1 << 30;
        let support = TileSupport {
            reach_px: 160,
            decimation_levels: 5,
        };
        let (default, step) = (support.default_tile_size(), 64);
        assert_eq!(default, 704);
        let tile_bytes = |frame: (u32, u32)| {
            move |size: u32| {
                let (w, h) = (size.min(frame.0), size.min(frame.1));
                bytes_per_tile(w, h, 3, 2, WORKING)
            }
        };
        let mut options = TileSchedulerOptions::explicit_budget(".scratch", 0);
        options.apply_support(support);
        options.working_bytes_per_pixel = WORKING;

        for threads in [2usize, 32] {
            for budget in [1_000_000, 64 << 20, 2 * GIB, 20 * GIB] {
                for frame in [(512, 512), (1500, 1600), (8094, 5405)] {
                    for cap in [u32::MAX, 1182] {
                        for device_limit in [u32::MAX, 900] {
                            options.budget = HostBudget::explicit(budget);
                            let bytes = tile_bytes(frame);
                            let derived =
                                options.derived_tile_size(frame, threads, cap, bytes, |size| {
                                    size <= device_limit
                                });
                            let case = format!(
                                "{threads} threads, {budget} B, {frame:?}, cap {cap}, \
                                 device {device_limit}: {derived}"
                            );
                            let upper = cap.min(frame.0.max(frame.1).next_multiple_of(step));
                            let shape = |size: u32| {
                                let tiles = TilePlan::new(frame.0, frame.1, size, support)
                                    .unwrap()
                                    .len();
                                let flight = in_flight_for_budget(bytes(size), budget, threads).0;
                                (tiles, flight)
                            };
                            let (base_tiles, base_flight) = shape(default);
                            let qualifies = |size: u32| {
                                let (tiles, flight) = shape(size);
                                flight.min(tiles) >= base_flight.min(base_tiles)
                                    && tiles >= 2 * flight
                                    && bytes(size) * flight as u64 <= budget
                                    && size <= device_limit
                            };
                            assert!(derived >= default, "{case}");
                            assert!(derived <= cap.max(default), "{case}");
                            assert_eq!((derived - default) % step, 0, "{case}");
                            assert!(derived == default || derived <= upper, "{case}");
                            assert!(derived == default || qualifies(derived), "{case}");
                            for larger in (derived + step..=upper).step_by(step as usize) {
                                assert!(!qualifies(larger), "{larger} qualifies: {case}");
                            }
                        }
                    }
                }
            }
        }

        let mut derive = |threads, budget, frame, cap| {
            options.budget = HostBudget::explicit(budget);
            options.derived_tile_size(frame, threads, cap, tile_bytes(frame), |_| true)
        };
        let large = (8094, 5405);
        assert_eq!(derive(32, 20 * GIB, large, 1182), 1152);
        assert_eq!(derive(32, 20 * GIB, large, u32::MAX), 1152, "not 1536");
        assert_eq!(derive(32, 1, large, u32::MAX), 704, "below one tile");
        assert_eq!(derive(32, 20 * GIB, (512, 512), u32::MAX), 704, "one tile");
    }

    #[test]
    fn device_derived_tile_size_is_the_largest_size_the_device_and_host_hold() {
        const WORKING: u64 = 70;
        const GIB: u64 = 1 << 30;
        let support = TileSupport {
            reach_px: 160,
            decimation_levels: 5,
        };
        let (default, step) = (support.default_tile_size(), 64);
        let mut options = TileSchedulerOptions::explicit_budget(".scratch", 0);
        options.apply_support(support);
        options.working_bytes_per_pixel = WORKING;
        let tile_bytes = |frame: (u32, u32)| {
            move |size: u32| bytes_per_tile(size.min(frame.0), size.min(frame.1), 3, 2, WORKING)
        };
        // The device holds `budget / tile_bytes` tiles, whatever the thread count.
        let device_tiles = |frame: (u32, u32), budget: u64| {
            let bytes = tile_bytes(frame);
            move |size: u32| (budget / bytes(size)) as usize
        };

        let mut lowered = false;
        for frame in [(8192, 5464), (3000, 2000)] {
            for device in [GIB, 12 * GIB] {
                for host in [3 * GIB, 64 * GIB] {
                    options.budget = HostBudget::explicit(host);
                    let bytes = tile_bytes(frame);
                    let held = device_tiles(frame, device);
                    // The tiles running at once at `size` on `workers` threads.
                    let concurrency = |size: u32, workers: usize| {
                        TilePlan::new(frame.0, frame.1, size, support)
                            .map_or(0, |plan| plan.len().min(held(size)).min(workers))
                    };
                    let mut previous = 0;
                    // Each arm asks less of the plan than the one before.
                    for workers in [Some(32), Some(8), None] {
                        let derived =
                            options.device_derived_tile_size(frame, 3344, workers, bytes, held);
                        let case = format!(
                            "{frame:?}, device {device} B, host {host} B, {workers:?}: {derived}"
                        );
                        let qualifies = |size: u32| {
                            TilePlan::new(frame.0, frame.1, size, support)
                                .is_ok_and(|plan| plan.len() >= 4)
                                && held(size) >= 2
                                && 2 * bytes(size) <= host
                                && workers
                                    .is_none_or(|t| concurrency(size, t) >= concurrency(default, t))
                        };
                        assert!(derived >= default && derived <= 3344, "{case}");
                        assert_eq!((derived - default) % step, 0, "{case}");
                        assert!(derived == default || qualifies(derived), "{case}");
                        let upper = 3344.min(frame.0.max(frame.1).next_multiple_of(step));
                        for larger in (derived + step..=upper).step_by(step as usize) {
                            assert!(!qualifies(larger), "{larger} qualifies: {case}");
                        }
                        assert!(derived >= previous, "fewer workers plan no smaller: {case}");
                        previous = derived;
                    }
                    lowered |= options.device_derived_tile_size(frame, 3344, Some(32), bytes, held)
                        < options.device_derived_tile_size(frame, 3344, None, bytes, held);
                }
            }
        }
        assert!(lowered, "32 workers lower the size in at least one case");

        let large = (8192, 5464);
        options.budget = HostBudget::explicit(64 * GIB);
        let at = |options: &TileSchedulerOptions, device_tiles: &dyn Fn(u32) -> usize, cap| {
            options.device_derived_tile_size(large, cap, None, tile_bytes(large), device_tiles)
        };
        let gib = device_tiles(large, GIB);
        assert_eq!(at(&options, &gib, u32::MAX), 2624);
        assert_eq!(at(&options, &gib, 1536), 1536, "the cap binds");
        assert!(at(&options, &device_tiles(large, 12 * GIB), u32::MAX) > 2624);
        assert_eq!(
            at(&options, &|_| 1, u32::MAX),
            default,
            "a device that holds one tile keeps the default"
        );
        options.budget = HostBudget::explicit(1);
        assert_eq!(
            at(&options, &gib, u32::MAX),
            default,
            "two host tiles never fit"
        );
    }

    #[test]
    fn in_flight_bound_is_the_same_with_and_without_a_working_set() {
        for (budget, threads, bound) in [
            (5_500, 8, InFlightBound::HostBudget),
            (50_000, 8, InFlightBound::ThreadCap),
        ] {
            for working_set in [0, 4_000] {
                let gate = HostBudgetGate::new(
                    HostBudget::explicit(budget),
                    1_000,
                    working_set,
                    threads,
                    HostSources::default(),
                );
                assert_eq!(gate.initial_bound(), bound, "{budget} B, set {working_set}");
                assert_eq!(
                    (gate.initial_limit(), gate.initial_bound()),
                    in_flight_for_budget(1_000, budget, threads)
                );
            }
        }
    }

    /// 7 columns by 3 rows of 64 px tiles, indices row-major.
    fn seven_column_plan() -> TilePlan {
        TilePlan::new(7 * 64, 3 * 64, 64, 0).unwrap()
    }

    fn order(plan: &TilePlan, tiles: &[PlannedTile], band_columns: Option<usize>) -> Vec<usize> {
        order_with(plan, tiles, band_columns, true)
    }

    fn order_with(
        plan: &TilePlan,
        tiles: &[PlannedTile],
        band_columns: Option<usize>,
        stack_cached: bool,
    ) -> Vec<usize> {
        dispatch_order(plan, tiles, band_columns, stack_cached)
            .into_iter()
            .map(PlannedTile::index)
            .collect()
    }

    #[test]
    fn dispatch_order_walks_bands_of_the_given_width_row_by_row() {
        let plan = seven_column_plan();
        assert_eq!(
            order(&plan, plan.tiles(), Some(3)),
            [
                0, 1, 2, 7, 8, 9, 14, 15, 16, // columns 0-2
                3, 4, 5, 10, 11, 12, 17, 18, 19, // columns 3-5
                6, 13, 20, // column 6
            ]
        );
        assert_eq!(
            order(&plan, plan.tiles(), Some(1)),
            [
                0, 7, 14, 1, 8, 15, 2, 9, 16, 3, 10, 17, 4, 11, 18, 5, 12, 19, 6, 13, 20
            ]
        );
    }

    #[test]
    fn dispatch_order_runs_rings_outward_without_bands_or_with_one_band() {
        let plan = seven_column_plan();
        let rings = [
            10, // centre
            2, 3, 4, 9, 11, 16, 17, 18, //
            1, 5, 8, 12, 15, 19, //
            0, 6, 7, 13, 14, 20,
        ];
        assert_eq!(order(&plan, plan.tiles(), None), rings);
        assert_eq!(order(&plan, plan.tiles(), Some(7)), rings);
        assert_eq!(order(&plan, plan.tiles(), Some(100)), rings);
    }

    #[test]
    fn dispatch_order_runs_the_middle_row_first_when_the_stack_is_not_cached() {
        let plan = seven_column_plan();
        let rows: Vec<usize> = (7..14).chain(0..7).chain(14..21).collect();
        assert_eq!(order_with(&plan, plan.tiles(), None, false), rows);
        assert_eq!(order_with(&plan, plan.tiles(), Some(7), false), rows);
    }

    #[test]
    fn dispatch_order_of_a_resume_subset_keeps_the_plan_wide_bands() {
        let plan = seven_column_plan();
        let pick = |indices: &[usize]| -> Vec<PlannedTile> {
            plan.tiles()
                .iter()
                .filter(|tile| indices.contains(&tile.index()))
                .copied()
                .collect()
        };
        let subset = pick(&[1, 2, 3, 8, 10, 13]);
        assert_eq!(order(&plan, &subset, Some(3)), [1, 2, 8, 3, 10, 13]);
        // No tile in columns 0-2: columns 3 and 4 still share the second band
        // and column 6 stays in the third.
        let right = pick(&[3, 4, 6, 10, 13]);
        assert_eq!(order(&plan, &right, Some(3)), [3, 4, 10, 6, 13]);
    }
}
