// SPDX-License-Identifier: GPL-3.0-only

//! [`BackendFusionConsumer`]: the [`TileConsumer`] that drives a
//! [`TileBackend`] through the whole warp-then-fuse pipeline for one tile,
//! joining the scheduler's "a consumer that supplies its own pixels" hook
//! (`crates/core/src/tile/scheduler.rs`) to [`FusionConsumer`]'s write tail.
//! Lives in `crates/core`, not `crates/gpu`: it names no `wgpu` type (`&dyn
//! TileBackend` is a `crates/core`-owned trait object), which is what lets
//! this hook be exercised end to end with a stub backend in the default,
//! GPU-free gate.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::algorithm::{AlgorithmError, TileCtx, TileReader};
use crate::align::{TransformSlots, WarpingReader};
use crate::fuse::FusionConsumer;
use crate::gpu::{FuseMethod, TileBackend};
use crate::tile::{SampleFormat, TileConsumer, TileJob};

/// Joins a [`TileBackend`] to a [`FusionConsumer`] sink: `consume` calls
/// [`TileBackend::warp_fuse_tile`] over the **raw** `reader` (never a
/// [`WarpingReader`] -- the backend pulls its own footprint-grown source
/// rects) and hands the result to [`FusionConsumer::write_output`].
///
/// A tile whose backend reports its device lost is finished on the host
/// instead, through [`WarpingReader`] and the sink's own
/// [`TileConsumer::consume`], and counts in [`Self::fallback_tiles`]. A tile
/// the backend answers with [`AlgorithmError::HostRequired`] is finished the
/// same way and is not counted: the device is still healthy. A tile the
/// backend refuses with [`AlgorithmError::DeviceOutOfMemory`] is finished on
/// the host and counted like a lost one, and so is every later tile.
pub struct BackendFusionConsumer<'a> {
    backend: &'a dyn TileBackend,
    reader: &'a dyn TileReader,
    frame: (u32, u32),
    transforms: &'a TransformSlots,
    samples_per_pixel: u32,
    method: FuseMethod,
    sink: &'a FusionConsumer,
    fallback_tiles: AtomicUsize,
    first_host_tile: AtomicUsize,
    device_tiles: AtomicUsize,
    out_of_memory: OnceLock<String>,
}

impl<'a> BackendFusionConsumer<'a> {
    pub fn new(
        backend: &'a dyn TileBackend,
        reader: &'a dyn TileReader,
        frame: (u32, u32),
        transforms: &'a TransformSlots,
        samples_per_pixel: u32,
        method: FuseMethod,
        sink: &'a FusionConsumer,
    ) -> Self {
        BackendFusionConsumer {
            backend,
            reader,
            frame,
            transforms,
            samples_per_pixel,
            method,
            sink,
            fallback_tiles: AtomicUsize::new(0),
            first_host_tile: AtomicUsize::new(usize::MAX),
            device_tiles: AtomicUsize::new(0),
            out_of_memory: OnceLock::new(),
        }
    }

    /// How many tiles this consumer finished on the host after the device
    /// was lost. `0` for a run whose device stayed healthy -- which is also
    /// how many frame tiles the run read through this consumer, times the
    /// frame count.
    pub fn fallback_tiles(&self) -> usize {
        self.fallback_tiles.load(Ordering::Relaxed)
    }

    /// The lowest plan index of a tile finished on the host after a device
    /// loss, or `None` when none was. Tiles finish out of plan order, so this
    /// is the minimum, not the first in time.
    pub fn first_host_tile(&self) -> Option<usize> {
        match self.first_host_tile.load(Ordering::Relaxed) {
            usize::MAX => None,
            index => Some(index),
        }
    }

    /// The detail of the allocation refusal that sent the rest of the run to
    /// the host, or `None` when the backend never ran out of memory.
    pub fn out_of_memory(&self) -> Option<&str> {
        self.out_of_memory.get().map(String::as_str)
    }

    /// How many tiles the backend fused.
    pub fn device_tiles(&self) -> usize {
        self.device_tiles.load(Ordering::Relaxed)
    }

    /// Lets the sink fuse this tile from the host, its frames read one at a
    /// time through the warping reader. [`TileConsumer::consume`], not
    /// [`FusionConsumer::write_output`]: the sink owns the algorithm and the
    /// resolved parameter values, and reaching them through `consume` is
    /// what makes a tile finished here equal to the same tile on a run that
    /// never had a backend at all.
    ///
    /// The context reads through a coverage [`TileReader::read`], so
    /// the sink sees the coverage a warp leaves.
    fn finish_on_host(&self, job: &TileJob<'_>) -> Result<(), AlgorithmError> {
        let warping = WarpingReader::published(
            self.reader,
            self.frame,
            self.samples_per_pixel,
            self.transforms,
        );
        let ctx = TileCtx::on_demand(
            job.read_rect(),
            self.transforms.len(),
            self.samples_per_pixel,
            &warping,
        )
        .warp_within(job.tile().cone());
        self.sink
            .consume(&TileJob::new(job.tile(), ctx, job.scratch()))
    }

