// SPDX-License-Identifier: GPL-3.0-only

//! The Laplacian fusion path in WGSL: one kernel per CPU twin in
//! `crates/core/src/fuse/{pyramid,laplacian}.rs`, composed by
//! [`fuse_tile_gpu`] into the control flow of
//! `focusforge_core::fuse::laplacian::Laplacian::fuse`. Each kernel is a
//! sibling `.wgsl` file; [`convert`], [`pyramid`] and [`select`] wrap them
//! with plain `&wgpu::Buffer` + dimension arguments so parity tests call them.
//! [`fuse_weighted_planes_gpu`] is the weighted-average twin of
//! `focusforge_core::fuse::weighted_average`: `score_integer.wgsl` scores each
//! frame's detail plane, and `weighted_average.wgsl` weighs the scores and
//! folds the frames into a running blend.
//!
//! **Frame 0 is not special-cased.** `best`'s score starts at
//! `f32::NEG_INFINITY` and the residual sum at `0.0`, and every frame runs
//! the same select/accumulate dispatches. Frame 0's score is finite, so
//! select installs it by copy, and `0.0 + x == x` in `f32`: both are
//! bit-identical to the CPU twin's "seed from frame 0, then fold in the rest".

pub mod convert;
pub mod pyramid;
pub mod range_projection;
pub mod select;
pub(crate) mod sharpness;

use std::collections::HashMap;
use std::sync::OnceLock;

use focusforge_core::algorithm::{
    AlgorithmError, ReadBuf, ReadReq, Sharpness, TileOutput, TileReader,
};
use focusforge_core::fuse::depth_map;
use focusforge_core::fuse::laplacian::{EligibleMasks, score_radius};
use focusforge_core::fuse::weighted_average::{eligible_mask, weight_scale, weight_score_ceiling};
use focusforge_core::tile::{Rect, Sample, SampleFormat, Tile};
use focusforge_core::timing::{
    TimingCounter, gpu_tile_scope, gpu_tile_stage, measurement_scope, record_timing,
};
use focusforge_core::zmap::{NO_SOURCE, validate_tile};

use crate::device::SharedDevice;
use crate::pack::{packed_len, unpack_samples};
use crate::pipeline::{
    Pipeline, build_pipeline, linear_groups, record_dispatch, storage_entry, submit, uniform_entry,
    upload_params,
};
use crate::transfer::{
    WAIT_TIMEOUT, collect_staging, create_staging_buffer, create_storage_buffer, upload_samples,
    upload_storage, wait_for_submission,
};

/// Shape A: one storage buffer read, one storage buffer read/write, one
/// uniform -- `plane_from_u16`, `plane_to_u16`, `reduce::{horizontal,
/// vertical}`, `expand::{horizontal, vertical}`, `score::{rows, cols}`,
/// `eligibility::exclude`, `weighted_average::flag_large`,
/// `score_integer::{rows, cols}`.
fn shape_a() -> Vec<wgpu::BindGroupLayoutEntry> {
    vec![
        storage_entry(0, true),
        storage_entry(1, false),
        uniform_entry(2),
    ]
}

/// Shape B: two storage buffers read, one storage buffer read/write, one
/// uniform -- `combine::{sub, add}`.
fn shape_b() -> Vec<wgpu::BindGroupLayoutEntry> {
    vec![
        storage_entry(0, true),
        storage_entry(1, true),
        storage_entry(2, false),
        uniform_entry(3),
    ]
}

/// Shape C: two storage buffers read, two read/write, one uniform --
/// `select::main`, `weighted_average::accumulate` and
/// `range_projection::{fold_u16, vote, gather}`, exactly the
/// four-storage-buffer `downlevel_defaults()` limit. The largest fusion plane
/// (352x352x3 at the 448/5 geometry) is 1,486,848 bytes; the largest dispatch
/// (`plane_from_u16`/`plane_to_u16` there) is `ceil(352*352*3/2/64) = 2,904`
/// workgroups.
fn shape_c() -> Vec<wgpu::BindGroupLayoutEntry> {
    vec![
        storage_entry(0, true),
        storage_entry(1, true),
        storage_entry(2, false),
        storage_entry(3, false),
        uniform_entry(4),
    ]
}

/// Shape D: three storage buffers read, one read/write, one uniform --
/// `range_projection::blend`.
fn shape_d() -> Vec<wgpu::BindGroupLayoutEntry> {
    vec![
        storage_entry(0, true),
        storage_entry(1, true),
        storage_entry(2, true),
        storage_entry(3, false),
        uniform_entry(4),
    ]
}

/// Shape E: shape A plus one more storage buffer read/write (the
/// compensation term) -- `residual::accumulate`,
/// `eligibility::mean_by_count`. Three storage buffers, inside the four-buffer
/// `downlevel_defaults()` limit.
fn shape_e() -> Vec<wgpu::BindGroupLayoutEntry> {
    let mut entries = shape_a();
    entries.push(storage_entry(3, false));
    entries
}

/// Shape F: one storage buffer read, three read/write, one uniform --
/// `weighted_average::weigh`.
fn shape_f() -> Vec<wgpu::BindGroupLayoutEntry> {
    vec![
        storage_entry(0, true),
        storage_entry(1, false),
        storage_entry(2, false),
        storage_entry(3, false),
        uniform_entry(4),
    ]
}

/// Shape G: three storage buffers read, one read/write, one uniform --
/// `weighted_average::finish`.
fn shape_g() -> Vec<wgpu::BindGroupLayoutEntry> {
    vec![
        storage_entry(0, true),
        storage_entry(1, true),
        storage_entry(2, true),
        storage_entry(3, false),
        uniform_entry(4),
    ]
}

/// Shape for `peak::bin`: the peaks and the histogram, both read/write
/// atomics, and one uniform.
fn shape_peak_bin() -> Vec<wgpu::BindGroupLayoutEntry> {
    vec![
        storage_entry(1, false),
        uniform_entry(2),
        storage_entry(3, false),
    ]
}

/// One `OnceLock<Pipeline>` per kernel entry point, built on first use.
#[derive(Default)]
pub struct FusionPipelines {
    plane_from_u16: OnceLock<Pipeline>,
    plane_to_u16: OnceLock<Pipeline>,
    reduce_horizontal: OnceLock<Pipeline>,
    reduce_vertical: OnceLock<Pipeline>,
    expand_horizontal: OnceLock<Pipeline>,
    expand_vertical: OnceLock<Pipeline>,
    combine_sub: OnceLock<Pipeline>,
    combine_add: OnceLock<Pipeline>,
    score_rows: OnceLock<Pipeline>,
    score_cols: OnceLock<Pipeline>,
    score_integer_rows: OnceLock<Pipeline>,
    score_integer_cols: OnceLock<Pipeline>,
    select_main: OnceLock<Pipeline>,
    residual_accumulate: OnceLock<Pipeline>,
    eligibility_exclude: OnceLock<Pipeline>,
    eligibility_mean_by_count: OnceLock<Pipeline>,
    peak_fold: OnceLock<Pipeline>,
    peak_bin: OnceLock<Pipeline>,
    weighted_average_weigh: OnceLock<Pipeline>,
    weighted_average_flag_large: OnceLock<Pipeline>,
    weighted_average_accumulate: OnceLock<Pipeline>,
    weighted_average_finish: OnceLock<Pipeline>,
    range_fold: OnceLock<Pipeline>,
    range_fold_u16: OnceLock<Pipeline>,
    range_violation: OnceLock<Pipeline>,
    range_ellipse: OnceLock<Pipeline>,
    range_vote: OnceLock<Pipeline>,
    range_gather: OnceLock<Pipeline>,
    range_blend: OnceLock<Pipeline>,
}

