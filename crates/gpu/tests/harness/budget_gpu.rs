// SPDX-License-Identifier: GPL-3.0-only

//! GPU-gated coverage of the VRAM working-set budget (`focusforge_gpu::budget`). A deliberately
//! tiny device budget must serialize `warp_fuse_tile` to one tile in flight
//! at a time while the pipeline still produces the same result
//! (`tiny_budget_serializes_tiles_and_keeps_the_result`), and the device's
//! byte model brackets the allocator's own peak for every fuse method, warped
//! and unwarped, at every tile side the planner picks
//! (`device_byte_model_matches_the_allocator_for_every_method`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use focusforge_core::algorithm::{AlgorithmError, ReadBuf, ReadReq, StackAlgorithm, TileReader};
use focusforge_core::align::{Transform, TransformSlots};
use focusforge_core::gpu::{FuseMethod, TileBackend};
use focusforge_core::io::TiffStack;
use focusforge_core::params::{ParamValue, ParamValues, StackContext};
use focusforge_core::pipeline::plan_tile_size;
use focusforge_core::registry::find_stack;
use focusforge_core::test_algorithms::MemStack;
use focusforge_core::tile::{
    HostBudget, Rect, SampleFormat, TileConsumer, TileJob, TilePlan, TileScheduler,
    TileSchedulerOptions,
};
use focusforge_gpu::budget::{
    INTEGRATED_BUDGET_CAP_BYTES, device_bytes_per_tile, gate_bytes, max_tile_side, permit_bytes,
    projects_range, range_projection_bytes, resident_frame_bytes,
};
use focusforge_gpu::device::SharedDevice;
use focusforge_gpu::harness::{GpuBackend, gpu_backend, tile_bytes};

use crate::common::{self, levels_only, non_identity_transforms};

const LEVELS: u32 = 5;

type TileKey = (u32, u32, u32, u32);
type TileOutputSamples = (Vec<u16>, Vec<u16>);

/// Calls [`TileBackend::warp_fuse_tile`] per job and collects
/// `(samples, zmap)` per read rect; no TIFF sink.
struct CollectingConsumer<'a> {
    backend: &'a dyn TileBackend,
    reader: &'a dyn TileReader,
    frame: (u32, u32),
    transforms: Vec<Transform>,
    samples_per_pixel: u32,
    levels: u32,
    out: Mutex<BTreeMap<TileKey, TileOutputSamples>>,
}

impl TileConsumer for CollectingConsumer<'_> {
    fn consume(&self, job: &TileJob<'_>) -> Result<(), AlgorithmError> {
        let rect = job.read_rect();
        let output = self.backend.warp_fuse_tile(
            self.reader,
            self.frame,
            &TransformSlots::from(self.transforms.as_slice()),
            rect,
            rect,
            self.samples_per_pixel,
            FuseMethod::Laplacian {
                levels: self.levels,
                range_projection: None,
            },
        )?;
        let key = (rect.x, rect.y, rect.width, rect.height);
        self.out
            .lock()
            .unwrap()
            .insert(key, (output.tile.samples, output.zmap));
        Ok(())
    }

    fn supplies_own_pixels(&self) -> bool {
        true
    }
}

fn scratch_base(label: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("budget_gpu_scratch_{label}"))
}

/// Runs the whole `fixtures/mantis-512` plan (2x2 tiles at `tile_size = 512,
/// levels = 5`, 160 px margin -- the same geometry `parity_pipeline.rs`'s `run_gpu`
/// establishes) through `backend`, returning every tile's composite samples
/// and Z-Map keyed by its read rect.
fn fuse_every_tile(backend: &dyn TileBackend, label: &str) -> BTreeMap<TileKey, TileOutputSamples> {
    let stack = TiffStack::open(common::mantis_512_dir()).expect("open mantis-512 fixture");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let frame_count = stack.len();
    let stack_ctx = StackContext::new(frame_count, width, height, spp);

    let options = crate::parity_pipeline::laplacian_options(scratch_base(label));
    let scheduler =
        TileScheduler::new(&stack, stack_ctx, spp, &options).expect("scheduler must build");

    let consumer = CollectingConsumer {
        backend,
        reader: &stack,
        frame: (width, height),
        transforms: non_identity_transforms(frame_count),
        samples_per_pixel: spp,
        levels: LEVELS,
        out: Mutex::new(BTreeMap::new()),
    };
    scheduler.run(&consumer).expect("gpu run must succeed");
    consumer.out.into_inner().unwrap()
}

#[test]
fn tiny_budget_serializes_tiles_and_keeps_the_result() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let default_backend = gpu_backend().expect("gpu backend");
    let default_result = fuse_every_tile(default_backend, "default");
    // Diagnostic only: the test binary runs its tests in parallel over one
    // device, so the default backend's own peak/limit are printed, never
    // asserted.
    println!(
        "default backend: peak_in_flight={}",
        default_backend.budget().peak_in_flight()
    );

    let tiny_backend = GpuBackend::with_max_device_bytes(1).expect("tiny gpu backend");
    let tiny_result = fuse_every_tile(&tiny_backend, "tiny");

    // The fixture-scale per-tile byte cost (512x512x3, warped).
    let bytes = device_bytes_per_tile(512, 512, 3, LEVELS, true, SampleFormat::U16);
    assert_eq!(tiny_backend.budget().peak_in_flight(), 1);
    assert_eq!(tiny_backend.budget().limit_for(bytes), 1);
    assert_eq!(
        default_result, tiny_result,
        "a tiny device budget must not change a single tile's composite samples or Z-Map"
    );
}