    /// [`Self::finish_on_host`] for a tile the device cannot take any more,
    /// which counts in [`Self::fallback_tiles`].
    fn consume_on_host(&self, job: &TileJob<'_>) -> Result<(), AlgorithmError> {
        self.fallback_tiles.fetch_add(1, Ordering::Relaxed);
        self.first_host_tile
            .fetch_min(job.tile().index(), Ordering::Relaxed);
        self.finish_on_host(job)
    }
}

impl BackendFusionConsumer<'_> {
    /// The device is re-checked on every error, whatever its shape: the first
    /// call after a loss can fail anywhere between allocating a buffer and
    /// reading the result back. An error raised while the device is still
    /// healthy is a genuine failure and propagates, except a tile the device
    /// reports it cannot reproduce, which the host finishes.
    fn backend_failed(&self, job: &TileJob<'_>, err: AlgorithmError) -> Result<(), AlgorithmError> {
        if self.backend.device_lost() {
            self.consume_on_host(job)
        } else if let AlgorithmError::DeviceOutOfMemory { detail } = err {
            tracing::warn!(%detail, "device out of memory at one tile in flight; the host finishes the remaining tiles");
            let _ = self.out_of_memory.set(detail);
            self.consume_on_host(job)
        } else if matches!(err, AlgorithmError::HostRequired { .. }) {
            self.finish_on_host(job)
        } else {
            Err(err)
        }
    }
}

