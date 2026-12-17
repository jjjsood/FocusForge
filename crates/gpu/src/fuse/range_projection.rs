// SPDX-License-Identifier: GPL-3.0-only

//! The GPU twin of `focusforge_core::fuse::range_projection`: the source luma
//! range folded while the frames stream ([`fold`], or [`fold_u16`] for a
//! frame still packed), then, on the collapsed plane, the violation, its
//! opening and the 3 x 3 vote ([`decide`]), the frames' samples at the opened
//! pixels ([`gather`], once per frame) and the feathered blend ([`blend`]).
//! [`project`] runs all of them after the collapse, and none of the last two
//! when no pixel is opened. The kernels are in `range_projection.wgsl`.

use focusforge_core::algorithm::AlgorithmError;
use focusforge_core::fuse::range_projection::ellipse_half_widths;
use focusforge_core::tile::Rect;
use focusforge_core::timing::{
    TimingCounter, gpu_tile_stage, range_second_pass_scope, record_timing,
};

use super::{FrameSource, FusionPipelines, GpuPlane, TileBatch, upload_mask, upload_u32};
use crate::pipeline::{entry, words_to_bytes};
use crate::transfer::{create_storage_buffer, download_buffer, wait_for_submission};

const RANGE_BYTES: u64 = 16;
const STATE_BYTES: u64 = 8;
const CHOICE_BYTES: u64 = 8;
const PICKED_BYTES: u64 = 16;

/// The violation and the vote's result, per pixel, on the device, and the
/// bitset of frames the opened pixels vote for or hold their bound in (bit
/// `f % 32` of word `f / 32`).
pub(crate) struct Opening {
    state: wgpu::Buffer,
    choice: wgpu::Buffer,
    needed: wgpu::Buffer,
}

/// Bytes of the needed-frame bitset over `frame_count` frames.
fn needed_bytes(frame_count: usize) -> u64 {
    4 * frame_count.div_ceil(32) as u64
}

fn uniform(batch: &mut TileBatch, pixels: u32, width: u32, args: [u32; 3]) -> wgpu::Buffer {
    let height = pixels / width;
    batch.params(&words_to_bytes(&[
        pixels, width, height, args[0], args[1], args[2], 0, 0,
    ]))
}

/// The per-pixel mask of a frame, or a placeholder word when it covers all.
fn coverage(batch: &mut TileBatch, covered: Option<&[bool]>) -> wgpu::Buffer {
    match covered {
        Some(covered) => batch.retain(upload_mask(batch.device(), batch.queue(), covered)),
        None => batch.scratch(4, "focusforge-gpu-range-no-coverage"),
    }
}

/// An empty range over `pixels` pixels: no frame has covered any yet.
pub(crate) fn new_range(batch: &TileBatch, pixels: u32) -> wgpu::Buffer {
    create_storage_buffer(
        batch.device(),
        u64::from(pixels) * RANGE_BYTES,
        "focusforge-gpu-range",
    )
}

/// Folds frame `frame`'s base plane into `range`; a pixel outside `covered`
/// is skipped, and the first frame holding a luma keeps it.
pub(crate) fn fold(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    range: &wgpu::Buffer,
    plane: &GpuPlane,
    covered: Option<&[bool]>,
    frame: u32,
) {
    let pixels = plane.width * plane.height;
    let cover = coverage(batch, covered);
    let args = [u32::from(covered.is_some()), frame + 1, plane.spp];
    let params = uniform(batch, pixels, plane.width, args);
    let pipeline = pipelines.range_fold(batch.device());
    let entries = [
        entry(0, &plane.buffer),
        entry(1, &cover),
        entry(2, range),
        entry(3, &params),
    ];
    batch.record(pipeline, &entries, pixels, "focusforge-gpu-range-fold");
}

/// Converts the packed `u16` frame `frame` (`width * height` pixels of `spp`
/// samples) into a plane, as `plane_from_packed` does, and folds the plane's
/// luma into `range` in the same dispatch; `fold`'s rules for `covered` apply
/// to the fold only, every pixel is converted.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fold_u16(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    range: &wgpu::Buffer,
    packed: &wgpu::Buffer,
    width: u32,
    height: u32,
    covered: Option<&[bool]>,
    frame: u32,
    spp: u32,
) -> GpuPlane {
    let _stage = gpu_tile_stage(TimingCounter::GpuTilePyramidNs);
    let pixels = width * height;
    let buffer = batch.scratch(
        u64::from(pixels) * 4 * u64::from(spp),
        "focusforge-gpu-range-fold-u16-plane",
    );
    let cover = coverage(batch, covered);
    let args = [u32::from(covered.is_some()), frame + 1, spp];
    let params = uniform(batch, pixels, width, args);
    let pipeline = pipelines.range_fold_u16(batch.device());
    let entries = [
        entry(0, packed),
        entry(1, &cover),
        entry(2, range),
        entry(3, &buffer),
        entry(4, &params),
    ];
    batch.record(pipeline, &entries, pixels, "focusforge-gpu-range-fold-u16");
    GpuPlane {
        buffer,
        width,
        height,
        spp,
    }
}