/// A device budget exactly one tile's model bytes asks no fallback; one byte
/// less names the tile's bytes and the CPU path; identity transforms cost less
/// than warped ones.
#[test]
fn a_tile_above_the_device_budget_reports_a_shortfall() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let transforms = non_identity_transforms(2);
    let bytes = device_bytes_per_tile(512, 512, 3, LEVELS, true, SampleFormat::U16);

    let at_budget = GpuBackend::with_max_device_bytes(bytes).expect("gpu backend");
    assert_eq!(
        at_budget.tile_budget_shortfall(
            512,
            512,
            3,
            FuseMethod::Laplacian {
                levels: LEVELS,
                range_projection: None
            },
            &transforms,
            SampleFormat::U16
        ),
        None
    );

    let below = GpuBackend::with_max_device_bytes(bytes - 1).expect("gpu backend");
    let message = below
        .tile_budget_shortfall(
            512,
            512,
            3,
            FuseMethod::Laplacian {
                levels: LEVELS,
                range_projection: None,
            },
            &transforms,
            SampleFormat::U16,
        )
        .expect("a budget one byte short is a shortfall");
    assert!(message.contains(&format!("needs {bytes} B")), "{message}");
    assert!(message.contains("CPU path"), "{message}");

    // Identity transforms cost less than warped ones.
    let identity = vec![Transform::identity(); 2];
    assert_eq!(
        below.tile_budget_shortfall(
            512,
            512,
            3,
            FuseMethod::Laplacian {
                levels: LEVELS,
                range_projection: None
            },
            &identity,
            SampleFormat::U16
        ),
        None
    );
}

/// The real [`focusforge_gpu::vram::WgpuAllocProbe`], through the process
/// singleton (`gpu_backend`): the settled budget is positive and its
/// provenance is `Host` (a probe settled) or `HostFallback`, never
/// `Explicit`, since no `--max-vram` ceiling applies here.
#[test]
fn wgpu_alloc_probe_settles_and_reports_provenance() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let backend = gpu_backend().expect("gpu backend");
    let device_budget = backend.device_budget();
    println!(
        "wgpu_alloc_probe_settles_and_reports_provenance: bytes={} provenance={:?}",
        device_budget.bytes(),
        device_budget.provenance()
    );
    assert!(
        device_budget.bytes() > 0,
        "a settled device budget must be a positive byte count"
    );
    assert!(
        matches!(
            device_budget.provenance(),
            focusforge_core::params::Provenance::Host
                | focusforge_core::params::Provenance::HostFallback
        ),
        "the singleton backend (no --max-vram applied) must report Host or HostFallback \
         provenance, got {:?}",
        device_budget.provenance()
    );
}

/// A warped, non-square tile with range projection on peaks within the model
/// bytes the projection's buffers raise, on the default budget and on one
/// that holds every frame beside the tile.
#[test]
fn range_projection_peak_within_model() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let stack = TiffStack::open(common::mantis_512_dir()).expect("open mantis-512 fixture");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let transforms = non_identity_transforms(stack.len());
    let rect = Rect::new(0, 0, 512, 384);
    let tile = device_bytes_per_tile(512, 384, spp, LEVELS, true, SampleFormat::U16)
        + range_projection_bytes(512, 384, true, stack.len());
    let frame = resident_frame_bytes(512, 384, spp, SampleFormat::U16);
    let method = FuseMethod::Laplacian {
        levels: LEVELS,
        range_projection: Some(4),
    };

    // An integrated adapter's budget caps the tiles in flight, so the default
    // budget's room beside a tile is a remainder; the explicit budget fixes it.
    let roomy = GpuBackend::with_max_device_bytes(tile + stack.len() as u64 * frame)
        .expect("gpu backend with room for every frame");
    for (backend, all_frames) in [(gpu_backend().expect("gpu backend"), false), (&roomy, true)] {
        let kept = backend.budget().resident_frames(tile, frame, stack.len());
        if all_frames {
            assert_eq!(kept, stack.len(), "room for every frame beside one tile");
        }
        let predicted = tile + kept as u64 * frame;

        let (sample, output) = sample_allocator(shared, || {
            backend
                .warp_fuse_tile(
                    &stack,
                    (width, height),
                    &TransformSlots::from(transforms.as_slice()),
                    rect,
                    rect,
                    spp,
                    method,
                )
                .expect("warp_fuse_tile must succeed")
        });
        assert_eq!(output.zmap.len(), 512 * 384);
        match sample {
            Some(sample) => {
                let delta = sample.peak.saturating_sub(sample.baseline);
                println!(
                    "range projection on, {kept} frames kept: allocator delta={delta} \
                     predicted={predicted}"
                );
                assert!(
                    delta <= predicted,
                    "{delta} B used against {predicted} B predicted with {kept} frames kept"
                );
            }
            None => println!(
                "allocator report unavailable: Device::generate_allocator_report() returned \
                 None on this backend (skip reason: the adapter uses the portability path, \
                 not native Vulkan)"
            ),
        }
    }
}