macro_rules! pipeline_getter {
    ($name:ident, $wgsl:literal, $label:literal, $entry:literal, $shape:expr) => {
        fn $name(&self, device: &wgpu::Device) -> &Pipeline {
            self.$name.get_or_init(|| {
                build_pipeline(
                    device,
                    concat!(include_str!("../prelude.wgsl"), include_str!($wgsl)),
                    $label,
                    $entry,
                    &$shape(),
                )
            })
        }
    };
}

impl FusionPipelines {
    pub fn new() -> Self {
        Self::default()
    }

    pipeline_getter!(
        plane_from_u16,
        "plane_from_u16.wgsl",
        "focusforge-gpu-fuse-plane-from-u16",
        "main",
        shape_a
    );
    pipeline_getter!(
        plane_to_u16,
        "plane_to_u16.wgsl",
        "focusforge-gpu-fuse-plane-to-u16",
        "main",
        shape_a
    );
    pipeline_getter!(
        reduce_horizontal,
        "reduce.wgsl",
        "focusforge-gpu-fuse-reduce-horizontal",
        "horizontal",
        shape_a
    );
    pipeline_getter!(
        reduce_vertical,
        "reduce.wgsl",
        "focusforge-gpu-fuse-reduce-vertical",
        "vertical",
        shape_a
    );
    pipeline_getter!(
        expand_horizontal,
        "expand.wgsl",
        "focusforge-gpu-fuse-expand-horizontal",
        "horizontal",
        shape_a
    );
    pipeline_getter!(
        expand_vertical,
        "expand.wgsl",
        "focusforge-gpu-fuse-expand-vertical",
        "vertical",
        shape_a
    );
    pipeline_getter!(
        combine_sub,
        "combine.wgsl",
        "focusforge-gpu-fuse-combine-sub",
        "sub",
        shape_b
    );
    pipeline_getter!(
        combine_add,
        "combine.wgsl",
        "focusforge-gpu-fuse-combine-add",
        "add",
        shape_b
    );
    pipeline_getter!(
        score_rows,
        "score.wgsl",
        "focusforge-gpu-fuse-score-rows",
        "rows",
        shape_a
    );
    pipeline_getter!(
        score_cols,
        "score.wgsl",
        "focusforge-gpu-fuse-score-cols",
        "cols",
        shape_a
    );
    pipeline_getter!(
        select_main,
        "select.wgsl",
        "focusforge-gpu-fuse-select",
        "main",
        shape_c
    );
    pipeline_getter!(
        residual_accumulate,
        "residual.wgsl",
        "focusforge-gpu-fuse-residual-accumulate",
        "accumulate",
        shape_e
    );
    pipeline_getter!(
        eligibility_exclude,
        "eligibility.wgsl",
        "focusforge-gpu-fuse-eligibility-exclude",
        "exclude",
        shape_a
    );
    pipeline_getter!(
        eligibility_mean_by_count,
        "eligibility.wgsl",
        "focusforge-gpu-fuse-eligibility-mean-by-count",
        "mean_by_count",
        shape_e
    );
    pipeline_getter!(
        peak_fold,
        "peak.wgsl",
        "focusforge-gpu-sharpness-peak-fold",
        "fold",
        shape_a
    );
    pipeline_getter!(
        peak_bin,
        "peak.wgsl",
        "focusforge-gpu-sharpness-peak-bin",
        "bin",
        shape_peak_bin
    );
    pipeline_getter!(
        score_integer_rows,
        "score_integer.wgsl",
        "focusforge-gpu-fuse-score-integer-rows",
        "rows",
        shape_a
    );
    pipeline_getter!(
        score_integer_cols,
        "score_integer.wgsl",
        "focusforge-gpu-fuse-score-integer-cols",
        "cols",
        shape_a
    );
    pipeline_getter!(
        weighted_average_weigh,
        "weighted_average.wgsl",
        "focusforge-gpu-fuse-weighted-average-weigh",
        "weigh",
        shape_f
    );
    pipeline_getter!(
        weighted_average_flag_large,
        "weighted_average.wgsl",
        "focusforge-gpu-fuse-weighted-average-flag-large",
        "flag_large",
        shape_a
    );
    pipeline_getter!(
        weighted_average_accumulate,
        "weighted_average.wgsl",
        "focusforge-gpu-fuse-weighted-average-accumulate",
        "accumulate",
        shape_c
    );
    pipeline_getter!(
        weighted_average_finish,
        "weighted_average.wgsl",
        "focusforge-gpu-fuse-weighted-average-finish",
        "finish",
        shape_g
    );
    pipeline_getter!(
        range_fold,
        "range_projection.wgsl",
        "focusforge-gpu-range-fold",
        "fold",
        shape_b
    );
    pipeline_getter!(
        range_fold_u16,
        "range_projection.wgsl",
        "focusforge-gpu-range-fold-u16",
        "fold_u16",
        shape_c
    );
    pipeline_getter!(
        range_violation,
        "range_projection.wgsl",
        "focusforge-gpu-range-violation",
        "violation",
        shape_c
    );
    pipeline_getter!(
        range_ellipse,
        "range_projection.wgsl",
        "focusforge-gpu-range-ellipse",
        "ellipse",
        shape_b
    );
    pipeline_getter!(
        range_vote,
        "range_projection.wgsl",
        "focusforge-gpu-range-vote",
        "vote",
        shape_c
    );
    pipeline_getter!(
        range_gather,
        "range_projection.wgsl",
        "focusforge-gpu-range-gather",
        "gather",
        shape_c
    );
    pipeline_getter!(
        range_blend,
        "range_projection.wgsl",
        "focusforge-gpu-range-blend",
        "blend",
        shape_d
    );
}

/// One `f32` pyramid level's buffer plus the dimensions needed to dispatch
/// a kernel over it -- an internal bookkeeping convenience for
/// [`fuse_tile_gpu`]'s per-frame gaussian list, mirroring
/// `focusforge_core::fuse::pyramid::Plane`'s shape with the data replaced
/// by a device buffer. Not exposed to [`convert`], [`pyramid`] or
/// [`select`]: those take plain buffers and dimensions so a per-kernel
/// parity test in a different crate can call them without this type.
pub(crate) struct GpuPlane {
    buffer: wgpu::Buffer,
    width: u32,
    height: u32,
    spp: u32,
}