impl TileConsumer for BackendFusionConsumer<'_> {
    fn consume(&self, job: &TileJob<'_>) -> Result<(), AlgorithmError> {
        if self.backend.device_lost() || self.out_of_memory.get().is_some() {
            return self.consume_on_host(job);
        }
        match self.sink.format() {
            SampleFormat::U16 => match self.backend.warp_fuse_tile(
                self.reader,
                self.frame,
                self.transforms,
                job.read_rect(),
                job.tile().cone(),
                self.samples_per_pixel,
                self.method,
            ) {
                Ok(output) => {
                    self.device_tiles.fetch_add(1, Ordering::Relaxed);
                    self.sink.write_output(job, &output)
                }
                Err(err) => self.backend_failed(job, err),
            },
            SampleFormat::F32 => match self.backend.warp_fuse_tile_f32(
                self.reader,
                self.frame,
                self.transforms,
                job.read_rect(),
                job.tile().cone(),
                self.samples_per_pixel,
                self.method,
            ) {
                Ok(output) => {
                    self.device_tiles.fetch_add(1, Ordering::Relaxed);
                    self.sink.write_output(job, &output)
                }
                Err(err) => self.backend_failed(job, err),
            },
        }
    }

    fn supplies_own_pixels(&self) -> bool {
        true
    }

    /// Forwarded to the sink, which owns both writers: this consumer holds
    /// no output file of its own, so the whole of the cleanup after a
    /// genuine error is [`FusionConsumer`]'s own `abort`. Without this
    /// override the trait's no-op default would apply and a half-covered
    /// file would stay open on the backend path.
    fn abort(&self) {
        self.sink.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::algorithm::{StackAlgorithm, TileOutput};
    use crate::align::{AlignError, Transform, warp::WarpedTile};
    use crate::fuse::{FusionGeometry, laplacian::Laplacian};
    use crate::gpu::BackendInfo;
    use crate::io::MemStack;
    use crate::params::{ParamValue, ParamValues, StackContext};
    use crate::tile::{Rect, TileScheduler, TileSchedulerOptions};
    use std::sync::atomic::AtomicBool;

    /// What the stub does after it served `healthy` tiles.
    #[derive(Clone, Copy)]
    enum Then {
        RunOutOfMemory,
        LoseTheDevice,
        RequireTheHost,
    }

    /// Fuses on the host for its first `healthy` calls, then answers `then`.
    struct StubBackend {
        calls: AtomicUsize,
        healthy: usize,
        then: Then,
        lost: AtomicBool,
    }

    impl TileBackend for StubBackend {
        fn info(&self) -> BackendInfo {
            BackendInfo {
                name: "stub".into(),
                backend: "stub".into(),
                driver: "stub".into(),
                driver_info: "stub".into(),
            }
        }

        fn warp_tile(
            &self,
            _reader: &dyn TileReader,
            _frame_index: usize,
            _frame: (u32, u32),
            _samples_per_pixel: u32,
            _dst: Rect,
            _transform: &Transform,
        ) -> Result<WarpedTile, AlignError> {
            unimplemented!("the consumer fuses through warp_fuse_tile")
        }

        fn device_lost(&self) -> bool {
            self.lost.load(Ordering::SeqCst)
        }

        fn warp_fuse_tile(
            &self,
            reader: &dyn TileReader,
            frame: (u32, u32),
            transforms: &TransformSlots,
            rect: Rect,
            _cone: Rect,
            samples_per_pixel: u32,
            _method: FuseMethod,
        ) -> Result<TileOutput, AlgorithmError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) >= self.healthy {
                return Err(match self.then {
                    Then::RunOutOfMemory => AlgorithmError::DeviceOutOfMemory {
                        detail: "stub refusal".to_string(),
                    },
                    Then::LoseTheDevice => {
                        self.lost.store(true, Ordering::SeqCst);
                        AlgorithmError::BackendLost {
                            detail: "stub loss".to_string(),
                        }
                    }
                    Then::RequireTheHost => AlgorithmError::HostRequired {
                        reason: "stub".to_string(),
                    },
                });
            }
            let warping = WarpingReader::published(reader, frame, samples_per_pixel, transforms);
            let ctx = TileCtx::on_demand(rect, transforms.len(), samples_per_pixel, &warping);
            let mut values = ParamValues::new();
            values.insert("levels".to_string(), ParamValue::Int(2));
            Laplacian.fuse(&ctx, &values)
        }
    }

    struct Counters {
        planned: usize,
        device: usize,
        host: usize,
        first_host: Option<usize>,
        out_of_memory: Option<String>,
    }

    /// Runs a ragged 300 x 180 plan of 112 px tiles over `backend`.
    fn run(backend: &StubBackend) -> Counters {
        let (width, height, frames) = (300u32, 180u32, 2usize);
        let stack = MemStack::new(
            width,
            height,
            1,
            (0..frames)
                .map(|f| {
                    (0..width * height)
                        .map(|i| ((i * 37 + f as u32 * 11) % 60_000) as u16)
                        .collect()
                })
                .collect(),
        );
        let dir = tempfile::tempdir().unwrap();
        let mut values = ParamValues::new();
        values.insert("levels".to_string(), ParamValue::Int(2));
        let mut options = TileSchedulerOptions::new(dir.path().join("scratch"));
        options.apply_support(Laplacian.tile_support(&values));
        options.tile_size = 112;
        let scheduler = TileScheduler::new(
            &stack,
            StackContext::new(frames, width, height, 1),
            1,
            &options,
        )
        .unwrap();
        let planned = scheduler.plan().len();
        let sink = FusionConsumer::create(
            &Laplacian,
            values,
            &dir.path().join("composite.tif"),
            None,
            FusionGeometry {
                width,
                height,
                samples_per_pixel: 1,
                frame_count: frames as u32,
                crop: None,
                description: None,
            },
        )
        .unwrap();
        let transforms = TransformSlots::from(vec![Transform::identity(); frames]);
        let consumer = BackendFusionConsumer::new(
            backend,
            &stack,
            (width, height),
            &transforms,
            1,
            FuseMethod::Laplacian {
                levels: 2,
                range_projection: None,
            },
            &sink,
        );
        scheduler.run(&consumer).expect("the run must finish");
        let counters = Counters {
            planned,
            device: consumer.device_tiles(),
            host: consumer.fallback_tiles(),
            first_host: consumer.first_host_tile(),
            out_of_memory: consumer.out_of_memory().map(str::to_owned),
        };
        sink.finish().expect("every tile was written");
        counters
    }

    fn stub(healthy: usize, then: Then) -> StubBackend {
        StubBackend {
            calls: AtomicUsize::new(0),
            healthy,
            then,
            lost: AtomicBool::new(false),
        }
    }

    #[test]
    fn out_of_memory_sends_the_refused_tile_and_every_later_one_to_the_host() {
        let run = run(&stub(1, Then::RunOutOfMemory));
        assert!(run.planned > 3, "a ragged plan, got {} tiles", run.planned);
        assert_eq!(run.device, 1);
        assert_eq!(
            run.host,
            run.planned - 1,
            "every other tile is finished once"
        );
        assert!(run.first_host.is_some(), "the lowest host tile is recorded");
        assert_eq!(run.out_of_memory.as_deref(), Some("stub refusal"));
    }

    #[test]
    fn a_loss_goes_straight_to_the_host_without_an_out_of_memory_report() {
        let run = run(&stub(1, Then::LoseTheDevice));
        assert_eq!((run.device, run.host), (1, run.planned - 1));
        assert_eq!(run.out_of_memory, None);
    }

    #[test]
    fn host_required_stays_uncounted_and_keeps_the_device_in_use() {
        let backend = stub(0, Then::RequireTheHost);
        let run = run(&backend);
        assert_eq!(
            (run.device, run.host, run.first_host, run.out_of_memory),
            (0, 0, None, None)
        );
        assert_eq!(
            backend.calls.load(Ordering::SeqCst),
            run.planned,
            "every tile still goes to the device first"
        );
    }
}