/// One 1152 px tile, warped and unwarped, fused from 4, 16 and 64 frames; the
/// allocator's allocated and reserved growth against the model's bytes.
#[test]
#[ignore = "measurement: allocated and reserved bytes of a 1152 px tile at 4, 16 and 64 frames"]
fn allocator_report_over_frames_at_1152_px() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let backend = gpu_backend().expect("gpu backend");
    let frames = common::repeating_mantis(&[0, 2, 4, 5], 1500, 1600);
    let (width, height) = (frames.width, frames.height);
    let spp = frames.spp;
    let rect = Rect::new(0, 0, 1152, 1152);
    for warped in [true, false] {
        let model = device_bytes_per_tile(1152, 1152, spp, LEVELS, warped, SampleFormat::U16);
        for frame_count in [4, 16, 64] {
            let reader = CyclingReader::new(&frames, frames.frames.len());
            let transforms = if warped {
                non_identity_transforms(frame_count)
            } else {
                vec![Transform::identity(); frame_count]
            };
            let (sample, output) = sample_allocator(shared, || {
                backend
                    .warp_fuse_tile(
                        &reader,
                        (width, height),
                        &TransformSlots::from(transforms.as_slice()),
                        rect,
                        rect,
                        spp,
                        FuseMethod::Laplacian {
                            levels: LEVELS,
                            range_projection: None,
                        },
                    )
                    .expect("warp_fuse_tile must succeed")
            });
            assert_eq!(output.zmap.len(), 1152 * 1152);
            let Some(sample) = sample else {
                println!("allocator report unavailable on this backend");
                return;
            };
            println!(
                "warped={warped} frames={frame_count} allocated_baseline={} allocated_peak={} \
                 allocated_delta={} reserved_baseline={} reserved_peak={} reserved_delta={} \
                 model={model} tile_wall_s={:.3}",
                sample.baseline,
                sample.peak,
                sample.peak.saturating_sub(sample.baseline),
                sample.reserved_baseline,
                sample.reserved_peak,
                sample
                    .reserved_peak
                    .saturating_sub(sample.reserved_baseline),
                sample.wall.as_secs_f64()
            );
        }
    }
}

/// Serves frame `i` as frame `i % frames` of `inner`, so a stack of any length
/// is backed by the same few frames.
struct CyclingReader<'a> {
    inner: &'a dyn TileReader,
    frames: usize,
}

impl<'a> CyclingReader<'a> {
    fn new(inner: &'a dyn TileReader, frames: usize) -> Self {
        Self { inner, frames }
    }
}

impl TileReader for CyclingReader<'_> {
    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        self.inner
            .read(ReadReq::plain(frame % self.frames, rect), ReadBuf::U16(out))
            .map(drop)
    }
}

/// The device allocator's allocated bytes before a run and the highest value
/// seen while it executed (`baseline`, `peak`), the same pair for the reserved
/// bytes (the blocks an OS counter charges), and the run's wall time.
pub(crate) struct AllocatorSample {
    pub(crate) baseline: u64,
    pub(crate) peak: u64,
    pub(crate) reserved_baseline: u64,
    pub(crate) reserved_peak: u64,
    pub(crate) wall: Duration,
}

/// Runs `run` on this thread while a background thread polls the allocator
/// report, so a mid-run peak is not missed between the last dispatch and the
/// tail readback. The sample is `None` when the backend has no allocator report.
pub(crate) fn sample_allocator<T>(
    shared: &'static SharedDevice,
    run: impl FnOnce() -> T,
) -> (Option<AllocatorSample>, T) {
    let baseline = shared.device().generate_allocator_report();
    let running = Arc::new(AtomicBool::new(true));
    let peak_seen = Arc::new(AtomicU64::new(0));
    let reserved_seen = Arc::new(AtomicU64::new(0));
    let sampler = {
        let running = running.clone();
        let peak_seen = peak_seen.clone();
        let reserved_seen = reserved_seen.clone();
        std::thread::spawn(move || {
            while running.load(Ordering::SeqCst) {
                if let Some(report) = shared.device().generate_allocator_report() {
                    peak_seen.fetch_max(report.total_allocated_bytes, Ordering::SeqCst);
                    reserved_seen.fetch_max(report.total_reserved_bytes, Ordering::SeqCst);
                }
                std::thread::yield_now();
            }
        })
    };

    let started = Instant::now();
    let result = run();
    let wall = started.elapsed();

    running.store(false, Ordering::SeqCst);
    sampler.join().expect("sampler thread must not panic");
    let after = shared.device().generate_allocator_report();

    let sample = baseline
        .zip(after)
        .map(|(baseline, after)| AllocatorSample {
            baseline: baseline.total_allocated_bytes,
            peak: peak_seen
                .load(Ordering::SeqCst)
                .max(after.total_allocated_bytes),
            reserved_baseline: baseline.total_reserved_bytes,
            reserved_peak: reserved_seen
                .load(Ordering::SeqCst)
                .max(after.total_reserved_bytes),
            wall,
        });
    (sample, result)
}