type ScratchKey = (&'static str, u64);

/// One tile frame's commands, recorded into one encoder and submitted once.
/// [`scratch`](Self::scratch) and [`uniform`](Self::uniform) pool storage and
/// uniform buffers by label and size, reused by each later batch and never
/// zeroed ([`clear`](Self::clear) records a device-side zero); a buffer that
/// must start at zero and is not cleared is a fresh [`create_storage_buffer`].
/// The host writes a pooled coordinate or uniform buffer only before the
/// submit that reads it.
pub struct TileBatch<'a> {
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    encoder: Option<wgpu::CommandEncoder>,
    scratch: HashMap<ScratchKey, Vec<wgpu::Buffer>>,
    taken: HashMap<ScratchKey, usize>,
    uniforms: HashMap<ScratchKey, Vec<wgpu::Buffer>>,
    taken_uniforms: HashMap<ScratchKey, usize>,
    params: HashMap<Vec<u8>, wgpu::Buffer>,
    retained: Vec<wgpu::Buffer>,
}

impl<'a> TileBatch<'a> {
    pub fn new(device: &'a wgpu::Device, queue: &'a wgpu::Queue) -> Self {
        Self {
            device,
            queue,
            encoder: None,
            scratch: HashMap::new(),
            taken: HashMap::new(),
            uniforms: HashMap::new(),
            taken_uniforms: HashMap::new(),
            params: HashMap::new(),
            retained: Vec::new(),
        }
    }

    pub fn device(&self) -> &'a wgpu::Device {
        self.device
    }

    pub fn queue(&self) -> &'a wgpu::Queue {
        self.queue
    }

    /// A pooled storage buffer of `byte_len` bytes, distinct from every other
    /// buffer handed out since the last [`submit`](Self::submit).
    pub(crate) fn scratch(&mut self, byte_len: u64, label: &'static str) -> wgpu::Buffer {
        let key = (label, byte_len);
        let taken = self.taken.entry(key).or_default();
        let pool = self.scratch.entry(key).or_default();
        if *taken == pool.len() {
            pool.push(create_storage_buffer(self.device, byte_len, label));
        }
        let buffer = pool[*taken].clone();
        *taken += 1;
        buffer
    }

    /// A uniform buffer holding `bytes`, created once per distinct content and
    /// shared by every dispatch that binds it.
    pub(crate) fn params(&mut self, bytes: &[u8]) -> wgpu::Buffer {
        if let Some(buffer) = self.params.get(bytes) {
            return buffer.clone();
        }
        let buffer = upload_params(self.device, self.queue, bytes);
        self.params.insert(bytes.to_vec(), buffer.clone());
        buffer
    }

    /// A pooled uniform buffer holding `bytes`, distinct from every other
    /// uniform handed out since the last [`submit`](Self::submit) and
    /// rewritten on each reuse: for contents that change per frame.
    pub(crate) fn uniform(&mut self, bytes: &[u8], label: &'static str) -> wgpu::Buffer {
        let key = (label, bytes.len() as u64);
        let taken = self.taken_uniforms.entry(key).or_default();
        let pool = self.uniforms.entry(key).or_default();
        if *taken == pool.len() {
            pool.push(upload_params(self.device, self.queue, bytes));
        } else {
            let _stage = gpu_tile_stage(TimingCounter::GpuTileUploadNs);
            #[cfg(feature = "gpu-tests")]
            crate::harness::forced_upload_loss();
            self.queue.write_buffer(&pool[*taken], 0, bytes);
            record_timing(TimingCounter::UploadBytes, bytes.len() as u64);
        }
        let buffer = pool[*taken].clone();
        *taken += 1;
        buffer
    }

    /// Records a device-side zero of `buffer`, which needs `COPY_DST`.
    pub(crate) fn clear(&mut self, buffer: &wgpu::Buffer) {
        self.encoder().clear_buffer(buffer, 0, None);
    }

    /// Records a device-side copy of `source` into a fresh storage buffer and
    /// returns it: a pooled buffer's contents kept past the next submit.
    pub(crate) fn copy_to_new(&mut self, source: &wgpu::Buffer, label: &str) -> wgpu::Buffer {
        let copy = create_storage_buffer(self.device, source.size(), label);
        self.encoder()
            .copy_buffer_to_buffer(source, 0, &copy, 0, source.size());
        copy
    }

    fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        let device = self.device;
        self.encoder.get_or_insert_with(|| {
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("focusforge-gpu-fuse-batch"),
            })
        })
    }

    /// Keeps `buffer` alive until the next [`submit`](Self::submit), for a
    /// buffer the host wrote that this batch's commands read.
    pub(crate) fn retain(&mut self, buffer: wgpu::Buffer) -> wgpu::Buffer {
        self.retained.push(buffer.clone());
        buffer
    }

    /// Records one 1-D dispatch; see [`record_dispatch`].
    pub(crate) fn record(
        &mut self,
        pipeline: &Pipeline,
        entries: &[wgpu::BindGroupEntry],
        invocation_count: u32,
        label: &str,
    ) {
        let device = self.device;
        record_dispatch(
            device,
            self.encoder(),
            pipeline,
            entries,
            linear_groups(invocation_count),
            label,
        );
    }

    /// Submits everything recorded since the last submit as one command
    /// buffer, returning its submission index; a batch with nothing recorded
    /// submits nothing.
    pub fn submit(&mut self) -> Option<wgpu::SubmissionIndex> {
        let _scope = measurement_scope("gpu_cpu_submit");
        let index = self.encoder.take().map(|encoder| {
            record_timing(TimingCounter::CpuSubmissions, 1);
            self.queue.submit(Some(encoder.finish()))
        });
        self.retained.clear();
        self.taken.clear();
        self.taken_uniforms.clear();
        index
    }
}

/// Converts an already-resident packed-`u32` buffer (`packed_len(width *
/// height * spp)` bytes, two `u16` per `u32`, low half first, chunky sample
/// order -- `crate::pack`, `crate::warp::warp_dispatch`'s own destination
/// buffer) into a [`GpuPlane`] via [`convert::plane_from_u16`]. This is the
/// no-repack join the fused pipeline needs at the warp -> fusion boundary:
/// the warp kernel's destination buffer is byte-for-byte what this function
/// consumes, so nothing here ever downloads or re-uploads a sample.
pub(crate) fn plane_from_packed(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    packed: &wgpu::Buffer,
    width: u32,
    height: u32,
    spp: u32,
) -> GpuPlane {
    let _stage = gpu_tile_stage(TimingCounter::GpuTilePyramidNs);
    let sample_count = width as usize * height as usize * spp as usize;
    let word_count = (packed_len(sample_count) / 4) as u32;
    let buffer = convert::plane_from_u16(batch, pipelines, packed, word_count, sample_count as u32);
    GpuPlane {
        buffer,
        width,
        height,
        spp,
    }
}

