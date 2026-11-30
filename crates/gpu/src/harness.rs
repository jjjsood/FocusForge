// SPDX-License-Identifier: GPL-3.0-or-later

//! A per-sample gain and clamp kernel, deliberately arithmetically obvious
//! so a wrong kernel is never confused with a wrong buffer layout.
//!
//! Every kernel in this crate is loaded from a sibling `.wgsl` file via
//! `include_str!`, never a Rust string literal --
//! [`harness_gain.wgsl`](../src/harness_gain.wgsl) is the example.

use std::sync::{Arc, OnceLock};

use focusforge_core::algorithm::{AlgorithmError, TileOutput, TileReader};
use focusforge_core::align::warp::WarpedTile;
use focusforge_core::align::{AlignError, Transform};
use focusforge_core::gpu::{
    AlignBackend, BackendInfo, EccMomentSession, EccSessionRequest, ScalePeaks, SharpnessBackend,
    TileBackend,
};
use focusforge_core::sharpness_map::BINS;
use focusforge_core::tile::{Rect, SampleFormat, Tile, TilePlan};

use crate::budget::{
    DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT, DeviceBudget, OwnedPermit, PROBE_START_MULTIPLE,
    ProbeOutcome, VramBudget, buffer_limit_shortfalls, device_bytes_per_tile,
    dispatch_limit_shortfall, gate_bytes, largest_buffer_bytes, max_tile_side, permit_bytes,
    probe_budget, sharpness_bytes_per_tile, tile_shortfall_message,
};
use crate::device::{GpuError, SharedDevice, block_on, settled_device, shared_device};
use crate::ecc::{self, EccState};
use crate::errors;
use crate::fuse::{self, FusedSample, FusionPipelines};
use crate::pack::{packed_len, unpack_samples};
use crate::pipeline::{
    Pipeline, build_pipeline, run_pass, storage_entry, uniform_entry, upload_params,
};
use crate::transfer::{
    contain_device_loss, create_storage_buffer, download_buffer, download_f32, operation_lost,
    upload_tile,
};
use crate::vram::WgpuAllocProbe;
use crate::warp::{self, WarpPipelines};

/// [`TileBackend`] for this crate's kernels: `self_check`, `fuse_tile`,
/// `warp_tile` and `warp_fuse_tile` on one type. Each pipeline is built
/// lazily on first use; bind groups are rebuilt per call because each call
/// uploads fresh buffers.
pub struct GpuBackend {
    device: &'static SharedDevice,
    pipeline: OnceLock<Pipeline>,
    fuse_pipelines: FusionPipelines,
    warp_pipelines: WarpPipelines,
    /// The VRAM working-set budget: built eagerly (no `OnceLock`),
    /// because [`VramBudget::acquire`] needs no geometry at construction --
    /// each call takes the calling tile's own byte cost. See
    /// [`Self::with_max_device_bytes`] for the non-singleton constructor a
    /// test uses to drive a deliberately tiny ceiling.
    budget: Arc<VramBudget>,
    /// Whether the adapter is integrated, which scales a tile's permit bytes
    /// by its kind ([`permit_bytes`]).
    integrated: bool,
    /// The settled budget and its provenance, reported through
    /// [`Self::device_budget`].
    device_budget: DeviceBudget,
    /// The budget before any ceiling, reported through
    /// [`Self::probed_budget`].
    probed_budget: DeviceBudget,
    /// The ECC alignment kernels and the templates their sessions share.
    ecc: EccState,
}

impl GpuBackend {
    fn with_budget(
        device: &'static SharedDevice,
        device_budget: DeviceBudget,
        probed_budget: DeviceBudget,
        integrated: bool,
    ) -> Self {
        GpuBackend {
            device,
            pipeline: OnceLock::new(),
            fuse_pipelines: FusionPipelines::new(),
            warp_pipelines: WarpPipelines::new(),
            budget: Arc::new(VramBudget::new(gate_bytes(
                device_budget.bytes(),
                integrated,
            ))),
            integrated,
            device_budget,
            probed_budget,
            ecc: EccState::default(),
        }
    }