/// The violation of `composite` (`spp` samples per pixel), its opening at
/// `radius` and the vote over a stack of `frame_count` frames. `narrows` takes
/// the composite's samples through the `u16` quantization first.
#[allow(clippy::too_many_arguments)]
pub(crate) fn decide(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    composite: &wgpu::Buffer,
    range: &wgpu::Buffer,
    (width, height): (u32, u32),
    radius: u32,
    narrows: bool,
    frame_count: usize,
    spp: u32,
) -> Opening {
    let pixels = width * height;
    let bytes = |per_pixel: u64| u64::from(pixels) * per_pixel;
    let state = batch.scratch(bytes(STATE_BYTES), "focusforge-gpu-range-state");
    let violated = batch.scratch(bytes(4), "focusforge-gpu-range-violated");
    let params = uniform(batch, pixels, width, [u32::from(narrows), spp, 0]);
    let pipeline = pipelines.range_violation(batch.device());
    let entries = [
        entry(0, composite),
        entry(1, range),
        entry(2, &state),
        entry(3, &violated),
        entry(4, &params),
    ];
    batch.record(pipeline, &entries, pixels, "focusforge-gpu-range-violation");

    let half: Vec<u32> = ellipse_half_widths(radius)
        .into_iter()
        .map(|reach| reach as u32)
        .collect();
    let half = batch.retain(upload_u32(batch.device(), batch.queue(), &half));
    let eroded = batch.scratch(bytes(4), "focusforge-gpu-range-eroded");
    let opened = batch.scratch(bytes(4), "focusforge-gpu-range-opened");
    for (src, dst, target, invert) in [(&violated, &eroded, 0, 1), (&eroded, &opened, 1, 0)] {
        let params = uniform(batch, pixels, width, [radius, target, invert]);
        let pipeline = pipelines.range_ellipse(batch.device());
        let entries = [
            entry(0, src),
            entry(1, &half),
            entry(2, dst),
            entry(3, &params),
        ];
        batch.record(pipeline, &entries, pixels, "focusforge-gpu-range-ellipse");
    }

    let choice = batch.scratch(bytes(CHOICE_BYTES), "focusforge-gpu-range-choice");
    // A fresh buffer, zero until the vote sets bits.
    let needed = create_storage_buffer(
        batch.device(),
        needed_bytes(frame_count),
        "focusforge-gpu-range-needed",
    );
    let params = uniform(batch, pixels, width, [0, 0, 0]);
    let pipeline = pipelines.range_vote(batch.device());
    let entries = [
        entry(0, &opened),
        entry(1, &state),
        entry(2, &choice),
        entry(3, &needed),
        entry(4, &params),
    ];
    batch.record(pipeline, &entries, pixels, "focusforge-gpu-range-vote");
    Opening {
        state,
        choice,
        needed,
    }
}

/// A zeroed picked-sample plane for `pixels` pixels.
fn new_picked(batch: &TileBatch, pixels: u32) -> wgpu::Buffer {
    create_storage_buffer(
        batch.device(),
        u64::from(pixels) * PICKED_BYTES,
        "focusforge-gpu-range-picked",
    )
}

/// Takes frame `frame`'s samples at the opened pixels into `picked`.
fn gather(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    picked: &wgpu::Buffer,
    opening: &Opening,
    plane: &GpuPlane,
    covered: Option<&[bool]>,
    frame: u32,
) {
    let pixels = plane.width * plane.height;
    let cover = coverage(batch, covered);
    let args = [u32::from(covered.is_some()), frame, plane.spp];
    let params = uniform(batch, pixels, plane.width, args);
    let pipeline = pipelines.range_gather(batch.device());
    let entries = [
        entry(0, &plane.buffer),
        entry(1, &cover),
        entry(2, &opening.choice),
        entry(3, picked),
        entry(4, &params),
    ];
    batch.record(pipeline, &entries, pixels, "focusforge-gpu-range-gather");
}

/// Blends the picked samples into `composite` in place.
#[allow(clippy::too_many_arguments)]
fn blend(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    composite: &wgpu::Buffer,
    opening: &Opening,
    picked: &wgpu::Buffer,
    (width, height): (u32, u32),
    narrows: bool,
    spp: u32,
) {
    let pixels = width * height;
    let params = uniform(batch, pixels, width, [u32::from(narrows), spp, 0]);
    let pipeline = pipelines.range_blend(batch.device());
    let entries = [
        entry(0, &opening.state),
        entry(1, &opening.choice),
        entry(2, picked),
        entry(3, composite),
        entry(4, &params),
    ];
    batch.record(pipeline, &entries, pixels, "focusforge-gpu-range-blend");
}

