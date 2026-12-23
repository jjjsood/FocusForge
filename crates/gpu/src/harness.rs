// SPDX-License-Identifier: GPL-3.0-only

//! [`GpuBackend`], this crate's [`TileBackend`] implementation, and the
//! process-wide backend [`gpu_backend`] hands out.

use std::sync::{Arc, OnceLock};

use focusforge_core::algorithm::{AlgorithmError, TileOutput, TileReader};
use focusforge_core::align::warp::WarpedTile;
use focusforge_core::align::{AlignError, Transform, TransformSlots};
use focusforge_core::gpu::{
    AlignBackend, BackendInfo, DeviceClaim, EccMomentSession, EccSessionRequest, FuseMethod,
    ScalePeaks, SharpnessBackend, TileBackend,
};
use focusforge_core::host::{HostProbe, SysinfoProbe};
use focusforge_core::sharpness_map::BINS;
use focusforge_core::tile::{Rect, SampleFormat, TilePlan};

use crate::DeviceRequest;
use crate::budget::{
    DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT, DeviceBudget, INTEGRATED_BUDGET_CAP_BYTES, OwnedPermit,
    PROBE_MIN_DEVICE_BYTES, PROBE_START_MULTIPLE, ProbeOutcome, UNCLAIMED_FLOOR, VramBudget,
    buffer_limit_shortfalls, depth_map_bytes_per_tile, device_bytes_per_tile, integrated_cap_for,
    integrated_device_budget, largest_buffer_bytes, max_tile_side, permit_bytes, probe_budget,
    range_projection_bytes, sharpness_bytes_per_tile, tile_shortfall_message,
    weighted_average_bytes_per_tile,
};
use crate::device::{GpuError, SharedDevice, block_on, settled_device, shared_device};
use crate::device_choice::MeasuredBackend;
use crate::ecc::{self, EccState};
use crate::errors;
use crate::fuse::{self, FusedSample, FusionPipelines};
use crate::transfer::{create_storage_buffer, download_buffer, download_f32, operation_lost};
use crate::vram::WgpuAllocProbe;
use crate::warp::{self, WarpPipelines};

/// [`TileBackend`] for this crate's kernels: `warp_tile` and `warp_fuse_tile`
/// on one type. Each pipeline is built lazily on first use; bind groups are
/// rebuilt per call because each call uploads fresh buffers.
pub struct GpuBackend {
    device: &'static SharedDevice,
    fuse_pipelines: FusionPipelines,
    warp_pipelines: WarpPipelines,
    /// The VRAM working-set budget: built eagerly (no `OnceLock`),
    /// because [`VramBudget::acquire_owned`] needs no geometry at
    /// construction -- each call takes the calling tile's own byte cost. See
    /// [`Self::with_max_device_bytes`] for the non-singleton constructor a
    /// test uses to drive a deliberately tiny ceiling. It also holds the
    /// device budget in force and the `--max-vram` ceiling.
    budget: Arc<VramBudget>,
    /// Whether the adapter is integrated, which scales a tile's permit bytes
    /// by its kind (`permit_bytes`) and holds its budget at its integrated
    /// cap or the `--max-vram` ceiling if lower.
    integrated: bool,
    /// The ECC alignment kernels and the templates their sessions share.
    ecc: EccState,
}

impl GpuBackend {
    fn with_budget(
        device: &'static SharedDevice,
        base: DeviceBudget,
        ceiling: Option<u64>,
        integrated: bool,
        integrated_cap: u64,
    ) -> Self {
        GpuBackend {
            device,
            fuse_pipelines: FusionPipelines::new(),
            warp_pipelines: WarpPipelines::new(),
            budget: Arc::new(
                VramBudget::new(base, ceiling, integrated).with_integrated_cap(integrated_cap),
            ),
            integrated,
            ecc: EccState::default(),
        }
    }

    /// Probes the device ([`probe_budget`]), settles the budget it starts from
    /// ([`settle_device_budget`]) and applies `ceiling`, which only ever
    /// lowers it. `Err(GpuError::VramExhausted)` when the probe is refused
    /// down to `crate::budget::PROBE_MIN_DEVICE_BYTES`: only this startup
    /// case falls back to the CPU path.
    fn probed(device: &'static SharedDevice, ceiling: Option<u64>) -> Result<GpuBackend, GpuError> {
        let device_type = device.adapter().get_info().device_type;
        let probe = WgpuAllocProbe::new(device.device());
        let probed_bytes =
            match probe_budget(probe_start(device_type), |bytes| probe.try_reserve(bytes)) {
                ProbeOutcome::Settled { bytes, .. } => bytes,
                ProbeOutcome::Exhausted { floor, detail } => {
                    return Err(GpuError::VramExhausted {
                        floor_bytes: floor,
                        detail,
                    });
                }
            };
        let base = settle_device_budget(probed_bytes, device_type);
        let integrated = device_type == wgpu::DeviceType::IntegratedGpu;
        let integrated_cap = if integrated {
            let facts = SysinfoProbe::new().facts();
            let cap = integrated_cap_for(&facts);
            tracing::info!(
                cap_bytes = cap,
                usable_memory_bytes = facts.usable_memory(),
                set_by_ram_share = cap < INTEGRATED_BUDGET_CAP_BYTES,
                "integrated GPU budget cap"
            );
            cap
        } else {
            INTEGRATED_BUDGET_CAP_BYTES
        };
        Ok(GpuBackend::with_budget(
            device,
            base,
            ceiling,
            integrated,
            integrated_cap,
        ))
    }

    /// A second *backend* over the same `&'static SharedDevice` -- never a
    /// second device -- for a test that needs an
    /// explicit budget the process-wide [`gpu_backend`] singleton cannot
    /// provide. Never probes: the budget is reported `Explicit`, exactly
    /// like a flag-capped `HostBudget` one crate over.
    pub fn with_max_device_bytes(max_device_bytes: u64) -> Result<GpuBackend, &'static GpuError> {
        let device = shared_device()?;
        let budget = DeviceBudget::explicit(max_device_bytes);
        Ok(GpuBackend::with_budget(
            device,
            budget,
            None,
            false,
            INTEGRATED_BUDGET_CAP_BYTES,
        ))
    }

    /// The budget wrapping [`Self::warp_fuse_tile`]'s dispatch -- the
    /// observable a test reads `peak_in_flight()` / `limit_for()` off.
    pub fn budget(&self) -> &VramBudget {
        &self.budget
    }

    /// The shared budget itself, for a test that takes a permit beside the
    /// tiles'.
    #[cfg(feature = "gpu-tests")]
    pub fn budget_handle(&self) -> Arc<VramBudget> {
        Arc::clone(&self.budget)
    }

    /// The device-byte budget in force now and where it came from. On an
    /// integrated adapter it follows the run's claim
    /// ([`TileBackend::claim_device_budget`]).
    pub fn device_budget(&self) -> DeviceBudget {
        self.budget.device_budget()
    }

    /// Whether the adapter is integrated.
    pub(crate) fn integrated(&self) -> bool {
        self.integrated
    }

    /// The most a `--max-vram` ceiling can usefully name: the probed device
    /// bytes. `None` on an integrated adapter, whose budget is held to its
    /// integrated cap, so a cap there can only lower it.
    pub fn cap_maximum(&self) -> Option<u64> {
        (!self.integrated).then(|| self.budget.base_bytes())
    }

    /// Refuses a `width x height` read rect at `samples_per_pixel` whose
    /// largest buffer the device's limits cannot take -- what wgpu validates a
    /// dispatch against, not the adapter's own headroom, which the message
    /// only names.
    fn check_tile(&self, width: u32, height: u32, samples_per_pixel: u32) -> Result<(), GpuError> {
        let limits = self.device.limits();
        let largest = largest_buffer_bytes(width, height, samples_per_pixel);
        let shortfalls = buffer_limit_shortfalls(
            largest,
            limits.max_storage_buffer_binding_size,
            limits.max_buffer_size,
        );
        if shortfalls.is_empty() {
            Ok(())
        } else {
            Err(GpuError::tile_too_large(
                &shortfalls,
                &self.device.adapter_limits(),
            ))
        }
    }
}

impl TileBackend for GpuBackend {
    fn info(&self) -> BackendInfo {
        self.device.info().clone()
    }