    /// Probes the device for a working budget
    /// ([`probe_budget`] over a real [`WgpuAllocProbe`]), limits it for an
    /// integrated adapter ([`settle_device_budget`]), applies `ceiling`
    /// (never raising, only ever lowering -- [`DeviceBudget::capped_to`]),
    /// and builds the backend. `Err(GpuError::VramExhausted)` when the probe
    /// refused all the way down to `crate::budget::PROBE_MIN_DEVICE_BYTES`:
    /// the device cannot serve even the smallest budget -- only this
    /// startup case falls back to the CPU path; a mid-run exhaustion after
    /// this probe already succeeded does not.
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
        let (in_force, settled) = settle_device_budget(probed_bytes, device_type, ceiling);
        let integrated = device_type == wgpu::DeviceType::IntegratedGpu;
        Ok(GpuBackend::with_budget(
            device, in_force, settled, integrated,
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
        Ok(GpuBackend::with_budget(device, budget, budget, false))
    }

    /// The budget wrapping [`Self::warp_fuse_tile`]'s dispatch -- the
    /// observable a test reads `peak_in_flight()` / `limit_for()` off.
    pub fn budget(&self) -> &VramBudget {
        &self.budget
    }

    /// The settled device-byte budget and where it came from.
    pub fn device_budget(&self) -> DeviceBudget {
        self.device_budget
    }

    /// The device-byte budget the probe settled on, before any ceiling: the
    /// most a ceiling can usefully name. [`Self::device_budget`] is this
    /// lowered by the ceiling the backend was built with.
    pub fn probed_budget(&self) -> DeviceBudget {
        self.probed_budget
    }

    /// Refuses a `width x height` read rect at `samples_per_pixel` whose
    /// largest buffer or widest 1-D dispatch (one invocation per sample) the
    /// device's limits cannot take -- what wgpu validates a dispatch against,
    /// not the adapter's own headroom, which the message only names.
    fn check_tile(
        &self,
        width: u32,
        height: u32,
        samples_per_pixel: u32,
        warped: bool,
    ) -> Result<(), GpuError> {
        let limits = self.device.limits();
        let largest = largest_buffer_bytes(width, height, samples_per_pixel, warped);
        let mut shortfalls = buffer_limit_shortfalls(
            largest,
            limits.max_storage_buffer_binding_size,
            limits.max_buffer_size,
        );
        let invocations = u64::from(width) * u64::from(height) * u64::from(samples_per_pixel);
        shortfalls.extend(dispatch_limit_shortfall(
            invocations,
            limits.max_compute_workgroups_per_dimension,
        ));
        if shortfalls.is_empty() {
            Ok(())
        } else {
            Err(GpuError::tile_too_large(
                &shortfalls,
                &self.device.adapter_limits(),
            ))
        }
    }

    fn pipeline(&self) -> &Pipeline {
        self.pipeline.get_or_init(|| {
            build_pipeline(
                self.device.device(),
                include_str!("harness_gain.wgsl"),
                "focusforge-gpu-harness-gain",
                "main",
                &[
                    storage_entry(0, true),
                    storage_entry(1, false),
                    uniform_entry(2),
                ],
            )
        })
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
            limits.max_compute_workgroups_per_dimension,
            limits.max_storage_buffer_binding_size,
            limits.max_buffer_size,
        )
    }

    fn tile_budget_shortfall(
        &self,
        width: u32,
        height: u32,
        samples_per_pixel: u32,
        levels: u32,
        transforms: &[Transform],
        sample_format: SampleFormat,
    ) -> Option<String> {
        let (bytes, _) = tile_bytes(
            width,
            height,
            samples_per_pixel,
            levels,
            transforms,
            sample_format,
        );
        tile_shortfall_message(width, height, bytes, self.device_budget.bytes())
    }

    fn self_check(
        &self,
        reader: &dyn TileReader,
        frame: usize,
        rect: Rect,
        samples_per_pixel: u32,
        gain: f32,
    ) -> Result<Tile, AlgorithmError> {
        self.check_tile(rect.width, rect.height, samples_per_pixel, false)?;
        let sample_count = (rect.width * rect.height * samples_per_pixel) as usize;
        let mut samples = vec![0u16; sample_count];
        reader.read_tile_into(frame, rect, &mut samples)?;
        let tile = Tile {
            rect,
            samples_per_pixel,
            samples,
        };

        let device = self.device.device();
        let queue = self.device.queue();

        let word_count = (packed_len(sample_count) / 4) as u32;
        let byte_len = u64::from(word_count) * 4;

        let src_buffer = upload_tile(device, queue, &tile);
        let dst_buffer = create_storage_buffer(device, byte_len, "focusforge-gpu-harness-dst");

        let mut params = [0u8; 16];
        params[0..4].copy_from_slice(&word_count.to_le_bytes());
        params[4..8].copy_from_slice(&(sample_count as u32).to_le_bytes());
        params[8..12].copy_from_slice(&gain.to_le_bytes());
        let params_buffer = upload_params(device, queue, &params);

        let pipeline = self.pipeline();
        let entries = [
            wgpu::BindGroupEntry {
                binding: 0,
                resource: src_buffer.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: dst_buffer.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: params_buffer.as_entire_binding(),
            },
        ];
        run_pass(
            device,
            queue,
            pipeline,
            &entries,
            word_count,
            "focusforge-gpu-harness-pass",
        );

        let bytes = download_buffer(device, queue, &dst_buffer, byte_len)?;
        let samples = unpack_samples(&bytes, sample_count);

        Ok(Tile {
            rect,
            samples_per_pixel,
            samples,
        })
    }