/// Wraps an already-resident `f32` buffer of `width * height * spp` samples
/// on the 16-bit scale as a [`GpuPlane`]: the `f32` path's join, with no
/// pack and no conversion kernel.
pub(crate) fn plane_from_f32(buffer: wgpu::Buffer, width: u32, height: u32, spp: u32) -> GpuPlane {
    GpuPlane {
        buffer,
        width,
        height,
        spp,
    }
}

/// Builds the Gaussian pyramid `G_0..G_N` of `base` on the GPU -- `levels`
/// [`pyramid::reduce`] dispatches, `G_0` being `base` itself (no dispatch),
/// mirroring `focusforge_core::fuse::pyramid::gaussian_levels`.
fn gaussian_levels_gpu(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    base: GpuPlane,
    levels: u32,
) -> Vec<GpuPlane> {
    let mut gaussians = Vec::with_capacity(levels as usize + 1);
    gaussians.push(base);
    for _ in 0..levels {
        let (src_width, src_height, spp) = {
            let src = gaussians.last().expect("gaussians is never empty");
            (src.width, src.height, src.spp)
        };
        let src_buffer = &gaussians.last().expect("gaussians is never empty").buffer;
        let (buffer, out_width, out_height) =
            pyramid::reduce(batch, pipelines, src_buffer, src_width, src_height, spp);
        gaussians.push(GpuPlane {
            buffer,
            width: out_width,
            height: out_height,
            spp,
        });
    }
    gaussians
}

/// One frame's resident base plane and, when the frame has uncovered pixels,
/// its row-major coverage mask over the tile rect.
pub(crate) type FrameSource = (GpuPlane, Option<Vec<bool>>);

/// Bit 31 of a weighted-average pixel's winner word: a score passed the
/// 16-bit window ceiling, or a sample reached [`SAMPLE_ROOM`]
/// (`weighted_average.wgsl`'s `HOST_FLAG`). A NaN or infinite sample is
/// flagged where the implementation honours comparisons on them; WGSL does
/// not promise that.
const HOST_REQUIRED: u32 = 1 << 31;
/// A frame as sourced: its transferred buffer (packed `u16` samples or `f32`
/// samples, by the stack's sample format) and, where the frame leaves pixels
/// uncovered, its coverage mask.
pub(crate) type SourcedFrame = (wgpu::Buffer, Option<Vec<bool>>);

/// The base plane of a sourced frame's `buffer`: unpacked from `u16` samples,
/// or the `f32` buffer itself.
fn base_plane(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    buffer: wgpu::Buffer,
    format: SampleFormat,
    (width, height): (u32, u32),
    spp: u32,
) -> GpuPlane {
    match format {
        SampleFormat::U16 => plane_from_packed(batch, pipelines, &buffer, width, height, spp),
        SampleFormat::F32 => plane_from_f32(buffer, width, height, spp),
    }
}

fn upload_u32(device: &wgpu::Device, queue: &wgpu::Queue, values: &[u32]) -> wgpu::Buffer {
    let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    upload_storage(device, queue, &bytes, "focusforge-gpu-fuse-eligibility")
}

/// Whether `mask` excludes no pixel, so the exclude pass would change nothing.
fn all_true(mask: &[bool]) -> bool {
    mask.iter().all(|&ok| ok)
}

fn upload_mask(device: &wgpu::Device, queue: &wgpu::Queue, mask: &[bool]) -> wgpu::Buffer {
    let values: Vec<u32> = mask.iter().map(|&ok| u32::from(ok)).collect();
    upload_u32(device, queue, &values)
}

/// The running best for one Laplacian level across frames: its level data
/// (in-place-updated by [`select::select`]) and its interleaved
/// `(score, winner)` plane.
struct BestLevel {
    level: wgpu::Buffer,
    best: wgpu::Buffer,
    width: u32,
    height: u32,
}

/// A sample type the fused composite is read back as: `u16` quantizes the
/// collapsed `f32` plane on the device and reads it packed, `f32` reads the
/// plane itself, nothing clamped.
pub trait FusedSample: Sample {
    /// Whether the composite is quantized to the sample type, so range
    /// projection reads it quantized too.
    const NARROWS: bool;

    /// The buffer to read back for `plane`'s `sample_count` samples.
    fn finalize(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipelines: &FusionPipelines,
        plane: wgpu::Buffer,
        sample_count: usize,
    ) -> wgpu::Buffer;

    /// The bytes of the finalized buffer holding `sample_count` samples, a
    /// multiple of 4.
    fn byte_len(sample_count: usize) -> usize;

    /// Decodes the first [`FusedSample::byte_len`] bytes of `bytes` read from
    /// the finalized buffer into `sample_count` samples.
    fn decode(bytes: &[u8], sample_count: usize) -> Vec<Self>;
}

impl FusedSample for u16 {
    const NARROWS: bool = true;

    fn finalize(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipelines: &FusionPipelines,
        plane: wgpu::Buffer,
        sample_count: usize,
    ) -> wgpu::Buffer {
        let word_count = (packed_len(sample_count) / 4) as u32;
        convert::plane_to_u16(
            device,
            queue,
            pipelines,
            &plane,
            word_count,
            sample_count as u32,
        )
    }

    fn byte_len(sample_count: usize) -> usize {
        packed_len(sample_count)
    }

    fn decode(bytes: &[u8], sample_count: usize) -> Vec<Self> {
        unpack_samples(bytes, sample_count)
    }
}

impl FusedSample for f32 {
    const NARROWS: bool = false;

    fn finalize(
        _device: &wgpu::Device,
        _queue: &wgpu::Queue,
        _pipelines: &FusionPipelines,
        plane: wgpu::Buffer,
        _sample_count: usize,
    ) -> wgpu::Buffer {
        plane
    }

    fn byte_len(sample_count: usize) -> usize {
        sample_count * 4
    }

    fn decode(bytes: &[u8], sample_count: usize) -> Vec<Self> {
        bytes[..sample_count * 4]
            .chunks_exact(4)
            .map(|word| {
                f32::from_le_bytes(word.try_into().expect("chunks_exact(4) yields 4 bytes"))
            })
            .collect()
    }
}

/// The samples, the `f32` scores or weights and the winning frames of a tile.
type Readback<O> = (Vec<O>, Vec<f32>, Vec<u32>);

