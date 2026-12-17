// SPDX-License-Identifier: GPL-3.0-only

//! The seam `crates/gpu` reaches real pixels through, without `crates/core`
//! taking a `wgpu` dependency. Unconditional -- no feature flag -- because a
//! trait definition costs nothing without an implementor; `crates/gpu` is
//! the only crate that implements [`TileBackend`], behind its own `gpu`
//! feature.
//!
//! Every [`TileBackend`] method takes `&dyn TileReader` plus a rect the
//! *caller* names, never a pre-read [`Tile`](crate::tile::Tile) or a `TileCtx`: a
//! `TileConsumer` can hand a backend a
//! [`crate::align::Transform::source_footprint`]-shaped rect instead of the
//! scheduler's destination read rect, and pull its own pixels. `crates/gpu`
//! owns the shape's only implementor.

use std::any::Any;
use std::sync::{Arc, OnceLock};

use crate::algorithm::{AlgorithmError, StackAlgorithm, TileOutput, TileReader};
use crate::align::warp::WarpedTile;
use crate::align::{AlignError, ECC_BACKEND_MIN_REGION_PX, Transform, TransformSlots};
use crate::params::{ParamValues, Provenance};
use crate::sharp_areas::SHARPNESS_BACKEND_MIN_PIXEL_FRAMES;
use crate::tile::{Rect, SampleFormat, TilePlan};

thread_local! {
    /// How many [`catch_device_call_panic`] scopes this thread is inside.
    static DEVICE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The report the panic hook held back for the innermost such scope.
    static HELD_REPORT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// A panic that unwound out of a device call. Dropping it discards the panic
/// hook's held report; [`DeviceCallPanic::resume`] reports and re-raises it.
pub struct DeviceCallPanic {
    payload: Box<dyn std::any::Any + Send>,
    report: Option<Box<dyn FnOnce()>>,
}

impl DeviceCallPanic {
    /// Prints and records the panic as the hook would have, then re-raises it
    /// with its own payload.
    pub fn resume(self) -> ! {
        if let Some(report) = self.report {
            report();
        }
        std::panic::resume_unwind(self.payload)
    }
}

/// Runs `run`, a call into a graphics device, and returns a panic that
/// unwinds out of it instead of propagating it. A device that was lost
/// panics inside such a call, and only the caller can confirm the loss, after
/// the unwind: it drops the [`DeviceCallPanic`] on a confirmed loss and calls
/// [`DeviceCallPanic::resume`] otherwise. While `run` executes, the panic
/// hook holds its report back through [`defer_panic_report`].
pub fn catch_device_call_panic<R>(run: impl FnOnce() -> R) -> Result<R, DeviceCallPanic> {
    DEVICE_CALLS.with(|calls| calls.set(calls.get() + 1));
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    DEVICE_CALLS.with(|calls| calls.set(calls.get() - 1));
    let report = HELD_REPORT.with(|held| held.borrow_mut().take());
    caught.map_err(|payload| DeviceCallPanic { payload, report })
}

/// Whether this thread is inside a [`catch_device_call_panic`] scope. The
/// panic hook asks before it prints or records a panic.
pub fn in_device_call() -> bool {
    DEVICE_CALLS.with(|calls| calls.get() > 0)
}

/// Keeps `report`, which prints and records the panic being raised, for the
/// scope's caller to run or drop. The hook calls this before the thread
/// unwinds, with its locks still held, so it touches no device.
pub fn defer_panic_report(report: Box<dyn FnOnce()>) {
    HELD_REPORT.with(|held| *held.borrow_mut() = Some(report));
}

/// The adapter facts a [`TileBackend`] implementation was built on: plain
/// `String`s, so no `wgpu` type crosses into `crates/core`. `crates/gpu`
/// fills these from `wgpu::AdapterInfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendInfo {
    pub name: String,
    pub backend: String,
    pub driver: String,
    pub driver_info: String,
}

impl std::fmt::Display for BackendInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} (backend={}, driver={}, driver_info={})",
            self.name, self.backend, self.driver, self.driver_info
        )
    }
}

/// Device budget a run holds from its backend while it fuses: the budget in
/// force at the claim, and a guard that returns the claimed bytes when the
/// claim drops.
pub struct DeviceClaim {
    bytes: u64,
    provenance: Provenance,
    _guard: Box<dyn Send>,
}