    fn fuse_tile(
        &self,
        reader: &dyn TileReader,
        frame_count: usize,
        rect: Rect,
        samples_per_pixel: u32,
        levels: u32,
    ) -> Result<TileOutput, AlgorithmError> {
        self.check_tile(rect.width, rect.height, samples_per_pixel, false)?;
        fuse::fuse_tile_gpu(
            self.device,
            reader,
            &self.fuse_pipelines,
            frame_count,
            rect,
            samples_per_pixel,
            levels,
            &[],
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
    ) -> Result<WarpedTile, AlignError> {
        self.check_tile(dst.width, dst.height, samples_per_pixel, true)?;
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
        transforms: &[Transform],
        rect: Rect,
        samples_per_pixel: u32,
        levels: u32,
    ) -> Result<TileOutput, AlgorithmError> {
        self.warp_fuse::<u16>(reader, frame, transforms, rect, samples_per_pixel, levels)
    }

    fn warp_fuse_tile_f32(
        &self,
        reader: &dyn TileReader,
        frame: (u32, u32),
        transforms: &[Transform],
        rect: Rect,
        samples_per_pixel: u32,
        levels: u32,
    ) -> Result<TileOutput<f32>, AlgorithmError> {
        self.warp_fuse::<f32>(reader, frame, transforms, rect, samples_per_pixel, levels)
    }

    fn device_lost(&self) -> bool {
        self.device.lost()
    }

    fn device_lost_reason(&self) -> Option<String> {
        errors::compute_device_lost_detail().map(str::to_owned)
    }
}

impl GpuBackend {
    /// The body of [`TileBackend::warp_fuse_tile`] and
    /// [`TileBackend::warp_fuse_tile_f32`]: the budget permit and error
    /// scopes around one tile, read back as `O`.
    fn warp_fuse<O: FusedSample>(
        &self,
        reader: &dyn TileReader,
        frame: (u32, u32),
        transforms: &[Transform],
        rect: Rect,
        samples_per_pixel: u32,
        levels: u32,
    ) -> Result<TileOutput<O>, AlgorithmError> {
        let (bytes, warped) = tile_bytes(
            rect.width,
            rect.height,
            samples_per_pixel,
            levels,
            transforms,
            reader.sample_format(),
        );
        self.check_tile(rect.width, rect.height, samples_per_pixel, warped)?;

        self.scoped(permit_bytes(bytes, warped, self.integrated), || {
            crate::stack_tile::warp_fuse_tile_gpu::<O>(
                self.device,
                &self.warp_pipelines,
                &self.fuse_pipelines,
                reader,
                frame,
                transforms,
                rect,
                samples_per_pixel,
                levels,
                self.integrated,
            )
        })
    }