/// Reads back, in one staging buffer, the finalized composite of
/// `sample_count` samples and `best` (`pixel_count` interleaved `(f32, u32)`
/// pairs: a score or weight and the winning frame); returns the samples, the
/// `f32`s and the `u32`s.
fn read_composite_and_best<O: FusedSample>(
    shared: &SharedDevice,
    composite: &wgpu::Buffer,
    sample_count: usize,
    best: &wgpu::Buffer,
    pixel_count: usize,
) -> Result<Readback<O>, AlgorithmError> {
    let (device, queue) = (shared.device(), shared.queue());
    // The best pairs start 4-byte aligned because the composite's length is a
    // multiple of 4.
    let composite_len = O::byte_len(sample_count);
    let total_len = (composite_len + pixel_count * 8) as u64;
    let staging = create_staging_buffer(device, total_len, "focusforge-gpu-readback-staging");
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("focusforge-gpu-readback-encoder"),
    });
    encoder.copy_buffer_to_buffer(composite, 0, &staging, 0, composite_len as u64);
    encoder.copy_buffer_to_buffer(
        best,
        0,
        &staging,
        composite_len as u64,
        (pixel_count * 8) as u64,
    );
    let submission = submit(queue, encoder);
    let bytes = collect_staging(device, &staging, total_len, submission, WAIT_TIMEOUT)?;
    let samples = O::decode(&bytes[..composite_len], sample_count);
    let mut floats = Vec::with_capacity(pixel_count);
    let mut words = Vec::with_capacity(pixel_count);
    for pair in bytes[composite_len..].chunks_exact(8) {
        floats.push(f32::from_le_bytes(pair[0..4].try_into().expect("4 bytes")));
        words.push(u32::from_le_bytes(pair[4..8].try_into().expect("4 bytes")));
    }
    Ok((samples, floats, words))
}

/// Fuses `rect` across `frame_count` frames at pyramid depth `levels`,
/// entirely on the GPU -- the WGSL twin of `Laplacian::fuse` (`u16`) or
/// `Laplacian::fuse_f32` (`f32`). With range projection on at opening radius
/// `range_projection`, the collapsed composite is then projected toward the
/// frames' luma range, which
/// takes a second pass of `source` over the frames the opened pixels need
/// (none when nothing opens; a frame the tile kept resident is converted again
/// with no new read, upload or warp). `source` supplies frame
/// `i`'s transferred buffer, resident, in `format`; with range projection on,
/// a packed `u16` frame is converted and folded into the range in one
/// dispatch. The one readback at the tail (composite and Z-Map together) is
/// the only one; the module docs cover why frame 0 needs no
/// special case. With `wait_previous_frame`, each frame's submit is followed
/// by a wait on the frame before it, which bounds the host staging and
/// deferred frees outstanding at one frame's worth; the result is unchanged.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fuse_planes_gpu<O: FusedSample>(
    shared: &SharedDevice,
    pipelines: &FusionPipelines,
    frame_count: usize,
    rect: Rect,
    samples_per_pixel: u32,
    levels: u32,
    range_projection: Option<u32>,
    wait_previous_frame: bool,
    format: SampleFormat,
    source: &mut dyn FnMut(usize, &mut TileBatch) -> Result<SourcedFrame, AlgorithmError>,
) -> Result<TileOutput<O>, AlgorithmError> {
    if range_projection.is_some() {
        focusforge_core::fuse::range_projection::check_channels(samples_per_pixel)?;
    }
    let _tile = gpu_tile_scope();
    let device = shared.device();
    let queue = shared.queue();
    let spp = samples_per_pixel;
    let mut batch = TileBatch::new(device, queue);

    let mut best_levels: Vec<Option<BestLevel>> = (0..levels).map(|_| None).collect();
    let mut residual_sum: Option<(wgpu::Buffer, wgpu::Buffer)> = None;
    let mut residual_dims = (0u32, 0u32);
    // Frames contributing at each residual pixel.
    let mut residual_counts: Vec<u32> = Vec::new();
    let mut previous_frame: Option<wgpu::SubmissionIndex> = None;
    let range =
        range_projection.map(|_| range_projection::new_range(&batch, rect.width * rect.height));

    for frame in 0..frame_count {
        let (buffer, covered) = source(frame, &mut batch)?;
        let size = (rect.width, rect.height);
        let base = match (&range, format) {
            (Some(range), SampleFormat::U16) => range_projection::fold_u16(
                &mut batch,
                pipelines,
                range,
                &buffer,
                rect.width,
                rect.height,
                covered.as_deref(),
                frame as u32,
                spp,
            ),
            (range, _) => {
                let base = base_plane(&mut batch, pipelines, buffer, format, size, spp);
                if let Some(range) = range {
                    range_projection::fold(
                        &mut batch,
                        pipelines,
                        range,
                        &base,
                        covered.as_deref(),
                        frame as u32,
                    );
                }
                base
            }
        };
        // A frame whose every eligibility mask is all-true takes the unmasked
        // path: no upload, no exclude pass, a plain `+1` residual count.
        let masks = covered
            .as_deref()
            .map(|covered| EligibleMasks::new(covered, rect.width, rect.height, levels))
            .filter(|masks| {
                !masks.levels.iter().all(|m| all_true(m)) || !all_true(&masks.residual)
            });
        let gaussians = {
            let _stage = gpu_tile_stage(TimingCounter::GpuTilePyramidNs);
            gaussian_levels_gpu(&mut batch, pipelines, base, levels)
        };

        for k in 0..levels as usize {
            let (g_k1_buffer, g_k1_width, g_k1_height, g_k1_spp) = {
                let g = &gaussians[k + 1];
                (&g.buffer, g.width, g.height, g.spp)
            };
            let (g_k_width, g_k_height, g_k_spp) = {
                let g = &gaussians[k];
                (g.width, g.height, g.spp)
            };
            let laplacian_len = g_k_width * g_k_height * g_k_spp;
            let laplacian = {
                let _stage = gpu_tile_stage(TimingCounter::GpuTilePyramidNs);
                let expanded = pyramid::expand(
                    &mut batch,
                    pipelines,
                    g_k1_buffer,
                    g_k1_width,
                    g_k1_height,
                    g_k1_spp,
                    g_k_width,
                    g_k_height,
                );
                pyramid::sub(
                    &mut batch,
                    pipelines,
                    &gaussians[k].buffer,
                    &expanded,
                    laplacian_len,
                )
            };

            let _select = gpu_tile_stage(TimingCounter::GpuTileSelectNs);
            let radius = score_radius(levels, k as u32);
            let score = select::score(
                &mut batch, pipelines, &laplacian, g_k_width, g_k_height, g_k_spp, radius,
            );
            if let Some(masks) = masks.as_ref().filter(|masks| !all_true(&masks.levels[k])) {
                let mask = batch.retain(upload_mask(device, queue, &masks.levels[k]));
                select::exclude(
                    &mut batch,
                    pipelines,
                    &score,
                    &mask,
                    g_k_width * g_k_height,
                    1,
                    f32::NEG_INFINITY,
                );
            }

            let slot = best_levels[k].get_or_insert_with(|| BestLevel {
                level: create_storage_buffer(
                    device,
                    u64::from(laplacian_len) * 4,
                    "focusforge-gpu-fuse-best-level",
                ),
                best: {
                    let count = (g_k_width as usize) * (g_k_height as usize);
                    let mut bytes = Vec::with_capacity(count * 8);
                    for _ in 0..count {
                        bytes.extend_from_slice(&f32::NEG_INFINITY.to_le_bytes());
                        bytes.extend_from_slice(&u32::from(NO_SOURCE).to_le_bytes());
                    }
                    upload_storage(device, queue, &bytes, "focusforge-gpu-fuse-best")
                },
                width: g_k_width,
                height: g_k_height,
            });

            select::select(
                &mut batch,
                pipelines,
                &laplacian,
                &score,
                &slot.level,
                &slot.best,
                g_k_width,
                g_k_height,
                g_k_spp,
                frame as u32,
            );
        }

        let _residual = gpu_tile_stage(TimingCounter::GpuTileSelectNs);
        let residual_idx = levels as usize;
        let (residual_buffer, residual_width, residual_height, residual_spp) = {
            let g = &gaussians[residual_idx];
            (&g.buffer, g.width, g.height, g.spp)
        };
        residual_dims = (residual_width, residual_height);
        let residual_len = residual_width * residual_height * residual_spp;
        let (hi, lo) = residual_sum.get_or_insert_with(|| {
            let plane = |label| create_storage_buffer(device, u64::from(residual_len) * 4, label);
            (
                plane("focusforge-gpu-fuse-residual-sum-hi"),
                plane("focusforge-gpu-fuse-residual-sum-lo"),
            )
        });
        if residual_counts.is_empty() {
            residual_counts = vec![0; (residual_width * residual_height) as usize];
        }
        match masks.as_ref().filter(|masks| !all_true(&masks.residual)) {
            Some(masks) => {
                let mask = batch.retain(upload_mask(device, queue, &masks.residual));
                select::exclude(
                    &mut batch,
                    pipelines,
                    residual_buffer,
                    &mask,
                    residual_len,
                    residual_spp,
                    0.0,
                );
                for (count, &ok) in residual_counts.iter_mut().zip(&masks.residual) {
                    *count += u32::from(ok);
                }
            }
            None => residual_counts.iter_mut().for_each(|count| *count += 1),
        }
        select::accumulate(&mut batch, pipelines, hi, lo, residual_buffer, residual_len);
        let submitted = batch.submit();
        if wait_previous_frame {
            // One frame stays in flight, so the device keeps working while the
            // previous frame's staging and deferred frees are released.
            if let Some(previous) = std::mem::replace(&mut previous_frame, submitted) {
                wait_for_submission(device, previous)?;
            }
        }
    }

    let reconstruct = gpu_tile_stage(TimingCounter::GpuTileReconstructNs);
    let (sum_buffer, lo_buffer) =
        residual_sum.expect("frame_count >= 1 guarantees at least one residual accumulated");
    let residual_len = residual_dims.0 * residual_dims.1 * spp;
    let counts = batch.retain(upload_u32(device, queue, &residual_counts));
    select::mean_by_count(
        &mut batch,
        pipelines,
        &sum_buffer,
        &lo_buffer,
        &counts,
        residual_len,
        spp,
    );

    // Collapse: coarsest to finest, `A_k = L_k + expand(A_{k+1})`.
    let mut current_buffer = sum_buffer;
    let mut current_width = residual_dims.0;
    let mut current_height = residual_dims.1;
    let mut winner_buffer: Option<(wgpu::Buffer, u32, u32)> = None;
    for k in (0..levels as usize).rev() {
        let slot = best_levels[k]
            .take()
            .expect("every level 0..levels was populated by at least frame 0");
        if k == 0 {
            winner_buffer = Some((slot.best, slot.width, slot.height));
        }
        let expanded = pyramid::expand(
            &mut batch,
            pipelines,
            &current_buffer,
            current_width,
            current_height,
            spp,
            slot.width,
            slot.height,
        );
        let combined_len = slot.width * slot.height * spp;
        current_buffer = pyramid::add(&mut batch, pipelines, &slot.level, &expanded, combined_len);
        current_width = slot.width;
        current_height = slot.height;
    }

    if let (Some(radius), Some(range)) = (range_projection, &range) {
        // The second pass converts without folding: the range is complete.
        let mut converted =
            |frame: usize, batch: &mut TileBatch| -> Result<FrameSource, AlgorithmError> {
                let (buffer, covered) = source(frame, batch)?;
                let plane = base_plane(
                    batch,
                    pipelines,
                    buffer,
                    format,
                    (rect.width, rect.height),
                    spp,
                );
                Ok((plane, covered))
            };
        range_projection::project(
            &mut batch,
            pipelines,
            &mut converted,
            &current_buffer,
            range,
            rect,
            frame_count,
            radius,
            O::NARROWS,
            spp,
            wait_previous_frame,
        )?;
    }
    batch.submit();

    let sample_count = current_width as usize * current_height as usize * spp as usize;
    let out_buffer = O::finalize(device, queue, pipelines, current_buffer, sample_count);
    drop(reconstruct);

    let readback = gpu_tile_stage(TimingCounter::GpuTileReadbackNs);

    let (winner_best, ww, wh) = winner_buffer.expect("levels >= 1 guarantees a level-0 winner");
    let winner_count = ww as usize * wh as usize;
    let (samples, scores, winners) = read_composite_and_best::<O>(
        shared,
        &out_buffer,
        sample_count,
        &winner_best,
        winner_count,
    )?;
    let zmap: Vec<u16> = winners.iter().map(|&winner| winner as u16).collect();
    drop(readback);

    validate_tile(&zmap, frame_count as u32).map_err(|source| AlgorithmError::Failed {
        algorithm: "laplacian-gpu".to_string(),
        detail: source.to_string(),
    })?;

    Ok(TileOutput {
        tile: Tile {
            rect,
            samples_per_pixel: spp,
            samples,
        },
        zmap,
        sharpness: Some(Sharpness::Score(scores)),
    })
}