impl DeviceClaim {
    pub fn new(bytes: u64, provenance: Provenance, guard: Box<dyn Send>) -> Self {
        DeviceClaim {
            bytes,
            provenance,
            _guard: guard,
        }
    }

    /// The device budget in force at the claim, in bytes.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn provenance(&self) -> Provenance {
        self.provenance
    }
}

/// The fusion method a backend runs a tile with, and the parameters of that
/// method the device needs. The algorithm names its own
/// ([`crate::algorithm::StackAlgorithm::device_method`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FuseMethod {
    /// The `laplacian` algorithm's pyramid, `levels` deep, followed by range
    /// projection at this opening radius when `range_projection` is `Some`.
    Laplacian {
        levels: u32,
        range_projection: Option<u32>,
    },
    /// The `weighted-average` algorithm: a score window of `radius` pixels
    /// raised to `exponent`.
    WeightedAverage { radius: u32, exponent: f32 },
    /// The `depth-map` algorithm: a raw score window of `score_radius`
    /// pixels, smoothed over a window of `smoothing_radius`.
    DepthMap {
        score_radius: u32,
        smoothing_radius: u32,
    },
}

/// What a run looks like when a backend is asked whether its device or the
/// host should fuse it.
pub struct DeviceQuery<'a> {
    pub algorithm: &'a dyn StackAlgorithm,
    /// The algorithm's resolved parameter values.
    pub values: &'a ParamValues,
    pub method: FuseMethod,
    pub frame: (u32, u32),
    pub samples_per_pixel: u32,
    pub sample_format: SampleFormat,
    /// Whether the run aligns its frames, so its tiles are warped.
    pub aligned: bool,
    /// The tile side the run plans for the device and for the host.
    pub device_tile_size: u32,
    pub host_tile_size: u32,
    /// The host's worker threads.
    pub threads: usize,
    /// The run's frames, for a measurement that reads the real data.
    pub reader: &'a dyn TileReader,
    /// How many frames `reader` holds.
    pub frames: usize,
}

/// A backend's answer to [`TileBackend::device_verdict`]: which side fuses the
/// run, and the line that says why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceVerdict {
    /// `true` when the backend's device fuses, `false` when the host does.
    pub device: bool,
    pub reason: String,
    /// Set when the backend wants the run's rate back through
    /// [`TileBackend::run_rate`], under this key.
    pub run_key: Option<String>,
}

/// What a run that fused every tile on the verdict's side achieved.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RunRate {
    /// The side that fused: `true` for the device.
    pub device: bool,
    /// Megapixels per second: the pixels the tiles read over the fuse stage's
    /// seconds. Falls roughly as 1 over the frame count.
    pub mpx_per_s: f64,
    /// Frame pixels fused per second, `frames x width x height` over the fuse
    /// stage's seconds, which does not depend on the frame count or size.
    pub pixel_frames_per_s: f64,
}

/// One tile-shaped GPU operation. `Send + Sync` and object-safe for the same
/// reason every other seam in this crate is
/// ([`crate::algorithm::TileReader`], [`crate::tile::TileConsumer`]): every
/// one of those is used as `&dyn`.
pub trait TileBackend: Send + Sync {
    /// The adapter this backend runs on, for logging and diagnosability.
    fn info(&self) -> BackendInfo;

    /// `true` once this backend's device has been lost. Every later call on
    /// the backend then fails, so a caller that observes `true` must finish
    /// the work on a path of its own instead of retrying. Defaults to
    /// `false`, for a backend with no notion of device loss.
    fn device_lost(&self) -> bool {
        false
    }

    /// The reason this backend's device gave when it was lost, as text for a
    /// report; `None` when it gave none or the backend has no notion of one.
    fn device_lost_reason(&self) -> Option<String> {
        None
    }

    /// The steps by which an allocation refusal lowered this backend's tiles
    /// in flight since the last call, each as `(live tiles at the refusal, new
    /// limit)`, and restores the limit. Empty for a backend that never lowers
    /// it.
    fn take_in_flight_reductions(&self) -> Vec<(usize, usize)> {
        Vec::new()
    }

    /// Whether the run `query` describes fuses on this backend's device or on
    /// the host, asked once where the run plans its tiles. A host verdict
    /// keeps the device, and the align stage's accelerator, unused for the
    /// whole run. `None` keeps the device and says nothing, which is the
    /// default.
    fn device_verdict(&self, _query: &DeviceQuery<'_>) -> Option<DeviceVerdict> {
        None
    }