    fn max_tile_size(&self, samples_per_pixel: u32) -> u32 {
        let limits = self.device.limits();
        max_tile_side(
            samples_per_pixel,
            limits.max_storage_buffer_binding_size,
            limits.max_buffer_size,
        )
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
        let bytes = tile_bytes(
            width,
            height,
            samples_per_pixel,
            method,
            any_warped(transforms),
            sample_format,
        );
        let budget = if self.integrated {
            self.budget.ceiling()?
        } else {
            self.budget.device_budget().bytes()
        };
        tile_shortfall_message(width, height, bytes, budget)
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
        let warped = any_warped(transforms);
        let bytes = tile_bytes(
            width,
            height,
            samples_per_pixel,
            method,
            warped,
            sample_format,
        );
        let permit = permit_bytes(bytes, warped, self.integrated).max(1);
        usize::try_from(self.budget.gate_bytes_at_cap() / permit).ok()
    }

    /// A warped discrete run creates and fills a staging buffer per frame on
    /// the host and waits for no frame; an unwarped one is bound by the device,
    /// and an integrated adapter waits per frame.
    fn derived_tiles_keep_host_workers(
        &self,
        _method: FuseMethod,
        transforms: &[Transform],
    ) -> bool {
        !self.integrated && any_warped(transforms)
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
        if !self.integrated {
            return None;
        }
        let warped = any_warped(transforms);
        let bytes = tile_bytes(
            width,
            height,
            samples_per_pixel,
            method,
            warped,
            sample_format,
        );
        let claim = self
            .budget
            .claim(integrated_device_budget(bytes, warped, tiles_in_flight));
        let in_force = self.budget.device_budget();
        Some(DeviceClaim::new(
            in_force.bytes(),
            in_force.provenance(),
            Box::new(claim),
        ))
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
        self.check_tile(dst.width, dst.height, samples_per_pixel)?;
        warp::warp_tile_gpu(
            self.device,
            &self.warp_pipelines,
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
    ) -> Result<TileOutput, AlgorithmError> {
        self.warp_fuse::<u16>(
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
    ) -> Result<TileOutput<f32>, AlgorithmError> {
        self.warp_fuse::<f32>(
            reader,
            frame,
            transforms,
            rect,
            cone,
            samples_per_pixel,
            method,
        )
    }

    fn device_lost(&self) -> bool {
        self.device.lost()
    }

    fn device_lost_reason(&self) -> Option<String> {
        errors::compute_device_lost_detail().map(str::to_owned)
    }

    fn take_in_flight_reductions(&self) -> Vec<(usize, usize)> {
        self.budget.take_in_flight_reductions()
    }
}

impl GpuBackend {
    /// The body of [`TileBackend::warp_fuse_tile`] and
    /// [`TileBackend::warp_fuse_tile_f32`]: the budget permit and error
    /// scopes around one tile, read back as `O`.
    ///
    /// Waits for every transform before taking the permit, so a tile fuses
    /// once the alignment has finished; the host path alone overlaps frame by
    /// frame.
    #[allow(clippy::too_many_arguments)]
    fn warp_fuse<O: FusedSample>(
        &self,
        reader: &dyn TileReader,
        frame: (u32, u32),
        transforms: &TransformSlots,
        rect: Rect,
        cone: Rect,
        samples_per_pixel: u32,
        method: FuseMethod,
    ) -> Result<TileOutput<O>, AlgorithmError> {
        // Every slot is awaited before the permit is taken: a tile holding
        // budget while it waits could starve the alignment that publishes
        // the slot it waits for.
        for i in 0..transforms.len() {
            transforms.wait(i)?;
        }
        let warped = transforms.warped_or_pending();
        let bytes = tile_bytes(
            rect.width,
            rect.height,
            samples_per_pixel,
            method,
            warped,
            reader.sample_format(),
        );
        self.check_tile(rect.width, rect.height, samples_per_pixel)?;

        self.scoped(permit_bytes(bytes, warped, self.integrated), || {
            crate::stack_tile::warp_fuse_tile_gpu::<O>(
                self.device,
                &self.warp_pipelines,
                &self.fuse_pipelines,
                reader,
                frame,
                transforms,
                rect,
                cone,
                samples_per_pixel,
                method,
                self.integrated,
            )
        })
    }

    /// Runs one tile's device work under a budget permit of `bytes` and the
    /// error scopes. A refused allocation lowers the tiles in flight to half
    /// the live count and runs the tile again at the lower limit; a refusal at
    /// a limit of one is returned as [`AlgorithmError::DeviceOutOfMemory`] for
    /// the host to finish the tile.
    fn scoped<T>(
        &self,
        bytes: u64,
        run: impl Fn() -> Result<T, AlgorithmError>,
    ) -> Result<T, AlgorithmError> {
        loop {
            let admitted_limit = self.budget.in_flight_limit();
            let _permit = self.budget.acquire_owned(bytes);
            match self.attempt(&run) {
                Err(AlgorithmError::DeviceOutOfMemory { .. })
                    if self.budget.lower_in_flight(admitted_limit) => {}
                result => return result,
            }
        }
    }

    /// One attempt of [`Self::scoped`] without a retry, for a scale session's
    /// calls: the session's retained permit holds a slot, so a retry at a
    /// limit of one would wait on itself.
    fn scoped_once<T>(
        &self,
        bytes: u64,
        run: impl FnOnce() -> Result<T, AlgorithmError>,
    ) -> Result<T, AlgorithmError> {
        let _permit = self.budget.acquire_owned(bytes);
        self.attempt(run)
    }

    fn attempt<T>(
        &self,
        run: impl FnOnce() -> Result<T, AlgorithmError>,
    ) -> Result<T, AlgorithmError> {
        // Both scopes are pushed and popped on this one rayon worker: wgpu
        // routes an error to the innermost matching scope of the *raising*
        // thread. One pair per tile, never per pyramid level -- a validation
        // error names its kernel from the dispatch label instead. The
        // out-of-memory scope is the outer one, so a refusal wins over the
        // validation errors it causes: after a refusal `create_buffer` hands
        // back error buffers, and using them raises validation errors, which
        // route to the other scope.
        let device = self.device.device();
        let scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let inner = errors::with_compute_validation_scope(device, || {
            focusforge_core::gpu::catch_device_call_panic(run)
        });
        let refused = block_on(scope.pop());
        let out_of_memory = |err: wgpu::Error| AlgorithmError::DeviceOutOfMemory {
            detail: err.to_string(),
        };
        // The value of a refused tile is discarded even if the dispatch
        // otherwise "succeeded".
        let result = match (inner, refused) {
            (Ok(Ok(result)), None) => result,
            (Ok(Ok(_)) | Err(_), Some(err)) => Err(out_of_memory(err)),
            (Err(validation), None) => Err(validation.into()),
            // A device call that panicked: a confirmed loss is a lost
            // operation, a refusal caught by the scope is out of memory, and
            // any other panic is the caller's.
            (Ok(Err(panic)), refused) => {
                if crate::device::await_loss(device) {
                    Err(operation_lost().into())
                } else if let Some(err) = refused {
                    drop(panic);
                    Err(out_of_memory(err))
                } else {
                    panic.resume()
                }
            }
        };

        #[cfg(feature = "gpu-tests")]
        let result = if forced_out_of_memory() {
            Err(AlgorithmError::DeviceOutOfMemory {
                detail: "refused by FF_FORCE_OUT_OF_MEMORY".to_string(),
            })
        } else {
            result
        };
        #[cfg(feature = "gpu-tests")]
        forced_device_loss(self.device);

        result
    }
}

impl SharpnessBackend for GpuBackend {
    fn device_lost(&self) -> bool {
        self.device.lost()
    }

    fn score_tile(
        &self,
        reader: &dyn TileReader,
        frame: usize,
        read: Rect,
        samples_per_pixel: u32,
    ) -> Result<Option<Vec<f32>>, AlgorithmError> {
        let bytes = sharpness_bytes_per_tile(read.width, read.height, samples_per_pixel);
        let fits = self
            .check_tile(read.width, read.height, samples_per_pixel)
            .map_err(|error| tracing::info!(%error, "sharpness tile declined"))
            .is_ok()
            && bytes <= self.budget.device_budget().bytes();
        if !fits {
            return Ok(None);
        }
        self.scoped(bytes, || {
            fuse::sharpness::score_tile(
                self.device,
                &self.fuse_pipelines,
                reader,
                frame,
                read,
                samples_per_pixel,
            )
        })
        .map(Some)
    }

    fn open_scale(
        &self,
        plan: &TilePlan,
        samples_per_pixel: u32,
    ) -> Result<Option<Box<dyn ScalePeaks + '_>>, AlgorithmError> {
        let tiles: Vec<(Rect, Rect)> = plan
            .tiles()
            .iter()
            .map(|tile| (tile.read(), tile.interior()))
            .collect();
        let peak_bytes = |read: &Rect| u64::from(read.width) * u64::from(read.height) * 4;
        let retained =
            tiles.iter().map(|(read, _)| peak_bytes(read)).sum::<u64>() + BINS as u64 * 4;
        let pixels: u64 = tiles
            .iter()
            .map(|(_, interior)| u64::from(interior.width) * u64::from(interior.height))
            .sum();
        let widest = tiles.iter().map(|(read, _)| read.width).max().unwrap_or(0);
        let tallest = tiles.iter().map(|(read, _)| read.height).max().unwrap_or(0);
        let tile_bytes = sharpness_bytes_per_tile(widest, tallest, samples_per_pixel);
        // The retained permit is one slot of the budget's count and holds
        // `retained` bytes, so a fold needs a second slot and `tile_bytes`
        // beside them.
        let fits = pixels <= u64::from(u32::MAX)
            && self
                .check_tile(widest, tallest, samples_per_pixel)
                .map_err(|error| tracing::info!(%error, "sharpness scale declined"))
                .is_ok()
            && retained + tile_bytes <= self.budget.max_bytes()
            && self.budget.limit_for(tile_bytes) >= 2;
        if !fits {
            return Ok(None);
        }
        let peaks = self.scoped_once(retained, || {
            Ok(tiles
                .iter()
                .map(|(read, _)| {
                    create_storage_buffer(
                        self.device.device(),
                        peak_bytes(read),
                        "focusforge-gpu-sharpness-peaks",
                    )
                })
                .collect::<Vec<_>>())
        })?;
        Ok(Some(Box::new(ScaleSession {
            backend: self,
            spp: samples_per_pixel,
            tiles,
            peaks,
            _retained: self.budget.acquire_owned(retained),
        })))
    }
}

/// The per-pixel peaks of one scale pass: a buffer per tile of the plan,
/// zeroed when created and held on the device, and a budget permit for the
/// session's life.
struct ScaleSession<'a> {
    backend: &'a GpuBackend,
    spp: u32,
    /// Each tile's read rect and interior.
    tiles: Vec<(Rect, Rect)>,
    peaks: Vec<wgpu::Buffer>,
    _retained: OwnedPermit,
}