/// The magnitude below which every sample of a tile must lie for the device
/// blend: [`device_weight_scale`] leaves room for samples under it, and a tile
/// with a larger one is finished on the host.
const SAMPLE_ROOM: f32 = 65536.0;

/// The weight scale of the device blend: [`weight_scale`] lowered by a power
/// of two so the sums stay finite in `f32`. The numerator multiplies a weight
/// by a sample below [`SAMPLE_ROOM`] (2^16) and every sum runs over
/// `frame_count` frames, so the weights carry `17 + ceil(log2(frame_count))`
/// bits of headroom. The blend is a ratio of sums over the same weights, so
/// the scale cancels.
fn device_weight_scale(spp: u32, radius: u32, exponent: f32, frame_count: usize) -> f32 {
    let headroom = 17 + frame_count.next_power_of_two().trailing_zeros();
    // Weights are `(score * scale)^exponent`, so each bit of weight headroom
    // costs `1 / exponent` of a bit of scale.
    let shift = (headroom as f32 / exponent).ceil() as i32;
    weight_scale(spp, radius, exponent) * 2.0f32.powi(-shift)
}

/// Records one frame's windowed score at `radius` over `base`: the level-0
/// detail `base - expand(reduce(base))`, then `select::score_integer` -- the device
/// twin of `score_plane` over `detail_plane`.
fn detail_score(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    base: &GpuPlane,
    radius: u32,
) -> wgpu::Buffer {
    let (width, height, spp) = (base.width, base.height, base.spp);
    let detail = {
        let _stage = gpu_tile_stage(TimingCounter::GpuTilePyramidNs);
        let (reduced, reduced_width, reduced_height) =
            pyramid::reduce(batch, pipelines, &base.buffer, width, height, spp);
        let blurred = pyramid::expand(
            batch,
            pipelines,
            &reduced,
            reduced_width,
            reduced_height,
            spp,
            width,
            height,
        );
        pyramid::sub(
            batch,
            pipelines,
            &base.buffer,
            &blurred,
            width * height * spp,
        )
    };
    let _stage = gpu_tile_stage(TimingCounter::GpuTileSelectNs);
    select::score_integer(batch, pipelines, &detail, width, height, spp, radius)
}