/// Projects the collapsed `composite` of `rect` toward the folded `range`:
/// the opening, then, if it opened any pixel, the second pass over the frames
/// the opened pixels vote for or hold their bound in (ascending through
/// `source`) and the blend, recorded into `batch`. The opening is submitted
/// and its needed-frame bitset read back first; a tile that opens nothing
/// reads no frame. `wait_previous_frame` waits on the frame before each submit.
#[allow(clippy::too_many_arguments)]
pub(crate) fn project(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    source: &mut dyn FnMut(usize, &mut TileBatch) -> Result<FrameSource, AlgorithmError>,
    composite: &wgpu::Buffer,
    range: &wgpu::Buffer,
    rect: Rect,
    frame_count: usize,
    radius: u32,
    narrows: bool,
    spp: u32,
    wait_previous_frame: bool,
) -> Result<Opening, AlgorithmError> {
    let size = (rect.width, rect.height);
    let opening = decide(
        batch,
        pipelines,
        composite,
        range,
        size,
        radius,
        narrows,
        frame_count,
        spp,
    );
    batch.submit();
    let bits = download_buffer(
        batch.device(),
        batch.queue(),
        &opening.needed,
        needed_bytes(frame_count),
    )?;
    let frames: Vec<usize> = (0..frame_count)
        .filter(|f| (bits[f / 8] >> (f % 8)) & 1 != 0)
        .collect();
    if frames.is_empty() {
        return Ok(opening);
    }
    let picked = new_picked(batch, rect.width * rect.height);
    let mut previous_frame = None;
    let second_pass = range_second_pass_scope();
    for &frame in &frames {
        let (plane, covered) = source(frame, batch)?;
        gather(
            batch,
            pipelines,
            &picked,
            &opening,
            &plane,
            covered.as_deref(),
            frame as u32,
        );
        let submitted = batch.submit();
        if wait_previous_frame
            && let Some(previous) = std::mem::replace(&mut previous_frame, submitted)
        {
            wait_for_submission(batch.device(), previous)?;
        }
    }
    drop(second_pass);
    record_timing(
        TimingCounter::RangeSecondPassFrameTiles,
        frames.len() as u64,
    );
    blend(
        batch, pipelines, composite, &opening, &picked, size, narrows, spp,
    );
    Ok(opening)
}

/// The stages of range projection read back, for the parity tests.
#[cfg(feature = "gpu-tests")]
pub struct Stages {
    /// Per pixel, whether the opening kept it.
    pub opened: Vec<bool>,
    /// Per pixel, the voted frame where `opened`.
    pub chosen: Vec<Option<u16>>,
    /// The blended composite.
    pub composite: Vec<f32>,
    /// Per pixel, the folded `(lo, hi, ilo, ihi)`; `ilo` and `ihi` are the
    /// frame plus 1, 0 where no frame covers the pixel.
    pub range: Vec<(f32, f32, u32, u32)>,
}

/// Runs the range projection kernels on a `composite` of 1 to 4 samples per
/// pixel over `frames` (each as long as the composite, `coverage[i]` the optional
/// coverage of frame `i`), `narrows` as for a `u16` composite, and reads the
/// stages back.
#[cfg(feature = "gpu-tests")]
#[allow(clippy::too_many_arguments)]
pub fn run_stages(
    shared: &crate::device::SharedDevice,
    pipelines: &FusionPipelines,
    composite: &[f32],
    frames: &[Vec<f32>],
    coverage: &[Option<Vec<bool>>],
    (width, height): (u32, u32),
    radius: u32,
    narrows: bool,
) -> Result<Stages, AlgorithmError> {
    use super::plane_from_f32;
    use crate::transfer::{download_buffer, upload_f32};

    let (device, queue) = (shared.device(), shared.queue());
    let pixels = width * height;
    let spp = composite.len() as u32 / pixels;
    let failed = |source: crate::device::GpuError| AlgorithmError::Failed {
        algorithm: "range-projection".to_string(),
        detail: source.to_string(),
    };
    let plane_of =
        |samples: &[f32]| plane_from_f32(upload_f32(device, queue, samples), width, height, spp);
    let mut batch = TileBatch::new(device, queue);
    let range = new_range(&batch, pixels);
    for (f, samples) in frames.iter().enumerate() {
        let covered = coverage.get(f).and_then(|c| c.as_deref());
        fold(
            &mut batch,
            pipelines,
            &range,
            &plane_of(samples),
            covered,
            f as u32,
        );
    }
    let composite_buffer = upload_f32(device, queue, composite);
    let mut source = |f: usize, _: &mut TileBatch| -> Result<FrameSource, AlgorithmError> {
        Ok((plane_of(&frames[f]), coverage.get(f).cloned().flatten()))
    };
    let opening = project(
        &mut batch,
        pipelines,
        &mut source,
        &composite_buffer,
        &range,
        Rect::new(0, 0, width, height),
        frames.len(),
        radius,
        narrows,
        spp,
        false,
    )?;
    batch.submit();

    let words = download_buffer(
        device,
        queue,
        &opening.choice,
        u64::from(pixels) * CHOICE_BYTES,
    )
    .map_err(failed)?;
    let chosen: Vec<Option<u16>> = words
        .chunks_exact(8)
        .map(|pair| {
            let chosen = u32::from_le_bytes(pair[..4].try_into().expect("4 bytes"));
            (chosen != u32::MAX).then_some(chosen as u16)
        })
        .collect();
    let bytes = download_buffer(
        device,
        queue,
        &composite_buffer,
        u64::from(pixels * spp) * 4,
    )
    .map_err(failed)?;
    let folded = read_range(device, queue, &range, pixels).map_err(failed)?;
    Ok(Stages {
        range: folded,
        opened: chosen.iter().map(Option::is_some).collect(),
        chosen,
        composite: bytes
            .chunks_exact(4)
            .map(|word| f32::from_le_bytes(word.try_into().expect("4 bytes")))
            .collect(),
    })
}