impl ScalePeaks for ScaleSession<'_> {
    fn fold(
        &self,
        tile: usize,
        reader: &dyn TileReader,
        frame: usize,
    ) -> Result<(), AlgorithmError> {
        let read = self.tiles[tile].0;
        let bytes = sharpness_bytes_per_tile(read.width, read.height, self.spp);
        self.backend.scoped_once(bytes, || {
            fuse::sharpness::fold_tile(
                self.backend.device,
                &self.backend.fuse_pipelines,
                reader,
                frame,
                read,
                self.spp,
                &self.peaks[tile],
            )
        })
    }

    fn histogram(&mut self) -> Result<Vec<u64>, AlgorithmError> {
        let backend = self.backend;
        let (gpu, queue) = (backend.device.device(), backend.device.queue());
        let bytes = BINS as u64 * 4;
        backend.scoped_once(bytes, || {
            let histogram = create_storage_buffer(gpu, bytes, "focusforge-gpu-sharpness-histogram");
            let mut batch = fuse::TileBatch::new(gpu, queue);
            for (peaks, &(read, interior)) in self.peaks.iter().zip(&self.tiles) {
                fuse::sharpness::bin_tile(
                    &mut batch,
                    &backend.fuse_pipelines,
                    peaks,
                    &histogram,
                    read,
                    interior,
                );
            }
            batch.submit();
            let counts = download_buffer(gpu, queue, &histogram, bytes)?;
            Ok(counts
                .chunks_exact(4)
                .map(|count| {
                    u64::from(u32::from_le_bytes(
                        count.try_into().expect("chunks_exact(4) yields 4 bytes"),
                    ))
                })
                .collect())
        })
    }

    fn interior_peaks(&self, tile: usize) -> Result<Vec<f32>, AlgorithmError> {
        let (read, interior) = self.tiles[tile];
        let backend = self.backend;
        let pixels = read.width as usize * read.height as usize;
        backend.scoped_once(pixels as u64 * 4, || {
            let all = download_f32(
                backend.device.device(),
                backend.device.queue(),
                &self.peaks[tile],
                pixels,
            )?;
            let mut inner = Vec::with_capacity(interior.width as usize * interior.height as usize);
            for y in interior.y..interior.y + interior.height {
                let start = ((y - read.y) * read.width + (interior.x - read.x)) as usize;
                inner.extend_from_slice(&all[start..start + interior.width as usize]);
            }
            Ok(inner)
        })
    }
}

/// Whether any frame is warped: the identity test `stack_tile`'s per-frame
/// check makes, folded into the one flag of the tile's byte-cost model
/// (`crate::budget`).
fn any_warped(transforms: &[Transform]) -> bool {
    transforms.iter().any(|t| *t != Transform::identity())
}

/// The device bytes of one `width x height` tile, `warped` when any frame is.
pub fn tile_bytes(
    width: u32,
    height: u32,
    samples_per_pixel: u32,
    method: FuseMethod,
    warped: bool,
    sample_format: SampleFormat,
) -> u64 {
    match method {
        FuseMethod::Laplacian {
            levels,
            range_projection,
        } => {
            let projection =
                range_projection.map_or(0, |_| range_projection_bytes(width, height, warped));
            device_bytes_per_tile(
                width,
                height,
                samples_per_pixel,
                levels,
                warped,
                sample_format,
            ) + projection
        }
        FuseMethod::WeightedAverage { .. } => {
            weighted_average_bytes_per_tile(width, height, samples_per_pixel, warped, sample_format)
        }
        FuseMethod::DepthMap { .. } => {
            depth_map_bytes_per_tile(width, height, samples_per_pixel, warped, sample_format)
        }
    }
}

impl AlignBackend for GpuBackend {
    fn open_ecc(
        &self,
        request: &EccSessionRequest<'_>,
    ) -> Result<Option<Box<dyn EccMomentSession>>, AlgorithmError> {
        ecc::open(
            self.device,
            &self.budget,
            &self.ecc,
            self.integrated,
            request,
        )
    }
}

#[cfg(feature = "gpu-tests")]
impl GpuBackend {
    /// The ECC sampler read back: every sample of `request`'s region through
    /// `warp`, `None` where its taps leave the window. For the parity tests.
    pub fn ecc_sample_values(
        &self,
        request: &EccSessionRequest<'_>,
        warp: &Transform,
    ) -> Result<Vec<Option<f32>>, AlgorithmError> {
        ecc::sample_values(self.device, &self.ecc, request, warp)
    }
}

/// Destroys the shared device once `FF_FORCE_DEVICE_LOST` GPU operations have
/// run -- fused tiles and ECC iterations alike; an absent or unparsable value
/// does nothing. The destroying call returns once the loss is observable.
#[cfg(feature = "gpu-tests")]
pub(crate) fn forced_device_loss(device: &SharedDevice) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static GPU_OPERATIONS: AtomicUsize = AtomicUsize::new(0);

    let Some(after) = std::env::var("FF_FORCE_DEVICE_LOST")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
    else {
        return;
    };
    if GPU_OPERATIONS.fetch_add(1, Ordering::SeqCst) + 1 == after {
        device.force_loss();
    }
}

/// Whether this device attempt is refused: `FF_FORCE_OUT_OF_MEMORY=N` refuses
/// the `N`th attempt once, `N..` every attempt from the `N`th on; fused tiles,
/// sharpness tiles and ECC iterations count alike. An absent or unparsable
/// value refuses nothing.
#[cfg(feature = "gpu-tests")]
pub(crate) fn forced_out_of_memory() -> bool {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

    let Ok(value) = std::env::var("FF_FORCE_OUT_OF_MEMORY") else {
        return false;
    };
    let (digits, from_then_on) = match value.strip_suffix("..") {
        Some(digits) => (digits, true),
        None => (value.as_str(), false),
    };
    let Ok(nth) = digits.parse::<usize>() else {
        return false;
    };
    let attempt = ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
    attempt == nth || (from_then_on && attempt > nth)
}