/// One 512x512 warped tile fused from 8, 32 and 128 frames (frame `i` read as
/// frame `i % 8`) stays within the model, which takes no frame count; the
/// three peaks differ by under 4 MiB (one 1.57 MB allocator step that lands at
/// a different frame count per run). A device that kept per-frame buffers
/// would grow over 100 MiB across the 120 extra frames. Figures are
/// device-wide: run it alone (`--test-threads=1`).
#[test]
fn device_peak_is_flat_in_frame_count() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let backend = gpu_backend().expect("gpu backend");
    let stack = TiffStack::open(common::mantis_512_dir()).expect("open mantis-512 fixture");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let reader = CyclingReader::new(&stack, stack.len());
    let rect = Rect::new(0, 0, width, height);

    let predicted = device_bytes_per_tile(width, height, spp, LEVELS, true, SampleFormat::U16);
    let mut deltas = Vec::new();
    for frame_count in [8, 32, 128] {
        let transforms = non_identity_transforms(frame_count);
        let (sample, output) = sample_allocator(shared, || {
            backend
                .warp_fuse_tile(
                    &reader,
                    (width, height),
                    &TransformSlots::from(transforms.as_slice()),
                    rect,
                    rect,
                    spp,
                    FuseMethod::Laplacian {
                        levels: LEVELS,
                        range_projection: None,
                    },
                )
                .expect("warp_fuse_tile must succeed")
        });
        assert_eq!(output.zmap.len(), (width * height) as usize);
        let Some(sample) = sample else {
            println!(
                "allocator report unavailable: Device::generate_allocator_report() returned \
                 None on this backend; the device peak cannot be measured"
            );
            return;
        };
        let delta = sample.peak.saturating_sub(sample.baseline);
        println!(
            "frames={frame_count} baseline={} peak={} delta={delta} reserved_baseline={} \
             reserved_peak={} predicted={predicted} tile_wall_s={:.3}",
            sample.baseline,
            sample.peak,
            sample.reserved_baseline,
            sample.reserved_peak,
            sample.wall.as_secs_f64()
        );
        deltas.push(delta);
    }

    let (min, max) = deltas
        .iter()
        .fold((u64::MAX, 0), |(min, max), &d| (min.min(d), max.max(d)));
    assert!(
        max - min < 4 << 20,
        "the device peak over baseline grew with the frame count: {deltas:?}"
    );
    assert!(
        max <= predicted,
        "a tile peaks at {max} B over baseline, above the model's {predicted} B"
    );
}

/// A reader no refused tile may ever reach.
struct UnreadableReader;

impl TileReader for UnreadableReader {
    fn read_plain(&self, frame: usize, rect: Rect, _out: &mut [u16]) -> Result<(), AlgorithmError> {
        panic!("a refused tile must not read frame {frame} rect {rect:?}");
    }
}

#[test]
fn a_rect_past_the_device_limit_is_refused_by_every_entry_point() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let backend = gpu_backend().expect("gpu backend");
    let spp = 3;
    let side = backend.max_tile_size(spp, levels_only(LEVELS)) + 1;
    let rect = Rect::new(0, 0, side, side);
    let transforms = non_identity_transforms(2);
    let reads_before = focusforge_gpu::transfer::readback_count();

    let refusals = [
        (
            "warp_tile",
            backend
                .warp_tile(
                    &UnreadableReader,
                    1,
                    (side, side),
                    spp,
                    rect,
                    &transforms[1],
                )
                .err()
                .map(|err| err.to_string()),
        ),
        (
            "warp_fuse_tile",
            backend
                .warp_fuse_tile(
                    &UnreadableReader,
                    (side, side),
                    &TransformSlots::from(transforms.as_slice()),
                    rect,
                    rect,
                    spp,
                    FuseMethod::Laplacian {
                        levels: LEVELS,
                        range_projection: None,
                    },
                )
                .err()
                .map(|err| err.to_string()),
        ),
    ];
    for (entry, refusal) in refusals {
        let message = refusal.unwrap_or_else(|| panic!("{entry} accepted a {side}x{side} rect"));
        let shortfall = message
            .split("; the adapter itself")
            .next()
            .expect("split yields at least one part");
        assert!(
            shortfall.contains("max_storage_buffer_binding_size"),
            "{entry} must name the buffer limit it falls short of, got: {message}"
        );
    }
    assert_eq!(focusforge_gpu::transfer::readback_count(), reads_before);
}