    /// Runs one tile's device work under a budget permit of `bytes` and the
    /// error scopes.
    fn scoped<T>(
        &self,
        bytes: u64,
        run: impl FnOnce() -> Result<T, AlgorithmError>,
    ) -> Result<T, AlgorithmError> {
        let _permit = self.budget.acquire(bytes);

        // Both scopes are pushed and popped on this one rayon worker: wgpu
        // routes an error to the innermost matching scope of the *raising*
        // thread. One pair per tile, never per pyramid level -- a validation
        // error names its kernel from the dispatch label instead.
        let device = self.device.device();
        let result = errors::with_compute_validation_scope(device, || {
            let scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
            let result = contain_device_loss(device, operation_lost, run)
                .map_err(AlgorithmError::from)
                .and_then(std::convert::identity);
            let oom = block_on(scope.pop());
            match oom {
                // `result`'s `Ok` value is discarded even if the dispatch
                // otherwise "succeeded": after an OOM, `create_buffer` has
                // handed back error buffers whose use raises *validation*
                // errors, which route to a different filter. A mid-run
                // exhaustion fails the run; it never falls back to the host.
                Some(err) => Err(GpuError::DeviceOutOfMemory {
                    detail: err.to_string(),
                }
                .into()),
                None => result,
            }
        })
        .map_err(AlgorithmError::from)
        .and_then(std::convert::identity);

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
            .check_tile(read.width, read.height, samples_per_pixel, false)
            .map_err(|error| tracing::info!(%error, "sharpness tile declined"))
            .is_ok()
            && bytes <= self.device_budget.bytes();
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
                .check_tile(widest, tallest, samples_per_pixel, false)
                .map_err(|error| tracing::info!(%error, "sharpness scale declined"))
                .is_ok()
            && retained + tile_bytes <= self.budget.max_bytes()
            && self.budget.limit_for(tile_bytes) >= 2;
        if !fits {
            return Ok(None);
        }
        let peaks = self.scoped(retained, || {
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
        self.backend.scoped(bytes, || {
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
        backend.scoped(bytes, || {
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
        backend.scoped(pixels as u64 * 4, || {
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

/// The device bytes of one `width x height` tile, and whether any frame is
/// warped. The identity test is the one `stack_tile`'s per-frame check makes,
/// folded into one flag for the whole tile's byte-cost model (`crate::budget`).
fn tile_bytes(
    width: u32,
    height: u32,
    samples_per_pixel: u32,
    levels: u32,
    transforms: &[Transform],
    sample_format: SampleFormat,
) -> (u64, bool) {
    let warped = transforms.iter().any(|t| *t != Transform::identity());
    (
        device_bytes_per_tile(
            width,
            height,
            samples_per_pixel,
            levels,
            warped,
            sample_format,
        ),
        warped,
    )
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

/// Resolves whether a stack run over `algorithm_id` takes the GPU path, and
/// a one-line, human-readable account of the choice either way. This crate
/// ships a WGSL port of exactly one stacking algorithm, so every other id
/// stays on the CPU path without attempting an adapter probe. `no_gpu`
/// forces the CPU path regardless of `algorithm_id`; `max_vram` is a
/// ceiling-only cap on the probed device budget.
pub fn backend_for(
    algorithm_id: &str,
    no_gpu: bool,
    max_vram: Option<u64>,
) -> (Option<&'static GpuBackend>, String) {
    use focusforge_core::algorithm::StackAlgorithm;
    if algorithm_id != focusforge_core::fuse::laplacian::Laplacian.id() {
        // No adapter attempted, and nothing to report: an algorithm with no
        // GPU kernel stays on the CPU path silently, exactly as if this
        // function had never been called.
        return (None, String::new());
    }
    if no_gpu {
        return (None, "--cpu given: forcing the CPU path".to_string());
    }
    match compute_backend(max_vram) {
        Ok(backend) => (
            Some(backend),
            format!("adapter selected: {}; using the GPU path", backend.info()),
        ),
        Err(line) => (None, line),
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

/// Largest device budget an integrated adapter settles at. Its memory is
/// shared host RAM, so the allocation probe succeeds at startup for memory
/// the run later needs. On an Intel UHD 620 laptop an 18-frame 15 MP stack
/// lost the device with 2 GiB or more and finished with 1 GiB.
const INTEGRATED_MAX_DEVICE_BYTES: u64 = 1 << 30;

/// The first request of the VRAM probe: an integrated adapter's budget is
/// limited to [`INTEGRATED_MAX_DEVICE_BYTES`] anyway, so asking for more only
/// commits shared host memory the run never uses. The start never depends on
/// `--max-vram`, because the probed budget is reported before any ceiling.
fn probe_start(device_type: wgpu::DeviceType) -> u64 {
    match device_type {
        wgpu::DeviceType::IntegratedGpu => INTEGRATED_MAX_DEVICE_BYTES,
        wgpu::DeviceType::DiscreteGpu
        | wgpu::DeviceType::VirtualGpu
        | wgpu::DeviceType::Cpu
        | wgpu::DeviceType::Other => PROBE_START_MULTIPLE * DEFAULT_MAX_DEVICE_BYTES_IN_FLIGHT,
    }
}

/// The device budget in force and the probed budget it was derived from, in
/// that order. An integrated adapter's probed bytes are limited to
/// [`INTEGRATED_MAX_DEVICE_BYTES`], other adapters' are kept; `ceiling`
/// (`--max-vram`) only ever lowers the budget in force.
fn settle_device_budget(
    probed_bytes: u64,
    device_type: wgpu::DeviceType,
    ceiling: Option<u64>,
) -> (DeviceBudget, DeviceBudget) {
    let bytes = match device_type {
        wgpu::DeviceType::IntegratedGpu => probed_bytes.min(INTEGRATED_MAX_DEVICE_BYTES),
        wgpu::DeviceType::DiscreteGpu
        | wgpu::DeviceType::VirtualGpu
        | wgpu::DeviceType::Cpu
        | wgpu::DeviceType::Other => probed_bytes,
    };
    let probed = DeviceBudget::probed(bytes);
    (probed.capped_to(ceiling), probed)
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
    format!("only a software adapter ({adapter}) is available; continuing on the CPU path")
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
    format!("{class}; continuing on the CPU path")
}

#[cfg(test)]
mod tests {
    use super::{
        INTEGRATED_MAX_DEVICE_BYTES, LazyAlignBackend, align_backend_for, backend_for,
        compute_adapter_usable, cpu_fallback_line, probe_start, settle_device_budget,
        settled_backend, software_adapter_line, vram_cap_settled,
    };
    use crate::device::GpuError;
    use focusforge_core::algorithm::{AlignAlgorithm, StackAlgorithm};
    use focusforge_core::align::PyramidalEcc;
    use focusforge_core::fuse::laplacian::Laplacian;
    use focusforge_core::params::Provenance;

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
            let (backend, message) = backend_for(Laplacian.id(), true, max_vram);
            assert!(backend.is_none());
            assert_eq!(message, "--cpu given: forcing the CPU path");

            for no_gpu in [false, true] {
                let (backend, message) = backend_for("unsupported", no_gpu, max_vram);
                assert!(backend.is_none());
                assert!(message.is_empty());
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
    fn probe_start_is_the_integrated_ceiling_only_on_integrated() {
        assert_eq!(
            probe_start(wgpu::DeviceType::IntegratedGpu),
            INTEGRATED_MAX_DEVICE_BYTES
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
    fn integrated_budget_leaves_every_other_device_type_at_the_probed_bytes() {
        for device_type in [
            wgpu::DeviceType::DiscreteGpu,
            wgpu::DeviceType::VirtualGpu,
            wgpu::DeviceType::Other,
            wgpu::DeviceType::Cpu,
        ] {
            for probed in [8 * GIB, 512 << 20] {
                let (in_force, settled) = settle_device_budget(probed, device_type, None);
                assert_eq!(settled.bytes(), probed, "{device_type:?} at {probed}");
                assert_eq!(settled.provenance(), Provenance::Host);
                assert_eq!(in_force, settled);
            }
        }
    }

    #[test]
    fn integrated_budget_clamps_to_the_ceiling_and_keeps_a_lower_probe() {
        let (in_force, settled) =
            settle_device_budget(8 * GIB, wgpu::DeviceType::IntegratedGpu, None);
        assert_eq!(settled.bytes(), INTEGRATED_MAX_DEVICE_BYTES);
        assert_eq!(settled.provenance(), Provenance::Host);
        assert_eq!(in_force, settled);

        let floor = INTEGRATED_MAX_DEVICE_BYTES / 4;
        let (_, settled) = settle_device_budget(floor, wgpu::DeviceType::IntegratedGpu, None);
        assert_eq!(settled.bytes(), floor);
        assert_eq!(settled.provenance(), Provenance::Host);
    }

    #[test]
    fn integrated_budget_max_vram_only_lowers_it() {
        let half = INTEGRATED_MAX_DEVICE_BYTES / 2;
        let (in_force, settled) =
            settle_device_budget(8 * GIB, wgpu::DeviceType::IntegratedGpu, Some(half));
        assert_eq!(in_force.bytes(), half);
        assert_eq!(in_force.provenance(), Provenance::Explicit);
        assert_eq!(settled.bytes(), INTEGRATED_MAX_DEVICE_BYTES);

        for ceiling in [2 * INTEGRATED_MAX_DEVICE_BYTES, u64::MAX] {
            let (in_force, _) =
                settle_device_budget(8 * GIB, wgpu::DeviceType::IntegratedGpu, Some(ceiling));
            assert_eq!(in_force.bytes(), INTEGRATED_MAX_DEVICE_BYTES);
            assert_eq!(in_force.provenance(), Provenance::Host);
        }
    }
}