/// One site class's refusal: lets `after` attempts pass, then refuses every
/// attempt until disarmed.
#[cfg(feature = "gpu-tests")]
struct Refusal {
    attempts: std::sync::atomic::AtomicUsize,
    after: std::sync::atomic::AtomicUsize,
}

#[cfg(feature = "gpu-tests")]
impl Refusal {
    const DISARMED: usize = usize::MAX;

    const fn new() -> Self {
        Self {
            attempts: std::sync::atomic::AtomicUsize::new(0),
            after: std::sync::atomic::AtomicUsize::new(Self::DISARMED),
        }
    }

    fn arm(&self, after: Option<usize>) {
        use std::sync::atomic::Ordering;

        self.attempts.store(0, Ordering::SeqCst);
        self.after
            .store(after.unwrap_or(Self::DISARMED), Ordering::SeqCst);
    }

    fn refused(&self) -> bool {
        use std::sync::atomic::Ordering;

        let after = self.after.load(Ordering::SeqCst);
        after != Self::DISARMED && self.attempts.fetch_add(1, Ordering::SeqCst) >= after
    }
}

#[cfg(feature = "gpu-tests")]
static ALLOCATION_REFUSAL: Refusal = Refusal::new();
#[cfg(feature = "gpu-tests")]
static UPLOAD_REFUSAL: Refusal = Refusal::new();

/// Refuses every buffer and texture creation made through the storage,
/// staging and uniform buffer helpers, the display texture and the display and
/// preview params buffers after `after` have passed, whichever GPU path makes
/// it (the tile and ECC paths included); `None` disarms. A refused creation
/// asks for more than the device allows, so wgpu hands back an invalid
/// resource as it does after a driver refusal.
#[cfg(feature = "gpu-tests")]
pub fn refuse_allocations(after: Option<usize>) {
    ALLOCATION_REFUSAL.arm(after);
}

/// Refuses every upload made through `write_with` and `write_counted`, and the
/// brush preview's result and source writes, after `after` have passed,
/// whichever GPU path makes it (the tile and ECC uploads included); `None`
/// disarms. Both a refused staging view and a refused queue write return the
/// out-of-memory error.
#[cfg(feature = "gpu-tests")]
pub fn refuse_uploads(after: Option<usize>) {
    UPLOAD_REFUSAL.arm(after);
}

/// `size`, or one byte over the device's buffer limit when this allocation is
/// refused.
#[cfg(feature = "gpu-tests")]
pub(crate) fn refused_buffer_size(device: &wgpu::Device, size: u64) -> u64 {
    if ALLOCATION_REFUSAL.refused() {
        device.limits().max_buffer_size + 1
    } else {
        size
    }
}

/// `extent`, or one texel over the device's texture limit in each direction
/// when this allocation is refused.
#[cfg(feature = "gpu-tests")]
pub(crate) fn refused_texture_extent(device: &wgpu::Device, extent: (u32, u32)) -> (u32, u32) {
    if ALLOCATION_REFUSAL.refused() {
        let over = device.limits().max_texture_dimension_2d + 1;
        (over, over)
    } else {
        extent
    }
}

/// Whether this upload is refused.
#[cfg(feature = "gpu-tests")]
pub(crate) fn refused_upload() -> bool {
    UPLOAD_REFUSAL.refused()
}

/// Destroys the shared device inside the `FF_FORCE_DEVICE_LOST_IN_READBACK`th
/// readback, after its map and before its mapped range is read; an absent or
/// unparsable value does nothing.
#[cfg(feature = "gpu-tests")]
pub(crate) fn forced_readback_loss() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static READBACKS: AtomicUsize = AtomicUsize::new(0);

    let Some(after) = std::env::var("FF_FORCE_DEVICE_LOST_IN_READBACK")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
    else {
        return;
    };
    if READBACKS.fetch_add(1, Ordering::SeqCst) + 1 == after
        && let Ok(device) = shared_device()
    {
        device.force_loss();
    }
}

/// Destroys the shared device and panics inside the
/// `FF_FORCE_DEVICE_LOST_IN_UPLOAD`th queue write, as wgpu does when a write
/// after a loss cannot begin its encoder; an absent or unparsable value does
/// nothing.
#[cfg(feature = "gpu-tests")]
pub(crate) fn forced_upload_loss() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static UPLOADS: AtomicUsize = AtomicUsize::new(0);

    let Some(after) = std::env::var("FF_FORCE_DEVICE_LOST_IN_UPLOAD")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
    else {
        return;
    };
    if UPLOADS.fetch_add(1, Ordering::SeqCst) + 1 == after {
        if let Ok(device) = shared_device() {
            device.force_loss();
        }
        panic!("queue write failed: OutOfMemory");
    }
}

/// Stores the `Result` so a failed probe (`GpuError::VramExhausted`) never
/// poisons the lock: every later caller sees the same `Err`.
static GPU_BACKEND: OnceLock<Result<GpuBackend, GpuError>> = OnceLock::new();

/// The process-wide GPU backend, probed once atop [`shared_device`] and
/// capped to `max_vram`. The first caller's `max_vram` wins: later calls
/// reuse the settled result without re-probing.
pub fn gpu_backend_capped(max_vram: Option<u64>) -> Result<&'static GpuBackend, &'static GpuError> {
    let device = shared_device()?;
    GPU_BACKEND
        .get_or_init(|| GpuBackend::probed(device, max_vram))
        .as_ref()
}

/// [`gpu_backend_capped`] with no ceiling.
pub fn gpu_backend() -> Result<&'static GpuBackend, &'static GpuError> {
    gpu_backend_capped(None)
}

/// The backend this process has settled on, `None` while no caller has asked
/// for one. A failed device is reported as its stored `Err` even though
/// [`gpu_backend_capped`] returned before setting the backend. Reads only:
/// asking never opens an adapter.
pub fn settled_backend() -> Option<Result<&'static GpuBackend, &'static GpuError>> {
    match settled_device() {
        Some(Err(err)) => Some(Err(err)),
        _ => GPU_BACKEND.get().map(Result::as_ref),
    }
}

/// Whether this process's VRAM cap is fixed: the backend was probed, the lazy
/// align backend took its `max_vram` at its first use, or the device failed.
/// A cap given after that has no effect. Reads only.
pub fn vram_cap_settled() -> bool {
    GPU_BACKEND.get().is_some()
        || LAZY_ALIGN_BACKEND.get().is_some()
        || LAZY_SHARPNESS_BACKEND.get().is_some()
        || matches!(settled_device(), Some(Err(_)))
}

const CONTINUING_ON_CPU: &str = "; continuing on the CPU path";

/// Resolves whether a stack run over `algorithm_id` takes the GPU path, and
/// a one-line, human-readable account of the choice either way. This crate
/// ships WGSL ports of the three stacking algorithms, so every other id stays
/// on the CPU path without attempting an adapter probe. `request` can force
/// either path; `max_vram` is a ceiling-only cap on the probed device budget.
/// A [`DeviceRequest::Measured`] backend caches its verdicts under
/// `data_dir`. [`DeviceRequest::Gpu`] without a usable adapter is an `Err`
/// naming the adapter failure.
pub fn backend_for(
    algorithm_id: &str,
    request: DeviceRequest,
    max_vram: Option<u64>,
    data_dir: Option<&std::path::Path>,
) -> Result<(Option<&'static MeasuredBackend>, String), String> {
    use focusforge_core::algorithm::StackAlgorithm;
    if ![
        focusforge_core::fuse::laplacian::Laplacian.id(),
        focusforge_core::fuse::weighted_average::WeightedAverage.id(),
        focusforge_core::fuse::depth_map::DepthMap.id(),
    ]
    .contains(&algorithm_id)
    {
        // No adapter attempted, and nothing to report: an algorithm with no
        // GPU kernel stays on the CPU path silently, exactly as if this
        // function had never been called.
        return Ok((None, String::new()));
    }
    if request == DeviceRequest::Cpu {
        return Ok((None, "--cpu given: forcing the CPU path".to_string()));
    }
    match compute_backend(max_vram) {
        Ok(gpu) => {
            // One small allocation per run, kept for the `'static` the
            // pipeline's request requires.
            let backend: &'static MeasuredBackend = Box::leak(Box::new(MeasuredBackend::new(
                gpu,
                request == DeviceRequest::Measured,
                data_dir,
            )));
            Ok((
                Some(backend),
                format!("adapter selected: {}; using the GPU path", gpu.info()),
            ))
        }
        Err(line) if request == DeviceRequest::Gpu => Err(format!(
            "--gpu given, but {}",
            line.strip_suffix(CONTINUING_ON_CPU).unwrap_or(&line)
        )),
        Err(line) => Ok((None, line)),
    }
}