/// Per pixel, the `(lo, hi, ilo, ihi)` of a folded `range` buffer.
#[cfg(feature = "gpu-tests")]
fn read_range(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    range: &wgpu::Buffer,
    pixels: u32,
) -> Result<Vec<(f32, f32, u32, u32)>, crate::device::GpuError> {
    let bytes = download_buffer(device, queue, range, u64::from(pixels) * RANGE_BYTES)?;
    let word = |entry: &[u8]| -> [u8; 4] { entry.try_into().expect("4 bytes") };
    Ok(bytes
        .chunks_exact(RANGE_BYTES as usize)
        .map(|e| {
            (
                f32::from_le_bytes(word(&e[0..4])),
                f32::from_le_bytes(word(&e[4..8])),
                u32::from_le_bytes(word(&e[8..12])),
                u32::from_le_bytes(word(&e[12..16])),
            )
        })
        .collect())
}

/// The planes and folded range of [`run_fold_u16`].
#[cfg(feature = "gpu-tests")]
pub struct FoldedU16 {
    /// Per frame, the `f32` plane the first pass produced.
    pub planes: Vec<Vec<f32>>,
    /// Per pixel, the folded `(lo, hi, ilo, ihi)`, as in [`Stages::range`].
    pub range: Vec<(f32, f32, u32, u32)>,
}

/// Folds `u16` `frames` (each `width * height * spp` samples, `coverage[i]` the
/// optional coverage of frame `i`) and reads back each frame's plane and the
/// range: through [`fold_u16`] when `fused`, else through `plane_from_packed`
/// and [`fold`].
#[cfg(feature = "gpu-tests")]
pub fn run_fold_u16(
    shared: &crate::device::SharedDevice,
    pipelines: &FusionPipelines,
    frames: &[Vec<u16>],
    coverage: &[Option<Vec<bool>>],
    (width, height): (u32, u32),
    spp: u32,
    fused: bool,
) -> Result<FoldedU16, AlgorithmError> {
    use super::plane_from_packed;
    use crate::transfer::upload_samples;

    let (device, queue) = (shared.device(), shared.queue());
    let pixels = width * height;
    let failed = |source: crate::device::GpuError| AlgorithmError::Failed {
        algorithm: "range-projection".to_string(),
        detail: source.to_string(),
    };
    let mut batch = TileBatch::new(device, queue);
    let range = new_range(&batch, pixels);
    let mut planes = Vec::with_capacity(frames.len());
    for (f, samples) in frames.iter().enumerate() {
        let covered = coverage.get(f).and_then(|c| c.as_deref());
        let packed = upload_samples(device, queue, samples, "focusforge-gpu-test-frame");
        let plane = if fused {
            fold_u16(
                &mut batch, pipelines, &range, &packed, width, height, covered, f as u32, spp,
            )
        } else {
            let plane = plane_from_packed(&mut batch, pipelines, &packed, width, height, spp);
            fold(&mut batch, pipelines, &range, &plane, covered, f as u32);
            plane
        };
        batch.submit();
        let bytes = download_buffer(device, queue, &plane.buffer, u64::from(pixels * spp) * 4)
            .map_err(failed)?;
        planes.push(
            bytes
                .chunks_exact(4)
                .map(|word| f32::from_le_bytes(word.try_into().expect("4 bytes")))
                .collect(),
        );
    }
    let range = read_range(device, queue, &range, pixels).map_err(failed)?;
    Ok(FoldedU16 { planes, range })
}