    /// The rate of a run that fused every tile on the side its verdict chose.
    /// Called once after such a run, under the [`DeviceVerdict::run_key`] its
    /// verdict carried; a run that fails, is cancelled, resumes, finishes a
    /// tile on the other side, or overlaps its alignment with the fuse
    /// reports nothing. Defaults to ignoring it.
    fn run_rate(&self, _key: &str, _rate: &RunRate) {}

    /// The largest side, in pixels, of a square read rect this backend accepts
    /// at `samples_per_pixel` for fusion `method`; the tile planner never plans
    /// a larger tile. Defaults to no limit.
    fn max_tile_size(&self, _samples_per_pixel: u32, _method: FuseMethod) -> u32 {
        u32::MAX
    }

    /// Why one `width` x `height` tile at `samples_per_pixel`, fusion
    /// `method`, `transforms` and the reader's `sample_format` (the shape
    /// [`Self::warp_fuse_tile`] takes) cannot run on this backend's device, as
    /// a message naming the host path the run continues on; `None` when it
    /// fits. A caller that gets `Some` fuses on the host instead of calling
    /// this backend. Defaults to `None`, for a backend with no budget of its
    /// own.
    fn tile_budget_shortfall(
        &self,
        _width: u32,
        _height: u32,
        _samples_per_pixel: u32,
        _method: FuseMethod,
        _transforms: &[Transform],
        _sample_format: SampleFormat,
    ) -> Option<String> {
        None
    }

    /// The most tiles of one `width` x `height` shape (the arguments of
    /// [`Self::tile_budget_shortfall`]) this backend's device holds at once
    /// once a run's claims reach its budget cap, which sizes a derived tile.
    /// `None` for a backend that has no budget of its own, which is the default:
    /// the planner then sizes tiles from the host's threads.
    fn device_tiles_in_flight(
        &self,
        _width: u32,
        _height: u32,
        _samples_per_pixel: u32,
        _method: FuseMethod,
        _transforms: &[Transform],
        _sample_format: SampleFormat,
    ) -> Option<usize> {
        None
    }

    /// Whether the tiles of a run fusing with `method` over `transforms` (empty
    /// for an unaligned run) are bound by host-side work per tile rather than by
    /// the device, so that a derived tile plan keeps the tile concurrency of
    /// the method's default size. `false` is the default. A stated size is not
    /// affected.
    fn derived_tiles_keep_host_workers(
        &self,
        _method: FuseMethod,
        _transforms: &[Transform],
    ) -> bool {
        false
    }

    /// Claims the device budget for a run of `tiles_in_flight` tiles of one
    /// `width` x `height` shape (the arguments of
    /// [`Self::tile_budget_shortfall`]), held until the returned claim drops.
    /// `None` for a backend whose budget does not depend on the run, which is
    /// the default.
    #[allow(clippy::too_many_arguments)]
    fn claim_device_budget(
        &self,
        _width: u32,
        _height: u32,
        _samples_per_pixel: u32,
        _method: FuseMethod,
        _transforms: &[Transform],
        _sample_format: SampleFormat,
        _tiles_in_flight: usize,
    ) -> Option<DeviceClaim> {
        None
    }

    /// Warps destination tile `dst` of `frame_index` (a `frame`-sized frame)
    /// through `transform`, on the GPU -- the WGSL twin of
    /// [`crate::align::warp::warp_tile`], reproducing its bicubic
    /// Catmull-Rom kernel, its out-of-footprint rule and its
    /// [`AlignError::SourceTileTooSmall`] precheck exactly.
    ///
    /// The GPU path must return the same `AlignError::SourceTileTooSmall`
    /// variant and payload as the CPU twin, so this returns
    /// `Result<_, AlignError>`, not `AlgorithmError`. There is no
    /// `From<AlignError> for AlgorithmError` (only the reverse), so a
    /// widened signature would stringify the variant and lose that guarantee.
    fn warp_tile(
        &self,
        reader: &dyn TileReader,
        frame_index: usize,
        frame: (u32, u32),
        samples_per_pixel: u32,
        dst: Rect,
        transform: &Transform,
    ) -> Result<WarpedTile, AlignError>;