/// Fuses `rect` across `frame_count` frames by the windowed sharpness weight
/// at `radius` and `exponent` on the GPU: the WGSL twin of
/// `WeightedAverage::fuse` (`u16`) or `fuse_f32` (`f32`), with `source`,
/// `wait_previous_frame` and `format` as in [`fuse_planes_gpu`]; weights run in `f32` at
/// [`device_weight_scale`]. A window score past the 16-bit ceiling, or a sample
/// not below [`SAMPLE_ROOM`], makes the tile `AlgorithmError::HostRequired`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fuse_weighted_planes_gpu<O: FusedSample>(
    shared: &SharedDevice,
    pipelines: &FusionPipelines,
    frame_count: usize,
    rect: Rect,
    samples_per_pixel: u32,
    radius: u32,
    exponent: f32,
    wait_previous_frame: bool,
    format: SampleFormat,
    source: &mut dyn FnMut(usize, &mut TileBatch) -> Result<SourcedFrame, AlgorithmError>,
) -> Result<TileOutput<O>, AlgorithmError> {
    let _tile = gpu_tile_scope();
    let device = shared.device();
    let queue = shared.queue();
    let spp = samples_per_pixel;
    let (width, height) = (rect.width, rect.height);
    let pixel_count = width as usize * height as usize;
    let sample_count = pixel_count * spp as usize;
    let (pixels, samples) = (pixel_count as u32, sample_count as u32);
    let scale = device_weight_scale(spp, radius, exponent, frame_count);
    let ceiling = weight_score_ceiling(spp, radius);
    let mut batch = TileBatch::new(device, queue);

    // Per pixel `{best weight, winner}` and `{den, eligible count}`; per
    // sample the weighted and the plain sums. Only the best starts nonzero.
    let best = {
        let mut bytes = Vec::with_capacity(pixel_count * 8);
        for _ in 0..pixel_count {
            bytes.extend_from_slice(&(-1.0f32).to_le_bytes());
            bytes.extend_from_slice(&u32::from(NO_SOURCE).to_le_bytes());
        }
        upload_storage(device, queue, &bytes, "focusforge-gpu-fuse-weighted-best")
    };
    let zeroed = |bytes: usize, label| create_storage_buffer(device, bytes as u64, label);
    let total = zeroed(pixel_count * 8, "focusforge-gpu-fuse-weighted-total");
    let numerator = zeroed(sample_count * 4, "focusforge-gpu-fuse-weighted-numerator");
    let plain_sum = zeroed(sample_count * 4, "focusforge-gpu-fuse-weighted-plain-sum");
    let mut previous_frame: Option<wgpu::SubmissionIndex> = None;

    for frame in 0..frame_count {
        let (buffer, covered) = source(frame, &mut batch)?;
        let base = base_plane(&mut batch, pipelines, buffer, format, (width, height), spp);
        let score = detail_score(&mut batch, pipelines, &base, radius);

        let _select = gpu_tile_stage(TimingCounter::GpuTileSelectNs);
        if let Some(mask) = covered
            .as_deref()
            .map(|covered| eligible_mask(covered, width, height, radius))
            .filter(|mask| !all_true(mask))
        {
            let mask = batch.retain(upload_mask(device, queue, &mask));
            select::exclude(&mut batch, pipelines, &score, &mask, pixels, 1, -1.0);
        }
        let weight = batch.scratch(u64::from(pixels) * 4, "focusforge-gpu-fuse-weighted-weight");
        select::weigh(
            &mut batch,
            pipelines,
            &score,
            &weight,
            &best,
            &total,
            pixels,
            frame as u32,
            scale,
            exponent,
            ceiling,
        );
        select::flag_large_samples(
            &mut batch,
            pipelines,
            &base.buffer,
            &best,
            samples,
            spp,
            SAMPLE_ROOM,
        );
        select::blend_accumulate(
            &mut batch,
            pipelines,
            &weight,
            &base.buffer,
            &numerator,
            &plain_sum,
            samples,
            spp,
        );
        let submitted = batch.submit();
        if wait_previous_frame
            && let Some(previous) = std::mem::replace(&mut previous_frame, submitted)
        {
            wait_for_submission(device, previous)?;
        }
    }

    let reconstruct = gpu_tile_stage(TimingCounter::GpuTileReconstructNs);
    let blended = create_storage_buffer(
        device,
        sample_count as u64 * 4,
        "focusforge-gpu-fuse-weighted-blended",
    );
    select::blend_finish(
        &mut batch, pipelines, &numerator, &plain_sum, &total, &blended, samples, spp,
    );
    batch.submit();
    let out_buffer = O::finalize(device, queue, pipelines, blended, sample_count);
    drop(reconstruct);

    let readback = gpu_tile_stage(TimingCounter::GpuTileReadbackNs);
    let (samples, weights, winners) =
        read_composite_and_best::<O>(shared, &out_buffer, sample_count, &best, pixel_count)?;
    drop(readback);

    if winners.iter().any(|winner| winner & HOST_REQUIRED != 0) {
        return Err(AlgorithmError::HostRequired {
            reason: "a window score or a sample exceeds the 16-bit range the device weight is \
                     sized for"
                .to_string(),
        });
    }
    let zmap: Vec<u16> = winners.iter().map(|&winner| winner as u16).collect();
    validate_tile(&zmap, frame_count as u32).map_err(|source| AlgorithmError::Failed {
        algorithm: "weighted-average-gpu".to_string(),
        detail: source.to_string(),
    })?;
    // A pixel no frame was eligible at keeps its initial `-1.0`; the CPU twin
    // reports `-inf` there.
    let weights = weights
        .iter()
        .zip(&zmap)
        .map(|(&weight, &winner)| {
            if winner == NO_SOURCE {
                f64::NEG_INFINITY
            } else {
                f64::from(weight)
            }
        })
        .collect();

    Ok(TileOutput {
        tile: Tile {
            rect,
            samples_per_pixel: spp,
            samples,
        },
        zmap,
        sharpness: Some(Sharpness::Weight {
            weights,
            exponent: f64::from(exponent),
            scale: f64::from(scale),
        }),
    })
}