/// The align stage's accelerator, opened on the first ECC level routed to it:
/// the adapter, device and budget come up inside the first
/// [`AlignBackend::open_ecc`] call, so a run whose levels all fall below the
/// offload threshold never touches the GPU. A failed bring-up declines that
/// level and every later one, which then run on the CPU.
pub struct LazyAlignBackend {
    max_vram: Option<u64>,
    announce: fn(&str),
    selected: OnceLock<Option<&'static GpuBackend>>,
    adapter: OnceLock<String>,
}

impl LazyAlignBackend {
    /// The adapter's display once a level has opened it; empty before, and
    /// when the bring-up failed.
    pub fn adapter(&self) -> &OnceLock<String> {
        &self.adapter
    }

    /// Whether the device a level already opened is lost. `false` before any
    /// level has opened it: asking never brings the adapter up.
    pub fn lost(&self) -> bool {
        matches!(self.selected.get(), Some(Some(backend)) if TileBackend::device_lost(*backend))
    }

    /// Brings the backend up on first call and reports the outcome to
    /// `announce` once, as one line.
    fn resolve(&self) -> Option<&'static GpuBackend> {
        *self.selected.get_or_init(|| {
            let (backend, line) = match compute_backend(self.max_vram) {
                Ok(backend) => (
                    Some(backend),
                    format!(
                        "alignment offloads large levels to {}; device budget {} bytes",
                        backend.info(),
                        backend.device_budget().bytes()
                    ),
                ),
                Err(line) => (None, line),
            };
            if let Some(backend) = backend {
                let _ = self.adapter.set(backend.info().to_string());
            }
            (self.announce)(&line);
            backend
        })
    }
}

impl AlignBackend for LazyAlignBackend {
    fn open_ecc(
        &self,
        request: &EccSessionRequest<'_>,
    ) -> Result<Option<Box<dyn EccMomentSession>>, AlgorithmError> {
        match self.resolve() {
            Some(backend) => backend.open_ecc(request),
            None => Ok(None),
        }
    }
}

static LAZY_ALIGN_BACKEND: OnceLock<LazyAlignBackend> = OnceLock::new();

/// [`backend_for`] for the align stage: only the pyramidal ECC aligner has a
/// GPU path, so any other `algorithm_id` stays on the CPU with an empty reason
/// and `no_gpu` with its reason, neither probing an adapter. Otherwise the
/// [`LazyAlignBackend`] shares the [`gpu_backend_capped`] singleton and passes
/// its selection line to `announce` on first use. The line never starts with
/// [`backend_for`]'s `adapter selected: `. The first call's `max_vram` and
/// `announce` win.
pub fn align_backend_for(
    algorithm_id: &str,
    no_gpu: bool,
    max_vram: Option<u64>,
    announce: fn(&str),
) -> (Option<&'static LazyAlignBackend>, String) {
    use focusforge_core::algorithm::AlignAlgorithm;
    if algorithm_id != focusforge_core::align::PyramidalEcc.id() {
        return (None, String::new());
    }
    if no_gpu {
        return (None, "--cpu given: aligning on the CPU".to_string());
    }
    let lazy = LAZY_ALIGN_BACKEND.get_or_init(|| LazyAlignBackend {
        max_vram,
        announce,
        selected: OnceLock::new(),
        adapter: OnceLock::new(),
    });
    (Some(lazy), String::new())
}

/// The stack sharpness passes' accelerator, brought up on the first tile
/// offered to it: a run below the eligibility threshold never touches the
/// GPU. The outcome is logged once; a failed bring-up declines every tile.
pub struct LazySharpnessBackend {
    max_vram: Option<u64>,
    selected: OnceLock<Option<&'static GpuBackend>>,
}

impl LazySharpnessBackend {
    fn resolve(&self) -> Option<&'static GpuBackend> {
        *self
            .selected
            .get_or_init(|| match compute_backend(self.max_vram) {
                Ok(backend) => {
                    tracing::info!(adapter = %backend.info(), "sharpness scores on the GPU");
                    Some(backend)
                }
                Err(line) => {
                    tracing::info!("{line}; sharpness scores on the CPU");
                    None
                }
            })
    }
}

impl SharpnessBackend for LazySharpnessBackend {
    fn device_lost(&self) -> bool {
        matches!(self.selected.get(), Some(Some(backend)) if SharpnessBackend::device_lost(*backend))
    }

    fn score_tile(
        &self,
        reader: &dyn TileReader,
        frame: usize,
        read: Rect,
        samples_per_pixel: u32,
    ) -> Result<Option<Vec<f32>>, AlgorithmError> {
        match self.resolve() {
            Some(backend) => {
                SharpnessBackend::score_tile(backend, reader, frame, read, samples_per_pixel)
            }
            None => Ok(None),
        }
    }

    fn open_scale(
        &self,
        plan: &TilePlan,
        samples_per_pixel: u32,
    ) -> Result<Option<Box<dyn ScalePeaks + '_>>, AlgorithmError> {
        match self.resolve() {
            Some(backend) => SharpnessBackend::open_scale(backend, plan, samples_per_pixel),
            None => Ok(None),
        }
    }
}

static LAZY_SHARPNESS_BACKEND: OnceLock<LazySharpnessBackend> = OnceLock::new();

/// The accelerator for the stack sharpness passes, or `None` when `no_gpu`
/// forces the CPU. No adapter is probed until the first tile of a run that
/// reaches [`SharpnessBackend::min_pixel_frames`]. The first call's
/// `max_vram` wins.
pub fn sharpness_backend_for(
    no_gpu: bool,
    max_vram: Option<u64>,
) -> Option<&'static LazySharpnessBackend> {
    (!no_gpu).then(|| {
        LAZY_SHARPNESS_BACKEND.get_or_init(|| LazySharpnessBackend {
            max_vram,
            selected: OnceLock::new(),
        })
    })
}

/// The backend a stack run computes on, or the one-line reason it computes on
/// the CPU. An adapter of device type `Cpu` is refused before the VRAM probe,
/// which would otherwise allocate system RAM on it. [`gpu_backend_capped`]
/// itself still serves a software adapter to tests.
fn compute_backend(max_vram: Option<u64>) -> Result<&'static GpuBackend, String> {
    let device = shared_device().map_err(cpu_fallback_line)?;
    if !compute_adapter_usable(device.adapter().get_info().device_type) {
        return Err(software_adapter_line(&device.info().name));
    }
    gpu_backend_capped(max_vram).map_err(cpu_fallback_line)
}

/// The first request of the VRAM probe. An integrated adapter's memory is
/// shared host RAM, so the probe asks it for the floor only: reserving more
/// commits memory the run does not use, and its budget never exceeds its
/// integrated cap.
fn probe_start(device_type: wgpu::DeviceType) -> u64 {
    match device_type {
        wgpu::DeviceType::IntegratedGpu => PROBE_MIN_DEVICE_BYTES,
        wgpu::DeviceType::DiscreteGpu
        | wgpu::DeviceType::VirtualGpu
        | wgpu::DeviceType::Cpu
        | wgpu::DeviceType::Other => PROBE_START_MULTIPLE * DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT,
    }
}

/// The budget a backend starts from: the probed bytes, kept on every adapter
/// but an integrated one, whose budget is [`UNCLAIMED_FLOOR`] until a run
/// claims more.
fn settle_device_budget(probed_bytes: u64, device_type: wgpu::DeviceType) -> DeviceBudget {
    match device_type {
        wgpu::DeviceType::IntegratedGpu => DeviceBudget::probed(UNCLAIMED_FLOOR),
        wgpu::DeviceType::DiscreteGpu
        | wgpu::DeviceType::VirtualGpu
        | wgpu::DeviceType::Cpu
        | wgpu::DeviceType::Other => DeviceBudget::probed(probed_bytes),
    }
}