    /// Drives the whole tile through both stages in one call: warps every
    /// frame's contribution to `rect` (an identity entry in `transforms` is
    /// the identical short-circuit `WarpingReader` uses -- "read `rect`
    /// directly", never a dispatch) and fuses the result with `method`,
    /// keeping every intermediate resident on the GPU implementation's own
    /// device.
    /// Slot `i` of `transforms` is frame `i`'s reference-to-frame transform,
    /// the same index-is-frame convention [`crate::align::WarpingReader`]
    /// already carries -- `transforms.len()` is the frame count, so there is
    /// no separate `frame_count` argument. Frames are visited in ascending
    /// order, each waiting on its slot ([`TransformSlots::wait`]). A backend
    /// that holds a shared budget while it fuses waits for every slot before
    /// it takes that budget, because the alignment may need the same budget.
    ///
    /// A warped frame is warped over `cone`, a rect inside `rect`, only; the
    /// ring around it is zero and counts as covered. `cone == rect` warps the
    /// whole of `rect`.
    ///
    /// A tile the device cannot reproduce for `method` returns
    /// [`AlgorithmError::HostRequired`], which the caller finishes on the
    /// host; the device is not lost.
    ///
    /// Returns `AlgorithmError`, not `AlignError` like [`Self::warp_tile`]:
    /// this value crosses into [`crate::tile::TileConsumer::consume`], which
    /// is `AlgorithmError`-typed, and a warp failure wraps as
    /// `AlgorithmError::Failed { algorithm: "warp", detail }` exactly the way
    /// [`crate::align::WarpingReader`] already wraps it -- so
    /// the two paths' error text is identical.
    #[allow(clippy::too_many_arguments)]
    fn warp_fuse_tile(
        &self,
        reader: &dyn TileReader,
        frame: (u32, u32),
        transforms: &TransformSlots,
        rect: Rect,
        cone: Rect,
        samples_per_pixel: u32,
        method: FuseMethod,
    ) -> Result<TileOutput, AlgorithmError>;

    /// [`Self::warp_fuse_tile`] with the fused tile read back as `f32`,
    /// nothing clamped to 16 bits. A backend without an `f32` output refuses.
    #[allow(clippy::too_many_arguments)]
    fn warp_fuse_tile_f32(
        &self,
        _reader: &dyn TileReader,
        _frame: (u32, u32),
        _transforms: &TransformSlots,
        _rect: Rect,
        _cone: Rect,
        _samples_per_pixel: u32,
        _method: FuseMethod,
    ) -> Result<TileOutput<f32>, AlgorithmError> {
        Err(AlgorithmError::Failed {
            algorithm: "warp".to_string(),
            detail: "this backend has no f32 output".to_string(),
        })
    }
}

/// Length of the moment vector an [`EccMomentSession`] returns.
pub const ECC_MOMENTS: usize = 18;

/// A prepared template's slot for a backend's device copy of it.
pub type EccRetain = OnceLock<Arc<dyn Any + Send + Sync>>;

/// One ECC level's prepared reference and moving plane, as a backend sees
/// them when it opens a session.
pub struct EccSessionRequest<'a> {
    /// The slot a backend may fill with its device copy of the template. It
    /// belongs to the prepared template, so the copy lives exactly as long as
    /// the template does.
    pub retain: &'a EccRetain,
    /// The template region, in full-frame coordinates.
    pub region: Rect,
    /// Jacobian columns: 2 for translation, 4 for similarity.
    pub columns: usize,
    /// Template values over `region`, row-major.
    pub template: &'a [f32],
    /// `columns` column-centred Jacobian values per `region` pixel, row-major.
    pub jacobian: &'a [f64],
    /// Subtracted from every template and moving value before summing.
    pub shift: f64,
    /// A window of the moving frame, row-major.
    pub moving: &'a [f32],
    pub moving_dims: (u32, u32),
    /// Full-frame coordinates of the window's top-left pixel.
    pub moving_origin: (u32, u32),
}

/// A backend's per-level source of ECC moments.
pub trait EccMomentSession: Send {
    /// Samples the moving plane at `warp(x)` for every `x` in the region
    /// (bicubic Catmull-Rom; a sample whose 4x4 taps leave the window is
    /// invalid) and sums over the valid samples `s`, template values `t` and
    /// Jacobian columns `g_k`, all minus the request's `shift`:
    /// `[n, Σs, Σs², Σt·s, Σg_k·s (4), Σt, Σt², Σg_k·t (4), Σg_k (4)]`.
    /// Entries for columns at and past the request's `columns` are zero. The
    /// template-side moments (indices 8..18) are summed only under partial
    /// overlap and are zero under full overlap, where the solver reads its
    /// own statistics.
    fn moments(&mut self, warp: &Transform) -> Result<[f64; ECC_MOMENTS], AlgorithmError>;
}