#[test]
fn identical_tiles_cost_identical_transfers_and_allocations() {
    let Some(_shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    focusforge_core::timing::enable_trace_accounting();
    let backend = gpu_backend().expect("gpu backend");
    let stack = TiffStack::open(common::mantis_512_dir()).expect("open mantis-512 fixture");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let transforms = non_identity_transforms(stack.len());
    let rect = Rect::new(0, 0, 256, 256);

    let stage_ns = |snapshot: &focusforge_core::timing::TimingSnapshot| {
        [
            snapshot.gpu_tile_read_ns,
            snapshot.gpu_tile_warp_ns,
            snapshot.gpu_tile_upload_ns,
            snapshot.gpu_tile_pyramid_ns,
            snapshot.gpu_tile_select_ns,
            snapshot.gpu_tile_reconstruct_ns,
            snapshot.gpu_tile_readback_ns,
            snapshot.gpu_tile_wait_ns,
        ]
    };
    let mut deltas = Vec::new();
    for _ in 0..2 {
        let before = focusforge_core::timing::timing_snapshot().expect("accounting is enabled");
        backend
            .warp_fuse_tile(
                &stack,
                (width, height),
                &TransformSlots::from(transforms.as_slice()),
                rect,
                rect,
                spp,
                FuseMethod::Laplacian {
                    levels: LEVELS,
                    range_projection: None,
                },
            )
            .expect("warp_fuse_tile must succeed");
        let after = focusforge_core::timing::timing_snapshot().expect("accounting is enabled");
        for (stage, (then, now)) in stage_ns(&before).iter().zip(stage_ns(&after)).enumerate() {
            assert!(now > *then, "stage counter {stage} did not grow: {after:?}");
        }
        deltas.push((
            after.cpu_submissions - before.cpu_submissions,
            after.buffer_creations - before.buffer_creations,
            after.upload_bytes - before.upload_bytes,
            after.readback_bytes - before.readback_bytes,
        ));
    }

    assert_eq!(deltas[0], deltas[1], "the same tile must cost the same");
    let (submits, creations, uploads, readbacks) = deltas[0];
    assert!(submits > 0 && creations > 0 && uploads > 0);
    let pixels = u64::from(rect.width) * u64::from(rect.height);
    let composite = focusforge_gpu::pack::packed_len(pixels as usize * spp as usize) as u64;
    assert_eq!(
        readbacks,
        composite + 8 * pixels,
        "a tile reads back its packed composite and its Z-Map"
    );
}

/// An affine warp uploads its source footprint, 24 bytes per destination row
/// and its 48-byte uniform, and nothing else.
#[test]
fn a_warp_uploads_its_source_and_per_row_coordinates() {
    let Some(_shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    focusforge_core::timing::enable_trace_accounting();
    let backend = gpu_backend().expect("gpu backend");
    let (width, height, spp) = (400, 400, 3);
    let samples = vec![0u16; (width * height * spp) as usize];
    let stack = MemStack::new(width, height, spp, vec![samples]);
    for (t, dst) in [
        (
            Transform::similarity(1.02, 0.03, 1.5, -1.0),
            Rect::new(128, 128, 200, 200),
        ),
        (
            Transform::translation(3.5, -2.25),
            Rect::new(64, 64, 160, 96),
        ),
    ] {
        let read = match t
            .source_footprint(dst, (width, height))
            .expect("the footprint of an in-frame warp")
        {
            focusforge_core::align::SourceFootprint::Covers { read, .. } => read,
            other => panic!("expected a covering footprint, got {other:?}"),
        };

        let before = focusforge_core::timing::timing_snapshot().expect("accounting is enabled");
        backend
            .warp_tile(&stack, 0, (width, height), spp, dst, &t)
            .expect("warp_tile must succeed");
        let after = focusforge_core::timing::timing_snapshot().expect("accounting is enabled");

        let source = focusforge_gpu::pack::packed_len(
            read.width as usize * read.height as usize * spp as usize,
        ) as u64;
        let rows = 24 * u64::from(dst.height);
        assert_eq!(
            after.upload_bytes - before.upload_bytes,
            source + rows + 48,
            "{dst:?}: a warp uploads the packed source ({source} B), row records ({rows} B) and \
             a 48 B uniform"
        );
    }
}

/// One more frame in a warped 256x256 tile adds exactly one submit however
/// many pyramid levels it records, and creates only its source upload and its
/// coverage masks. Counts are taken at 4 and 8 frames so the per-tile fixed
/// cost cancels.
#[test]
fn submits_per_frame_do_not_grow_with_pyramid_depth() {
    let Some(_shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    focusforge_core::timing::enable_trace_accounting();
    let backend = gpu_backend().expect("gpu backend");
    let stack = TiffStack::open(common::mantis_512_dir()).expect("open mantis-512 fixture");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let reader = CyclingReader::new(&stack, stack.len());
    let rect = Rect::new(0, 0, 256, 256);

    let mut increments = Vec::new();
    for levels in [3u32, 5] {
        let cost = |frame_count: usize| {
            let transforms = non_identity_transforms(frame_count);
            let before = focusforge_core::timing::timing_snapshot().expect("accounting is enabled");
            backend
                .warp_fuse_tile(
                    &reader,
                    (width, height),
                    &TransformSlots::from(transforms.as_slice()),
                    rect,
                    rect,
                    spp,
                    FuseMethod::Laplacian {
                        levels,
                        range_projection: None,
                    },
                )
                .expect("warp_fuse_tile must succeed");
            let after = focusforge_core::timing::timing_snapshot().expect("accounting is enabled");
            (
                after.cpu_submissions - before.cpu_submissions,
                after.buffer_creations - before.buffer_creations,
                after.bind_group_creations - before.bind_group_creations,
            )
        };
        let (submits_4, creations_4, groups_4) = cost(4);
        let (submits_8, creations_8, groups_8) = cost(8);
        assert!(
            groups_8 > groups_4,
            "levels {levels}: {groups_4} bind groups at 4 frames, {groups_8} at 8"
        );
        let (extra_submits, extra_creations) = (submits_8 - submits_4, creations_8 - creations_4);
        assert_eq!(
            extra_submits % 4,
            0,
            "levels {levels}: {extra_submits} submits"
        );
        assert_eq!(
            extra_creations % 4,
            0,
            "levels {levels}: {extra_creations} creations"
        );
        let (per_frame_submits, per_frame_creations) = (extra_submits / 4, extra_creations / 4);
        assert!(
            per_frame_submits == 1,
            "levels {levels}: {per_frame_submits} submits per frame; warp, convert, pyramid and select share one"
        );
        // The source upload, one coverage mask per level and one for the residual;
        // every other buffer comes from the tile's pools.
        assert!(
            per_frame_creations <= 1 + (u64::from(levels) + 1),
            "levels {levels}: {per_frame_creations} buffer creations per frame"
        );
        increments.push(per_frame_submits);
    }
    assert_eq!(
        increments[0], increments[1],
        "per-frame submits must not depend on the pyramid depth"
    );
}

/// A coverage mask with no uncovered pixel selects nothing out, so it costs no
/// eligibility upload: the tile moves the same bytes and creates the same
/// buffers as one fused without masks, and its output is identical.
#[test]
fn an_all_true_mask_costs_no_upload() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    focusforge_core::timing::enable_trace_accounting();
    let stack = TiffStack::open(common::mantis_512_dir()).expect("open mantis-512 fixture");
    let spp = stack.header(0).samples_per_pixel;
    let frame_count = stack.len();
    let rect = Rect::new(64, 32, 256, 192);
    let pipelines = focusforge_gpu::fuse::FusionPipelines::new();
    let full = vec![Some(vec![true; (rect.width * rect.height) as usize]); frame_count];
    let run = |coverage: &[Option<Vec<bool>>]| {
        let before = focusforge_core::timing::timing_snapshot().expect("accounting is enabled");
        let output = focusforge_gpu::fuse::fuse_tile_gpu(
            shared,
            &stack,
            &pipelines,
            frame_count,
            rect,
            spp,
            LEVELS,
            coverage,
        )
        .expect("fuse_tile_gpu must succeed");
        let after = focusforge_core::timing::timing_snapshot().expect("accounting is enabled");
        let cost = (
            after.upload_bytes - before.upload_bytes,
            after.buffer_creations - before.buffer_creations,
        );
        (output, cost)
    };

    let (unmasked, unmasked_cost) = run(&[]);
    let (masked, masked_cost) = run(&full);

    assert_eq!(masked.tile.samples, unmasked.tile.samples);
    assert_eq!(masked.zmap, unmasked.zmap);
    assert_eq!(
        masked_cost, unmasked_cost,
        "(upload_bytes, buffer_creations) of an all-true mask must equal the unmasked tile's"
    );
}

/// Waiting on the previous frame's submission only bounds how many frames' host
/// allocations are outstanding: a warped and an identity tile fuse to the same
/// composite and Z-Map with or without the wait.
#[test]
fn frame_wait_keeps_the_tile_samples() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let stack = TiffStack::open(common::mantis_512_dir()).expect("open mantis-512 fixture");
    let frame = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let rect = Rect::new(64, 32, 384, 384);
    let warp_pipelines = focusforge_gpu::warp::WarpPipelines::new();
    let fuse_pipelines = focusforge_gpu::fuse::FusionPipelines::new();

    for (case, transforms) in [
        ("warped", non_identity_transforms(stack.len())),
        ("identity", vec![Transform::identity(); stack.len()]),
    ] {
        let run = |wait_previous_frame: bool| {
            focusforge_gpu::stack_tile::warp_fuse_tile_gpu::<u16>(
                shared,
                &warp_pipelines,
                &fuse_pipelines,
                &stack,
                frame,
                &TransformSlots::from(transforms.as_slice()),
                rect,
                rect,
                spp,
                FuseMethod::Laplacian {
                    levels: LEVELS,
                    range_projection: None,
                },
                wait_previous_frame,
                0,
            )
            .expect("warp_fuse_tile_gpu must succeed")
        };
        let (free, waited) = (run(false), run(true));
        assert_eq!(waited.tile.samples, free.tile.samples, "{case} composite");
        assert_eq!(waited.zmap, free.zmap, "{case} Z-Map");
    }
}

/// The frame the matrix plans its tile sides over, as the 45 MP baseline.
const MATRIX_FRAME: (u32, u32) = (8192, 5464);
const MATRIX_SPP: u32 = 3;
/// The side of the 512 px fixture the matrix always includes.
const FIXTURE_SIDE: u32 = 512;

/// A method of the matrix: the registered algorithm and the parameters its
/// `FuseMethod` and tile support come from.
struct Variant {
    label: &'static str,
    algorithm: &'static str,
    cfg: ParamValues,
}

fn matrix_variants() -> Vec<Variant> {
    let laplacian = |range_projection: bool| {
        let mut cfg = ParamValues::new();
        cfg.insert("levels".to_string(), ParamValue::Int(LEVELS as i64));
        if range_projection {
            cfg.insert("range-projection".to_string(), ParamValue::Bool(true));
        }
        cfg
    };
    vec![
        Variant {
            label: "laplacian",
            algorithm: "laplacian",
            cfg: laplacian(false),
        },
        Variant {
            label: "laplacian+range-projection",
            algorithm: "laplacian",
            cfg: laplacian(true),
        },
        Variant {
            label: "weighted-average",
            algorithm: "weighted-average",
            cfg: ParamValues::new(),
        },
        Variant {
            label: "depth-map",
            algorithm: "depth-map",
            cfg: ParamValues::new(),
        },
    ]
}

/// The tile sides the planner picks over [`MATRIX_FRAME`] for `method`, on an
/// integrated and on a discrete adapter: the same arithmetic as
/// `plan_tile_size` with a host budget that never binds. The integrated side
/// reads the gate at its cap; the discrete side reads the device term of
/// `backend`, the running adapter, and a warped run keeps the host's threads
/// as workers.
fn planned_sides(
    algorithm: &dyn StackAlgorithm,
    cfg: &ParamValues,
    method: FuseMethod,
    warped: bool,
    backend: &GpuBackend,
) -> (u32, u32) {
    let limits = wgpu::Limits::downlevel_defaults();
    let cap = max_tile_side(
        MATRIX_SPP,
        projects_range(method),
        limits.max_storage_buffer_binding_size,
        limits.max_buffer_size,
    );
    let mut options = TileSchedulerOptions::new(scratch_base("planned_sides"));
    options.budget = HostBudget::explicit(20 << 30);
    options.apply_support(algorithm.tile_support(cfg));
    let host_bytes = |side: u32| {
        let mut at = options.clone();
        at.tile_size = side;
        at.tile_bytes(&UnreadableReader, MATRIX_FRAME, MATRIX_SPP)
    };
    // The planner's hint holds one transform when warped and none otherwise.
    let hint = [Transform::translation(1.0, 0.0)];
    let hint_frames = usize::from(warped);
    let model = |side: u32| {
        tile_bytes(
            side.min(MATRIX_FRAME.0),
            side.min(MATRIX_FRAME.1),
            MATRIX_SPP,
            method,
            warped,
            hint_frames,
            SampleFormat::U16,
        )
    };
    let gate = gate_bytes(INTEGRATED_BUDGET_CAP_BYTES, true);
    let integrated =
        options.device_derived_tile_size(MATRIX_FRAME, cap, None, host_bytes, |side| {
            (gate / permit_bytes(model(side), warped, true).max(1)) as usize
        });
    let workers =
        warped.then(|| std::thread::available_parallelism().map_or(1, |threads| threads.get()));
    let discrete =
        options.device_derived_tile_size(MATRIX_FRAME, cap, workers, host_bytes, |side| {
            backend
                .device_tiles_in_flight(
                    side.min(MATRIX_FRAME.0),
                    side.min(MATRIX_FRAME.1),
                    MATRIX_SPP,
                    method,
                    if warped { &hint } else { &[] },
                    SampleFormat::U16,
                )
                .unwrap_or(0)
        });
    (integrated, discrete)
}

/// Whether `model` is within the upper bound of a cell that peaks at
/// `allocated`: 1.25 x allocated, except two documented bounds. A tile under
/// 4 MiB may sit 1 MiB above (the models' constant slack dominates it), and an
/// unwarped range-projection tile on a discrete adapter may sit 1.28 x above
/// (one 8 B/px buffer of the projection is freed before the readback peak
/// there, which the per-frame wait does not prevent).
fn within_upper_bound(model: u64, allocated: u64, projection_unwarped_on_discrete: bool) -> bool {
    if allocated < 4 << 20 && model <= allocated + (1 << 20) {
        return true;
    }
    let (num, den) = if projection_unwarped_on_discrete {
        (128, 100)
    } else {
        (5, 4)
    };
    model * den <= allocated * num
}

/// Whether a missing allocator report fails the run: it does when the GPU is
/// required and the backend is one whose allocator always reports.
fn missing_report_fails(gpu_required: bool, backend: &str) -> bool {
    gpu_required && matches!(backend, "Vulkan" | "Dx12")
}

#[test]
fn the_matrix_bounds_are_the_band_and_its_two_documented_exceptions() {
    let big = 100_000_000;
    assert!(within_upper_bound(big * 5 / 4, big, false));
    assert!(!within_upper_bound(big * 5 / 4 + 1, big, false), "1.25 x");
    assert!(within_upper_bound(big * 128 / 100, big, true));
    assert!(
        !within_upper_bound(big * 128 / 100 + 1, big, true),
        "1.28 x"
    );
    let small = 1_300_000;
    assert!(within_upper_bound(small + (1 << 20), small, false));
    assert!(!within_upper_bound(small + (1 << 20) + 1, small, false));
    let large = 4 << 20;
    assert!(!within_upper_bound(large + (1 << 20) + 1, large, false));
}

#[test]
fn a_missing_allocator_report_fails_only_a_required_vulkan_or_dx12_run() {
    assert!(missing_report_fails(true, "Vulkan"));
    assert!(missing_report_fails(true, "Dx12"));
    assert!(!missing_report_fails(true, "Metal"), "Metal has no report");
    assert!(!missing_report_fails(true, "Gl"), "Gl has no report");
    assert!(
        !missing_report_fails(false, "Vulkan"),
        "an optional run skips"
    );
}

/// The device byte model brackets the allocator's peak delta for every method,
/// warped and unwarped, at every planned side and at 512 px, square and as the
/// plan's bottom-right edge rect: allocated <= model <= 1.25 x allocated, with
/// the two exceptions of `within_upper_bound`. The per-frame wait is on; a
/// discrete adapter's no-wait peak is printed only.
/// Figures are device-wide: run it alone (`--test-threads=1`).
#[test]
fn device_byte_model_matches_the_allocator_for_every_method() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let backend_name = &shared.info().backend;
    if shared.device().generate_allocator_report().is_none() {
        let set = |name: &str, value: &str| std::env::var(name).is_ok_and(|v| v == value);
        let required = set("FF_REQUIRE_GPU", "1") || set("NEXTEST_PROFILE", "gpu");
        assert!(
            !missing_report_fails(required, backend_name),
            "the {backend_name} adapter returned no allocator report"
        );
        println!("SKIP: the {backend_name} backend has no allocator report");
        return;
    }
    let backend = gpu_backend().expect("gpu backend");
    let integrated = shared.adapter().get_info().device_type == wgpu::DeviceType::IntegratedGpu;
    println!("adapter: {} (integrated={integrated})", shared.info());

    struct Cell {
        variant: &'static str,
        method: FuseMethod,
        warped: bool,
        side: u32,
        shape: &'static str,
        rect: Rect,
    }
    let mut cells = Vec::new();
    for variant in matrix_variants() {
        let algorithm = find_stack(variant.algorithm).expect("a registered stacking algorithm");
        let method = algorithm
            .device_method(&variant.cfg)
            .expect("the algorithm has a device method");
        let support = algorithm.tile_support(&variant.cfg);
        for warped in [true, false] {
            let (integrated_side, discrete_side) =
                planned_sides(algorithm, &variant.cfg, method, warped, backend);
            let planned = if integrated {
                integrated_side
            } else {
                discrete_side
            };
            let mut options = TileSchedulerOptions::new(scratch_base("plan_cross_check"));
            options.budget = HostBudget::explicit(20 << 30);
            options.apply_support(support);
            let from_planner = plan_tile_size(
                &options,
                None,
                &UnreadableReader,
                MATRIX_FRAME,
                MATRIX_SPP,
                warped,
                Some((backend, method)),
            );
            assert_eq!(
                from_planner.size, planned,
                "{} warped={warped}: plan_tile_size picks {} px on this adapter, the matrix's \
                 side helper {planned} px",
                variant.label, from_planner.size
            );
            let sides: BTreeSet<u32> = [integrated_side, discrete_side, FIXTURE_SIDE].into();
            for side in sides {
                let edge = TilePlan::new(MATRIX_FRAME.0, MATRIX_FRAME.1, side, support)
                    .expect("the planned side has an interior")
                    .tiles()
                    .last()
                    .expect("a plan has a tile")
                    .read();
                for (shape, width, height) in [
                    ("square", side.min(MATRIX_FRAME.0), side.min(MATRIX_FRAME.1)),
                    ("edge", edge.width, edge.height),
                ] {
                    cells.push(Cell {
                        variant: variant.label,
                        method,
                        warped,
                        side,
                        shape,
                        rect: Rect::new(0, 0, width, height),
                    });
                }
            }
        }
    }

    let canvas_width = cells.iter().map(|c| c.rect.width).max().expect("cells");
    let canvas_height = cells.iter().map(|c| c.rect.height).max().expect("cells");
    let frames = common::repeating_mantis(&[0, 2, 4, 5], canvas_width, canvas_height);
    let warp_pipelines = focusforge_gpu::warp::WarpPipelines::new();
    let fuse_pipelines = focusforge_gpu::fuse::FusionPipelines::new();

    let mut outside = Vec::new();
    let mut worst_ratio = BTreeMap::<&str, f64>::new();
    for cell in &cells {
        let transforms = if cell.warped {
            non_identity_transforms(frames.frames.len())
        } else {
            vec![Transform::identity(); frames.frames.len()]
        };
        let run = |wait_previous_frame: bool| {
            let (sample, output) = sample_allocator(shared, || {
                focusforge_gpu::stack_tile::warp_fuse_tile_gpu::<u16>(
                    shared,
                    &warp_pipelines,
                    &fuse_pipelines,
                    &frames,
                    (canvas_width, canvas_height),
                    &TransformSlots::from(transforms.as_slice()),
                    cell.rect,
                    cell.rect,
                    MATRIX_SPP,
                    cell.method,
                    wait_previous_frame,
                    0,
                )
                .expect("warp_fuse_tile_gpu must succeed")
            });
            assert_eq!(
                output.zmap.len(),
                (cell.rect.width * cell.rect.height) as usize
            );
            let sample = sample.expect("the allocator report is present");
            (
                sample.peak.saturating_sub(sample.baseline),
                sample
                    .reserved_peak
                    .saturating_sub(sample.reserved_baseline),
            )
        };
        let model = tile_bytes(
            cell.rect.width,
            cell.rect.height,
            MATRIX_SPP,
            cell.method,
            cell.warped,
            frames.frames.len(),
            SampleFormat::U16,
        );
        let projection_unwarped_on_discrete =
            !integrated && !cell.warped && projects_range(cell.method);
        let (mut allocated, mut reserved) = run(true);
        // A pair freed early lowers one run's peak: the largest of three counts.
        for _ in 0..2 {
            if within_upper_bound(model, allocated, projection_unwarped_on_discrete) {
                break;
            }
            let (again, again_reserved) = run(true);
            allocated = allocated.max(again);
            reserved = reserved.max(again_reserved);
        }
        let no_wait = (!integrated).then(|| run(false).0);
        let ratio = model as f64 / allocated as f64;
        println!(
            "cell {} warped={} side={} {} {}x{}: model={model} allocated={allocated} \
             reserved={reserved} model/allocated={ratio:.3} no_wait_allocated={no_wait:?}",
            cell.variant, cell.warped, cell.side, cell.shape, cell.rect.width, cell.rect.height
        );
        let worst = worst_ratio.entry(cell.variant).or_insert(0.0);
        *worst = worst.max(ratio);
        if allocated > model
            || !within_upper_bound(model, allocated, projection_unwarped_on_discrete)
        {
            outside.push(format!(
                "{} warped={} side={} {} {}x{}: model {model} B, allocated {allocated} B \
                 (model/allocated {ratio:.3})",
                cell.variant, cell.warped, cell.side, cell.shape, cell.rect.width, cell.rect.height
            ));
        }
    }
    println!("highest model/allocated per variant: {worst_ratio:?}");
    assert!(
        outside.is_empty(),
        "cells outside the band (allocated <= model, upper bound per `within_upper_bound`):\n{}",
        outside.join("\n")
    );
}