/// Whether an adapter of this type may run fusion and alignment: a software
/// rasterizer is slower than the CPU path.
fn compute_adapter_usable(device_type: wgpu::DeviceType) -> bool {
    match device_type {
        wgpu::DeviceType::Cpu => false,
        wgpu::DeviceType::DiscreteGpu
        | wgpu::DeviceType::IntegratedGpu
        | wgpu::DeviceType::VirtualGpu
        | wgpu::DeviceType::Other => true,
    }
}

/// The one-line fallback message for an adapter [`compute_adapter_usable`]
/// refuses.
fn software_adapter_line(adapter: &str) -> String {
    tracing::info!(adapter, "software adapter refused for compute");
    format!("only a software adapter ({adapter}) is available{CONTINUING_ON_CPU}")
}

/// One short stderr line naming the reason class only: a missing adapter and
/// [`GpuError::VramExhausted`] (an adapter that cannot serve the minimum
/// budget) fall back alike. The driver's full text goes to the log, and to
/// stderr at `-v`.
fn cpu_fallback_line(reason: &GpuError) -> String {
    tracing::info!(%reason, "falling back to the CPU path");
    let class = match reason {
        GpuError::NoAdapter { .. } => "no usable GPU adapter".to_string(),
        GpuError::LimitsShort { .. } => "adapter is short on required limits".to_string(),
        GpuError::RequestDevice(_) => "failed to create wgpu device".to_string(),
        GpuError::TileTooLarge { .. } => "tile exceeds a device limit".to_string(),
        GpuError::KernelValidation { kernel, .. } => format!("kernel {kernel} failed validation"),
        GpuError::Readback { .. } => "readback failed".to_string(),
        GpuError::DeviceLost { .. } => "graphics device lost".to_string(),
        GpuError::DeviceOutOfMemory { .. } => "GPU ran out of device memory mid-run".to_string(),
        GpuError::VramExhausted { floor_bytes, .. } => {
            format!("device cannot serve even the minimum VRAM budget of {floor_bytes} bytes")
        }
    };
    format!("{class}{CONTINUING_ON_CPU}")
}

#[cfg(test)]
mod tests {
    use super::TransformSlots;
    use super::{
        GpuBackend, LazyAlignBackend, align_backend_for, backend_for, compute_adapter_usable,
        cpu_fallback_line, probe_budget, probe_start, settle_device_budget, settled_backend,
        software_adapter_line, tile_bytes, vram_cap_settled,
    };
    use crate::DeviceRequest;
    use crate::budget::{
        DeviceBudget, INTEGRATED_BUDGET_CAP_BYTES, PROBE_MIN_DEVICE_BYTES, ProbeOutcome,
        UNCLAIMED_FLOOR, depth_map_bytes_per_tile, device_bytes_per_tile, integrated_device_budget,
        permit_bytes, range_projection_bytes, tile_shortfall_message,
        weighted_average_bytes_per_tile,
    };
    use crate::device::{GpuError, shared_device};
    use focusforge_core::algorithm::{AlgorithmError, AlignAlgorithm, StackAlgorithm};
    use focusforge_core::align::{PyramidalEcc, Transform};
    use focusforge_core::fuse::depth_map::DepthMap;
    use focusforge_core::fuse::laplacian::Laplacian;
    use focusforge_core::fuse::weighted_average::WeightedAverage;
    use focusforge_core::gpu::{FuseMethod, TileBackend};
    use focusforge_core::params::Provenance;
    use focusforge_core::test_algorithms::MemStack;
    use focusforge_core::tile::{Rect, SampleFormat};

    #[test]
    fn range_projection_bytes_reach_the_tile_model_only_when_on() {
        let off = FuseMethod::Laplacian {
            levels: 2,
            range_projection: None,
        };
        let on = FuseMethod::Laplacian {
            levels: 2,
            range_projection: Some(4),
        };
        for is_warped in [false, true] {
            for format in [SampleFormat::U16, SampleFormat::F32] {
                let base = tile_bytes(40, 24, 3, off, is_warped, format);
                assert_eq!(base, device_bytes_per_tile(40, 24, 3, 2, is_warped, format));
                let bytes = tile_bytes(40, 24, 3, on, is_warped, format);
                assert_eq!(bytes, base + range_projection_bytes(40, 24, is_warped));
                assert!(tile_shortfall_message(40, 24, bytes, bytes - 1).is_some());
                assert!(tile_shortfall_message(40, 24, bytes, bytes).is_none());
            }
        }
    }

    #[test]
    fn cpu_fallback_line_names_the_reason_class_without_detail() {
        let exhausted = GpuError::VramExhausted {
            floor_bytes: 268_435_456,
            detail: "allocation refused".to_string(),
        };
        assert_eq!(
            cpu_fallback_line(&exhausted),
            "device cannot serve even the minimum VRAM budget of 268435456 bytes; \
             continuing on the CPU path"
        );
        let limits = GpuError::LimitsShort {
            detail: "max_buffer_size 1024 < 2048".to_string(),
        };
        assert_eq!(
            cpu_fallback_line(&limits),
            "adapter is short on required limits; continuing on the CPU path"
        );
        let no_adapter = GpuError::NoAdapter {
            reason: "no backend available".to_string(),
        };
        assert_eq!(
            cpu_fallback_line(&no_adapter),
            "no usable GPU adapter; continuing on the CPU path"
        );
    }