/// An optional accelerator for the ECC alignment solver. Object-safe and
/// `Send + Sync` for the same reason as [`TileBackend`].
pub trait AlignBackend: Send + Sync {
    /// The fewest solve-region pixels at which a level is worth handing to
    /// this backend; a smaller level runs on the CPU without being offered.
    fn min_ecc_region_px(&self) -> u64 {
        ECC_BACKEND_MIN_REGION_PX
    }

    /// Opens a session for one level, or `Ok(None)` to decline it, in which
    /// case the level runs on the CPU. An error fails the whole alignment.
    fn open_ecc(
        &self,
        request: &EccSessionRequest<'_>,
    ) -> Result<Option<Box<dyn EccMomentSession>>, AlgorithmError>;
}

/// An optional accelerator for the stack sharpness passes (the maps and the
/// sharp-area count). Object-safe and `Send + Sync` for the same reason as
/// [`TileBackend`].
pub trait SharpnessBackend: Send + Sync {
    /// The fewest pixel-frames (`frames × width × height`) of a run at which
    /// the backend is offered its tiles; a smaller run never calls it.
    fn min_pixel_frames(&self) -> u64 {
        SHARPNESS_BACKEND_MIN_PIXEL_FRAMES
    }

    /// `true` once the backend's device has been lost; the run then finishes
    /// on the CPU and the backend is not called again.
    fn device_lost(&self) -> bool {
        false
    }

    /// The focus score of `frame` over `read`, one value per pixel of `read`
    /// (channels summed), or `Ok(None)` to decline the tile, which then runs
    /// on the CPU. An error after which [`Self::device_lost`] is `true` also
    /// leaves the tile to the CPU; any other error fails the run.
    fn score_tile(
        &self,
        reader: &dyn TileReader,
        frame: usize,
        read: Rect,
        samples_per_pixel: u32,
    ) -> Result<Option<Vec<f32>>, AlgorithmError>;

    /// Opens a session that holds the per-pixel peak of the focus score over
    /// the frames folded into each tile of `plan`, or `Ok(None)` to decline,
    /// in which case the scale runs on the CPU. A session is declined as a
    /// whole, never per frame. An error is handled as for
    /// [`Self::score_tile`].
    fn open_scale(
        &self,
        plan: &TilePlan,
        samples_per_pixel: u32,
    ) -> Result<Option<Box<dyn ScalePeaks + '_>>, AlgorithmError> {
        let _ = (plan, samples_per_pixel);
        Ok(None)
    }
}

/// The per-pixel peaks of the focus score of one stack, held by a backend for
/// every tile of the plan its session was opened with. The peaks stay where
/// the backend keeps them until the scale is decided.
pub trait ScalePeaks: Send + Sync {
    /// Folds the focus score of `frame` over the read rect of tile `tile`
    /// into that tile's peaks (a per-pixel maximum). Called concurrently
    /// from the frame workers.
    fn fold(
        &self,
        tile: usize,
        reader: &dyn TileReader,
        frame: usize,
    ) -> Result<(), AlgorithmError>;

    /// The count of every tile's interior peaks in each bin of
    /// [`crate::sharpness_map::BINS`], as [`crate::sharpness_map::bin_peaks`]
    /// counts them.
    fn histogram(&mut self) -> Result<Vec<u64>, AlgorithmError>;

    /// The interior peaks of tile `tile`, row-major.
    fn interior_peaks(&self, tile: usize) -> Result<Vec<f32>, AlgorithmError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::algorithm::StackAlgorithm;
    use crate::algorithm::TileCtx;
    use crate::algorithm::{ReadBuf, ReadReq};
    use crate::fuse::laplacian::Laplacian;
    use crate::params::{ParamValue, ParamValues};
    use crate::tile::Tile;

    struct DummyBackend;

    impl TileBackend for DummyBackend {
        fn info(&self) -> BackendInfo {
            BackendInfo {
                name: "dummy".into(),
                backend: "dummy".into(),
                driver: "dummy".into(),
                driver_info: "dummy".into(),
            }
        }