/// Fuses `rect` across `frame_count` frames by the smoothed sharpness score
/// on the GPU: the WGSL twin of `DepthMap::fuse` (`u16`) or `fuse_f32`
/// (`f32`), with `source`, `wait_previous_frame` and `format` as in
/// [`fuse_planes_gpu`].
/// A pixel takes the frame whose score, smoothed over `smoothing_radius`, is
/// strictly greater, carrying its samples. A sample not below [`SAMPLE_ROOM`]
/// makes the tile `AlgorithmError::HostRequired`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fuse_depth_planes_gpu<O: FusedSample>(
    shared: &SharedDevice,
    pipelines: &FusionPipelines,
    frame_count: usize,
    rect: Rect,
    samples_per_pixel: u32,
    (score_radius, smoothing_radius): (u32, u32),
    wait_previous_frame: bool,
    format: SampleFormat,
    source: &mut dyn FnMut(usize, &mut TileBatch) -> Result<SourcedFrame, AlgorithmError>,
) -> Result<TileOutput<O>, AlgorithmError> {
    let _tile = gpu_tile_scope();
    let device = shared.device();
    let queue = shared.queue();
    let spp = samples_per_pixel;
    let (width, height) = (rect.width, rect.height);
    let pixel_count = width as usize * height as usize;
    let sample_count = pixel_count * spp as usize;
    let (pixels, samples) = (pixel_count as u32, sample_count as u32);
    let mut batch = TileBatch::new(device, queue);

    // Per pixel `{best score, winner}`, seeded below any score (WGSL may
    // assume no infinities), and per sample the winner's own sample.
    let best = {
        let mut bytes = Vec::with_capacity(pixel_count * 8);
        for _ in 0..pixel_count {
            bytes.extend_from_slice(&(-1.0f32).to_le_bytes());
            bytes.extend_from_slice(&u32::from(NO_SOURCE).to_le_bytes());
        }
        upload_storage(device, queue, &bytes, "focusforge-gpu-fuse-depth-best")
    };
    let best_level = create_storage_buffer(
        device,
        sample_count as u64 * 4,
        "focusforge-gpu-fuse-depth-best-level",
    );
    let mut previous_frame: Option<wgpu::SubmissionIndex> = None;

    for frame in 0..frame_count {
        let (buffer, covered) = source(frame, &mut batch)?;
        let base = base_plane(&mut batch, pipelines, buffer, format, (width, height), spp);
        let raw = detail_score(&mut batch, pipelines, &base, score_radius);

        let _select = gpu_tile_stage(TimingCounter::GpuTileSelectNs);
        let smoothed = select::score(
            &mut batch,
            pipelines,
            &raw,
            width,
            height,
            1,
            smoothing_radius,
        );
        if let Some(mask) = covered
            .as_deref()
            .map(|covered| {
                depth_map::eligible_mask(covered, width, height, score_radius, smoothing_radius)
            })
            .filter(|mask| !all_true(mask))
        {
            let mask = batch.retain(upload_mask(device, queue, &mask));
            select::exclude(&mut batch, pipelines, &smoothed, &mask, pixels, 1, -1.0);
        }
        select::select(
            &mut batch,
            pipelines,
            &base.buffer,
            &smoothed,
            &best_level,
            &best,
            width,
            height,
            spp,
            frame as u32,
        );
        select::flag_large_samples(
            &mut batch,
            pipelines,
            &base.buffer,
            &best,
            samples,
            spp,
            SAMPLE_ROOM,
        );
        let submitted = batch.submit();
        if wait_previous_frame
            && let Some(previous) = std::mem::replace(&mut previous_frame, submitted)
        {
            wait_for_submission(device, previous)?;
        }
    }

    let reconstruct = gpu_tile_stage(TimingCounter::GpuTileReconstructNs);
    let out_buffer = O::finalize(device, queue, pipelines, best_level, sample_count);
    drop(reconstruct);

    let readback = gpu_tile_stage(TimingCounter::GpuTileReadbackNs);
    let (samples, scores, winners) =
        read_composite_and_best::<O>(shared, &out_buffer, sample_count, &best, pixel_count)?;
    drop(readback);

    if winners.iter().any(|winner| winner & HOST_REQUIRED != 0) {
        return Err(AlgorithmError::HostRequired {
            reason: "a sample exceeds the range the device score is sized for".to_string(),
        });
    }
    let zmap: Vec<u16> = winners.iter().map(|&winner| winner as u16).collect();
    validate_tile(&zmap, frame_count as u32).map_err(|source| AlgorithmError::Failed {
        algorithm: "depth-map-gpu".to_string(),
        detail: source.to_string(),
    })?;
    // A pixel no frame was eligible at keeps its initial `-1.0`; the CPU twin
    // reports `-inf` there.
    let scores = scores
        .iter()
        .zip(&zmap)
        .map(|(&score, &winner)| {
            if winner == NO_SOURCE {
                f32::NEG_INFINITY
            } else {
                score
            }
        })
        .collect();

    Ok(TileOutput {
        tile: Tile {
            rect,
            samples_per_pixel: spp,
            samples,
        },
        zmap,
        sharpness: Some(Sharpness::Score(scores)),
    })
}

/// Fuses `rect` across `frame_count` frames of `reader` at pyramid depth
/// `levels`, entirely on the GPU, returning the composite tile and the
/// Z-Map -- the WGSL twin of
/// `focusforge_core::fuse::laplacian::Laplacian::fuse`. Reads and uploads
/// every frame directly. `coverage[i]` is frame `i`'s coverage mask over
/// `rect` with `TileCtx::for_each_frame` semantics: missing or `None` means
/// every pixel is covered; [`crate::stack_tile::warp_fuse_tile_gpu`] is the
/// warp-then-fuse twin that keeps a warped frame resident instead.
#[allow(clippy::too_many_arguments)]
pub fn fuse_tile_gpu(
    shared: &SharedDevice,
    reader: &dyn TileReader,
    pipelines: &FusionPipelines,
    frame_count: usize,
    rect: Rect,
    samples_per_pixel: u32,
    levels: u32,
    coverage: &[Option<Vec<bool>>],
) -> Result<TileOutput, AlgorithmError> {
    let sample_count = rect.width as usize * rect.height as usize * samples_per_pixel as usize;

    // One host read buffer per tile: each frame's read overwrites every sample
    // of it, and the upload copies out before the next read.
    let mut samples: Vec<u16> = Vec::new();
    let mut source =
        |frame: usize, batch: &mut TileBatch| -> Result<SourcedFrame, AlgorithmError> {
            samples.resize(sample_count, 0);
            {
                let _stage = gpu_tile_stage(TimingCounter::GpuTileReadNs);
                reader.read(ReadReq::plain(frame, rect), ReadBuf::U16(&mut samples))?;
            }
            let covered = coverage.get(frame).cloned().flatten();
            let packed = upload_samples(
                batch.device(),
                batch.queue(),
                &samples,
                "focusforge-gpu-tile-upload",
            );
            Ok((packed, covered))
        };

    fuse_planes_gpu::<u16>(
        shared,
        pipelines,
        frame_count,
        rect,
        samples_per_pixel,
        levels,
        None,
        false,
        SampleFormat::U16,
        &mut source,
    )
}