    #[test]
    fn cpu_fallback_line_is_one_short_line_for_a_long_driver_message() {
        let reason = (1..=12)
            .map(|n| format!("backend {n}: Err(NotFound) while enumerating adapters"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(reason.len() > 500);
        let line = cpu_fallback_line(&GpuError::NoAdapter { reason });
        assert_eq!(line, "no usable GPU adapter; continuing on the CPU path");
        assert!(!line.contains('\n') && line.len() <= 120, "{line}");
    }

    #[test]
    fn compute_adapter_refuses_only_cpu() {
        use wgpu::DeviceType::{Cpu, DiscreteGpu, IntegratedGpu, Other, VirtualGpu};
        assert!(!compute_adapter_usable(Cpu));
        for hardware in [DiscreteGpu, IntegratedGpu, VirtualGpu, Other] {
            assert!(compute_adapter_usable(hardware), "{hardware:?}");
        }
    }

    #[test]
    fn software_adapter_line_names_the_adapter() {
        for name in [
            "Microsoft Basic Render Driver",
            "llvmpipe (LLVM 19.1.7, 256 bits)",
        ] {
            let line = software_adapter_line(name);
            assert_eq!(
                line,
                format!(
                    "only a software adapter ({name}) is available; continuing on the CPU path"
                )
            );
            assert!(!line.contains('\n') && line.len() <= 120, "{line}");
        }
    }

    #[test]
    fn backend_for_cpu_selection() {
        for max_vram in [None, Some(0)] {
            for id in [Laplacian.id(), WeightedAverage.id(), DepthMap.id()] {
                let (backend, message) =
                    backend_for(id, DeviceRequest::Cpu, max_vram, None).expect("--cpu never fails");
                assert!(backend.is_none());
                assert_eq!(message, "--cpu given: forcing the CPU path", "{id}");
            }

            for request in [
                DeviceRequest::Measured,
                DeviceRequest::Cpu,
                DeviceRequest::Gpu,
            ] {
                let (backend, message) = backend_for("dummy-stack", request, max_vram, None)
                    .expect("an algorithm with no kernel never fails");
                assert!(backend.is_none(), "{request:?}");
                assert!(message.is_empty(), "{request:?}");
            }
        }
    }

    #[test]
    fn a_lazy_align_backend_is_not_lost_before_bring_up() {
        let lazy = LazyAlignBackend {
            max_vram: None,
            announce: |_| panic!("asking whether the device is lost must not bring it up"),
            selected: std::sync::OnceLock::new(),
            adapter: std::sync::OnceLock::new(),
        };
        assert!(!lazy.lost());
        assert!(lazy.selected.get().is_none(), "no adapter was opened");
        assert!(lazy.adapter().get().is_none());
    }

    #[test]
    fn align_backend_for_cpu_selection() {
        for max_vram in [None, Some(0)] {
            let (backend, message) = align_backend_for(PyramidalEcc.id(), true, max_vram, |_| {});
            assert!(backend.is_none());
            assert_eq!(message, "--cpu given: aligning on the CPU");
            assert!(!message.contains("adapter selected: "));

            for no_gpu in [false, true] {
                let (backend, message) = align_backend_for("unsupported", no_gpu, max_vram, |_| {});
                assert!(backend.is_none());
                assert!(message.is_empty());
            }
        }
    }

    #[test]
    fn reading_the_settled_state_never_brings_the_adapter_up() {
        assert!(settled_backend().is_none());
        assert!(!vram_cap_settled());

        let (lazy, _) = align_backend_for(PyramidalEcc.id(), false, None, |_| {});
        assert!(lazy.is_some());
        assert!(vram_cap_settled(), "the lazy align backend fixed its cap");
        assert!(settled_backend().is_none(), "no backend was probed");
    }

    const GIB: u64 = 1 << 30;

    #[test]
    fn probe_start_is_the_floor_only_on_integrated() {
        assert_eq!(
            probe_start(wgpu::DeviceType::IntegratedGpu),
            PROBE_MIN_DEVICE_BYTES
        );
        for device_type in [
            wgpu::DeviceType::DiscreteGpu,
            wgpu::DeviceType::VirtualGpu,
            wgpu::DeviceType::Other,
            wgpu::DeviceType::Cpu,
        ] {
            assert_eq!(probe_start(device_type), 8 * GIB, "{device_type:?}");
        }
    }

    #[test]
    fn an_integrated_start_requests_the_floor_once() {
        let requests = std::sync::Mutex::new(Vec::new());
        let outcome = probe_budget(probe_start(wgpu::DeviceType::IntegratedGpu), |bytes| {
            requests.lock().unwrap().push(bytes);
            Ok(())
        });
        assert_eq!(
            outcome,
            ProbeOutcome::Settled {
                bytes: PROBE_MIN_DEVICE_BYTES,
                attempts: 1
            }
        );
        assert_eq!(*requests.lock().unwrap(), [PROBE_MIN_DEVICE_BYTES]);
    }

    #[test]
    fn settling_keeps_the_probed_bytes_on_every_adapter_but_an_integrated_one() {
        for device_type in [
            wgpu::DeviceType::DiscreteGpu,
            wgpu::DeviceType::VirtualGpu,
            wgpu::DeviceType::Other,
            wgpu::DeviceType::Cpu,
        ] {
            for probed in [8 * GIB, 512 << 20] {
                let settled = settle_device_budget(probed, device_type);
                assert_eq!(settled.bytes(), probed, "{device_type:?} at {probed}");
                assert_eq!(settled.provenance(), Provenance::Host);
            }
        }
        for probed in [8 * GIB, PROBE_MIN_DEVICE_BYTES] {
            let settled = settle_device_budget(probed, wgpu::DeviceType::IntegratedGpu);
            assert_eq!(settled.bytes(), UNCLAIMED_FLOOR);
            assert_eq!(settled.provenance(), Provenance::Host);
        }
    }

    /// A backend over the shared device with the integrated gate, built
    /// without asking the adapter its type; `None` without a device.
    fn integrated_backend(ceiling: Option<u64>) -> Option<GpuBackend> {
        let device = shared_device().ok()?;
        let floor = settle_device_budget(0, wgpu::DeviceType::IntegratedGpu);
        Some(GpuBackend::with_budget(
            device,
            floor,
            ceiling,
            true,
            INTEGRATED_BUDGET_CAP_BYTES,
        ))
    }

    fn claim_at(
        backend: &GpuBackend,
        side: u32,
        tiles_in_flight: usize,
    ) -> Option<focusforge_core::gpu::DeviceClaim> {
        backend.claim_device_budget(
            side,
            side,
            3,
            FuseMethod::Laplacian {
                levels: 5,
                range_projection: None,
            },
            &[],
            SampleFormat::U16,
            tiles_in_flight,
        )
    }

    #[test]
    fn claim_device_budget_is_clamped_to_the_integrated_cap() {
        let Some(backend) = integrated_backend(None) else {
            return;
        };
        assert_eq!(backend.device_budget().bytes(), UNCLAIMED_FLOOR);
        assert_eq!(backend.cap_maximum(), None);

        let model = device_bytes_per_tile(1536, 1536, 3, 5, false, SampleFormat::U16);
        let one_run = integrated_device_budget(model, false, 8);
        assert!(
            one_run > INTEGRATED_BUDGET_CAP_BYTES,
            "eight 1536 px tiles outgrow the cap"
        );
        let first = claim_at(&backend, 1536, 8).expect("an integrated backend claims");
        assert_eq!(first.bytes(), INTEGRATED_BUDGET_CAP_BYTES);
        assert_eq!(first.provenance(), Provenance::Host);
        let second = claim_at(&backend, 2048, 32).expect("a second claim");
        assert_eq!(second.bytes(), INTEGRATED_BUDGET_CAP_BYTES);
        drop((first, second));
        assert_eq!(backend.device_budget().bytes(), UNCLAIMED_FLOOR);
    }

    #[test]
    fn claim_device_budget_under_a_ceiling_only_lowers_the_budget() {
        let Some(below) = integrated_backend(Some(UNCLAIMED_FLOOR / 2)) else {
            return;
        };
        let claim = claim_at(&below, 1536, 8).expect("an integrated backend claims");
        assert_eq!(claim.bytes(), UNCLAIMED_FLOOR / 2);
        assert_eq!(claim.provenance(), Provenance::Explicit);

        let above = integrated_backend(Some(u64::MAX)).expect("the device is up");
        let claim = claim_at(&above, 1536, 8).expect("an integrated backend claims");
        assert_eq!(claim.provenance(), Provenance::Host);
        assert_eq!(claim.bytes(), INTEGRATED_BUDGET_CAP_BYTES);
    }

    #[test]
    fn an_integrated_planner_checks_a_tile_only_against_a_given_ceiling() {
        let Some(open) = integrated_backend(None) else {
            return;
        };
        let check = |backend: &GpuBackend| {
            backend.tile_budget_shortfall(
                1536,
                1536,
                3,
                FuseMethod::Laplacian {
                    levels: 5,
                    range_projection: None,
                },
                &[],
                SampleFormat::U16,
            )
        };
        assert_eq!(check(&open), None, "no ceiling, no budget to exceed");
        let tight = integrated_backend(Some(1 << 20)).expect("the device is up");
        assert!(
            check(&tight).is_some(),
            "a ceiling below one tile refuses it"
        );
    }

    #[test]
    fn claim_device_budget_is_none_on_a_non_integrated_backend() {
        let Ok(backend) = GpuBackend::with_max_device_bytes(8 * GIB) else {
            return;
        };
        assert!(claim_at(&backend, 1536, 8).is_none());
        assert_eq!(backend.cap_maximum(), Some(8 * GIB));
        assert_eq!(backend.device_budget(), DeviceBudget::explicit(8 * GIB));
    }

    fn tiles_at(backend: &GpuBackend, side: u32, transforms: &[Transform]) -> Option<usize> {
        backend.device_tiles_in_flight(
            side,
            side,
            3,
            FuseMethod::Laplacian {
                levels: 5,
                range_projection: None,
            },
            transforms,
            SampleFormat::U16,
        )
    }

    #[test]
    fn device_tiles_in_flight_is_the_most_permits_the_gate_holds_at_its_cap() {
        let warp = [Transform::translation(1.0, 0.0)];
        let Some(open) = integrated_backend(None) else {
            return;
        };
        for (side, warped) in [(1152, true), (2048, true), (1152, false), (2048, false)] {
            let transforms: &[Transform] = if warped { &warp } else { &[] };
            let held = tiles_at(&open, side, transforms).expect("an integrated backend reports");
            let model = device_bytes_per_tile(side, side, 3, 5, warped, SampleFormat::U16);
            // The claim of `held` tiles fits the cap, one more does not.
            assert!(
                integrated_device_budget(model, warped, held) <= INTEGRATED_BUDGET_CAP_BYTES,
                "{side} px warped {warped}: {held}"
            );
            assert!(
                integrated_device_budget(model, warped, held + 1) > INTEGRATED_BUDGET_CAP_BYTES,
                "{side} px warped {warped}: {held}"
            );
        }
        assert!(
            tiles_at(&open, 2048, &[]) > tiles_at(&open, 2048, &warp),
            "an unwarped tile holds fewer permit bytes"
        );
        // No claim is in force, yet the count is the gate at the cap.
        assert_eq!(
            tiles_at(&open, 1152, &warp),
            Some(
                (crate::budget::gate_bytes(INTEGRATED_BUDGET_CAP_BYTES, true)
                    / device_bytes_per_tile(1152, 1152, 3, 5, true, SampleFormat::U16))
                    as usize
            )
        );

        let low = integrated_backend(Some(INTEGRATED_BUDGET_CAP_BYTES / 4)).expect("device is up");
        let held = |backend: &GpuBackend| tiles_at(backend, 1152, &warp).unwrap();
        assert!(held(&low) < held(&open), "a ceiling lowers the count");
        let above = integrated_backend(Some(u64::MAX)).expect("device is up");
        assert_eq!(held(&above), held(&open), "a ceiling above the cap is idle");
    }

    const WEIGHTED: FuseMethod = FuseMethod::WeightedAverage {
        radius: 5,
        exponent: 4.0,
    };

    #[test]
    fn weighted_average_bytes_size_the_tiles_the_device_holds() {
        let warp = [Transform::translation(1.0, 0.0)];
        let Some(open) = integrated_backend(None) else {
            return;
        };
        let mut differs_from_laplacian = false;
        for (side, warped) in [(1152, true), (2048, false), (512, true), (1536, false)] {
            let transforms: &[Transform] = if warped { &warp } else { &[] };
            let model = weighted_average_bytes_per_tile(side, side, 3, warped, SampleFormat::U16);
            let permit = permit_bytes(model, warped, true);
            let held =
                open.device_tiles_in_flight(side, side, 3, WEIGHTED, transforms, SampleFormat::U16);
            assert_eq!(
                held,
                Some((open.budget.gate_bytes_at_cap() / permit) as usize),
                "{side} px warped {warped}"
            );
            differs_from_laplacian |= held
                != open.device_tiles_in_flight(
                    side,
                    side,
                    3,
                    FuseMethod::Laplacian {
                        levels: 5,
                        range_projection: None,
                    },
                    transforms,
                    SampleFormat::U16,
                );
        }
        assert!(
            differs_from_laplacian,
            "the count follows this method's model, not the Laplacian's"
        );
    }

    #[test]
    fn weighted_average_bytes_set_the_shortfall() {
        let model = weighted_average_bytes_per_tile(1536, 1536, 3, false, SampleFormat::U16);
        if integrated_backend(None).is_none() {
            return;
        }
        let shortfall = |ceiling| {
            integrated_backend(Some(ceiling))
                .expect("the device is up")
                .tile_budget_shortfall(1536, 1536, 3, WEIGHTED, &[], SampleFormat::U16)
        };
        assert_eq!(shortfall(model), None);
        assert_eq!(
            shortfall(model - 1),
            tile_shortfall_message(1536, 1536, model, model - 1)
        );
        assert!(shortfall(model - 1).is_some());
    }

    const DEPTH: FuseMethod = FuseMethod::DepthMap {
        score_radius: 3,
        smoothing_radius: 11,
    };

    #[test]
    fn depth_map_bytes_size_the_tiles_the_device_holds() {
        let warp = [Transform::translation(1.0, 0.0)];
        let Some(open) = integrated_backend(None) else {
            return;
        };
        let mut differs_from_weighted = false;
        for (side, warped) in [(1152, true), (2048, false), (512, true), (1536, false)] {
            let transforms: &[Transform] = if warped { &warp } else { &[] };
            let model = depth_map_bytes_per_tile(side, side, 3, warped, SampleFormat::U16);
            let permit = permit_bytes(model, warped, true);
            let held =
                open.device_tiles_in_flight(side, side, 3, DEPTH, transforms, SampleFormat::U16);
            assert_eq!(
                held,
                Some((open.budget.gate_bytes_at_cap() / permit) as usize),
                "{side} px warped {warped}"
            );
            differs_from_weighted |= held
                != open.device_tiles_in_flight(
                    side,
                    side,
                    3,
                    WEIGHTED,
                    transforms,
                    SampleFormat::U16,
                );
        }
        assert!(
            differs_from_weighted,
            "the count follows this method's model, not the weighted average's"
        );
    }

    #[test]
    fn depth_map_bytes_set_the_shortfall() {
        let model = depth_map_bytes_per_tile(1536, 1536, 3, false, SampleFormat::U16);
        if integrated_backend(None).is_none() {
            return;
        }
        let shortfall = |ceiling| {
            integrated_backend(Some(ceiling))
                .expect("the device is up")
                .tile_budget_shortfall(1536, 1536, 3, DEPTH, &[], SampleFormat::U16)
        };
        assert_eq!(shortfall(model), None);
        assert_eq!(
            shortfall(model - 1),
            tile_shortfall_message(1536, 1536, model, model - 1)
        );
    }

    #[test]
    fn a_weighted_average_tile_the_device_cannot_finish_is_no_device_loss() {
        let Ok(backend) = GpuBackend::with_max_device_bytes(8 * GIB) else {
            return;
        };
        // Scores far past the 16-bit window ceiling.
        let frame = |offset: usize| -> Vec<f32> {
            (0..256)
                .map(|i| {
                    if (i + offset).is_multiple_of(2) {
                        0.0
                    } else {
                        1.0e6
                    }
                })
                .collect()
        };
        let frames = MemStack::new(16, 16, 1, vec![frame(0), frame(1)]);
        let rect = Rect::new(0, 0, 16, 16);
        let error = backend
            .warp_fuse_tile_f32(
                &frames,
                (16, 16),
                &TransformSlots::from(vec![Transform::identity(); 2]),
                rect,
                rect,
                1,
                WEIGHTED,
            )
            .expect_err("the tile finishes on the host");
        assert!(
            matches!(error, AlgorithmError::HostRequired { .. }),
            "{error}"
        );
        assert!(!backend.device_lost(), "a host-required tile is no loss");
    }

    #[test]
    fn only_warped_tiles_on_a_discrete_adapter_keep_host_workers() {
        let (Ok(device), Some(integrated)) = (shared_device(), integrated_backend(None)) else {
            return;
        };
        let discrete = GpuBackend::with_budget(
            device,
            DeviceBudget::explicit(8 * GIB),
            None,
            false,
            INTEGRATED_BUDGET_CAP_BYTES,
        );
        let warp = [Transform::translation(1.0, 0.0)];
        let methods = [
            FuseMethod::Laplacian {
                levels: 5,
                range_projection: None,
            },
            WEIGHTED,
            DEPTH,
        ];
        for method in methods {
            assert!(
                discrete.derived_tiles_keep_host_workers(method, &warp),
                "{method:?} warped, discrete"
            );
            assert!(
                !discrete.derived_tiles_keep_host_workers(method, &[]),
                "{method:?} unwarped, discrete"
            );
            assert!(
                !integrated.derived_tiles_keep_host_workers(method, &warp),
                "{method:?} warped, integrated"
            );
            assert!(
                !integrated.derived_tiles_keep_host_workers(method, &[]),
                "{method:?} unwarped, integrated"
            );
        }
    }

    #[test]
    fn device_tiles_in_flight_on_a_discrete_backend_follows_its_budget_and_ceiling() {
        let Ok(device) = shared_device() else {
            return;
        };
        let backend = |ceiling| {
            GpuBackend::with_budget(
                device,
                DeviceBudget::explicit(8 * GIB),
                ceiling,
                false,
                INTEGRATED_BUDGET_CAP_BYTES,
            )
        };
        let model = device_bytes_per_tile(1536, 1536, 3, 5, false, SampleFormat::U16);
        assert_eq!(
            tiles_at(&backend(None), 1536, &[]),
            Some((8 * GIB / model) as usize)
        );
        assert_eq!(
            tiles_at(&backend(Some(2 * GIB)), 1536, &[]),
            Some((2 * GIB / model) as usize),
            "a ceiling lowers it"
        );
        assert_eq!(
            tiles_at(&backend(Some(64 * GIB)), 1536, &[]),
            tiles_at(&backend(None), 1536, &[]),
            "a ceiling above the budget is idle"
        );
    }
}