        fn warp_tile(
            &self,
            reader: &dyn TileReader,
            frame_index: usize,
            frame: (u32, u32),
            samples_per_pixel: u32,
            dst: Rect,
            transform: &Transform,
        ) -> Result<WarpedTile, AlignError> {
            crate::align::warp::warp_tile(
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
            _cone: Rect,
            samples_per_pixel: u32,
            method: FuseMethod,
        ) -> Result<TileOutput, AlgorithmError> {
            let FuseMethod::Laplacian {
                levels,
                range_projection,
            } = method
            else {
                panic!("the dummy backend fuses Laplacian tiles only");
            };
            let mut tiles = Vec::with_capacity(transforms.len());
            for i in 0..transforms.len() {
                let t = transforms.wait(i)?;
                let tile = if t == Transform::identity() {
                    let mut samples =
                        vec![0u16; (rect.width * rect.height * samples_per_pixel) as usize];
                    reader.read(ReadReq::plain(i, rect), ReadBuf::U16(&mut samples))?;
                    Tile {
                        rect,
                        samples_per_pixel,
                        samples,
                    }
                } else {
                    crate::align::warp::warp_tile(reader, i, frame, samples_per_pixel, rect, &t)
                        .map_err(|source| AlgorithmError::Failed {
                            algorithm: "warp".to_string(),
                            detail: source.to_string(),
                        })?
                        .tile
                };
                tiles.push(tile);
            }
            let ctx = TileCtx::new(rect, &tiles);
            let mut cfg = ParamValues::new();
            cfg.insert("levels".to_string(), ParamValue::Int(i64::from(levels)));
            if let Some(radius) = range_projection {
                cfg.insert("range-projection".to_string(), ParamValue::Bool(true));
                cfg.insert(
                    "range-projection-radius".to_string(),
                    ParamValue::Int(i64::from(radius)),
                );
            }
            Laplacian.fuse(&ctx, &cfg)
        }
    }

    #[test]
    fn backend_receives_range_projection_from_the_values() {
        let with = |entries: &[(&str, ParamValue)]| {
            let mut values = ParamValues::new();
            for (id, value) in entries {
                values.insert((*id).to_string(), value.clone());
            }
            values.insert("levels".to_string(), ParamValue::Int(3));
            Laplacian.device_method(&values).expect("a device method")
        };
        let on = ParamValue::Bool(true);
        let off = ParamValue::Bool(false);
        let radius = ParamValue::Int(6);
        let params = |range_projection| FuseMethod::Laplacian {
            levels: 3,
            range_projection,
        };
        assert_eq!(with(&[("range-projection", on.clone())]), params(Some(4)));
        assert_eq!(
            with(&[
                ("range-projection", on),
                ("range-projection-radius", radius.clone())
            ]),
            params(Some(6))
        );
        assert_eq!(with(&[("range-projection", off.clone())]), params(None));
        assert_eq!(
            with(&[
                ("range-projection", off),
                ("range-projection-radius", radius.clone())
            ]),
            params(None)
        );
        assert_eq!(with(&[("range-projection-radius", radius)]), params(None));
        assert_eq!(with(&[]), params(None));
    }

    #[test]
    fn trait_is_object_safe() {
        let backends: Vec<Box<dyn TileBackend>> = vec![Box::new(DummyBackend)];
        for backend in &backends {
            let info = backend.info();
            assert_eq!(info.name, "dummy");
        }
    }

    #[test]
    fn tile_backend_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync + 'static>() {}
        assert_send_sync::<Box<dyn TileBackend>>();
    }

    struct DecliningAlign;

    impl AlignBackend for DecliningAlign {
        fn open_ecc(
            &self,
            _request: &EccSessionRequest<'_>,
        ) -> Result<Option<Box<dyn EccMomentSession>>, AlgorithmError> {
            Ok(None)
        }
    }

    #[test]
    fn align_traits_are_object_safe_send_and_sync() {
        fn assert_send<T: Send + 'static>() {}
        fn assert_send_sync<T: Send + Sync + 'static>() {}
        assert_send_sync::<Box<dyn AlignBackend>>();
        assert_send::<Box<dyn EccMomentSession>>();
        let backend: Box<dyn AlignBackend> = Box::new(DecliningAlign);
        let request = EccSessionRequest {
            retain: &EccRetain::new(),
            region: Rect::new(1, 1, 1, 1),
            columns: 2,
            template: &[],
            jacobian: &[],
            shift: 0.0,
            moving: &[],
            moving_dims: (0, 0),
            moving_origin: (0, 0),
        };
        assert!(backend.open_ecc(&request).unwrap().is_none());
    }
}
