// SPDX-License-Identifier: GPL-3.0-only

//! Path and parity helpers shared by this crate's integration tests, resolving
//! upward from `CARGO_MANIFEST_DIR` -- never a bare relative string, since a
//! test binary's own cwd is not the workspace root.

use std::path::{Path, PathBuf};

use focusforge_core::algorithm::{
    AlgorithmError, ReadBuf, ReadReq, StackAlgorithm, TileCtx, TileOutput, TileReader,
};
use focusforge_core::align::Transform;
use focusforge_core::align::TransformSlots;
use focusforge_core::fuse::laplacian::{score_plane, score_radius};
use focusforge_core::fuse::pyramid::{self, Plane};
use focusforge_core::fuse::range_projection::{
    LumaRange, RANGE_FEATHER, RANGE_VIOLATION_THRESHOLD, choose,
};
use focusforge_core::fuse::{BackendFusionConsumer, FusionConsumer, FusionGeometry};
use focusforge_core::gpu::{FuseMethod, TileBackend};
use focusforge_core::io::TiffStack;
use focusforge_core::params::{ParamValues, StackContext};
use focusforge_core::test_algorithms::MemStack;
use focusforge_core::tile::{
    HostBudget, Rect, Sample, SampleFormat, Tile, TileScheduler, TileSchedulerOptions,
};
use focusforge_gpu::device::shared_device_or_skip;
use focusforge_gpu::fuse::FusionPipelines;
use focusforge_gpu::fuse::range_projection::run_stages;
use focusforge_gpu::warp::{WarpPipelines, warp_tile_f32_gpu};

/// A `laplacian` tile at `levels` with range projection off.
pub fn levels_only(levels: u32) -> FuseMethod {
    FuseMethod::Laplacian {
        levels,
        range_projection: None,
    }
}

/// `crates/gpu/../..` -- the workspace root.
pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

/// `crates/gpu/../../fixtures` -- the workspace's committed fixture trees.
pub fn fixtures_dir() -> PathBuf {
    workspace_root().join("fixtures")
}

/// `fixtures/mantis-512`, the crop this crate's parity tests read frames
/// from through the real `TiffStack` reader.
pub fn mantis_512_dir() -> PathBuf {
    fixtures_dir().join("mantis-512")
}

/// The `mantis-512` fixture opened through the real `TiffStack` reader.
pub fn open_stack() -> TiffStack {
    TiffStack::open(mantis_512_dir()).expect("open mantis-512 fixture")
}

/// `rect`'s samples of `frame`, at `spp` samples a pixel: the fixture's own,
/// or its first channel alone.
pub fn frame_samples(
    stack: &impl TileReader,
    frame: usize,
    rect: Rect,
    spp: usize,
    native: usize,
) -> Vec<u16> {
    let mut all = vec![0u16; rect.width as usize * rect.height as usize * native];
    stack
        .read(ReadReq::plain(frame, rect), ReadBuf::U16(&mut all))
        .expect("read fixture tile");
    if spp == native {
        all
    } else {
        all.chunks_exact(native)
            .flat_map(|px| px[..spp].to_vec())
            .collect()
    }
}

/// Worst absolute delta between two equal-length sample buffers, plus the
/// sample index it occurred at.
pub fn worst_delta<T: Copy + Into<i32>>(gpu: &[T], cpu: &[T]) -> (i32, usize) {
    let mut worst = 0i32;
    let mut worst_index = 0usize;
    for (i, (&g, &c)) in gpu.iter().zip(cpu.iter()).enumerate() {
        let delta = (g.into() - c.into()).abs();
        if delta > worst {
            worst = delta;
            worst_index = i;
        }
    }
    (worst, worst_index)
}

/// Every frame but frame 0 gets the same mild non-identity similarity (~0.5%
/// scale, ~0.43 degree rotation, sub-pixel translation), so the warp stage
/// sits inside a compared pipeline without stacking near-ties and warp noise
/// across too wide an interaction space.
pub fn non_identity_transforms(frame_count: usize) -> Vec<Transform> {
    let t = Transform::similarity(1.005, 0.0075, 0.4, -0.25);
    (0..frame_count)
        .map(|i| if i == 0 { Transform::identity() } else { t })
        .collect()
}

/// A smooth scene on the 16-bit scale: gradients of a few thousand levels per
/// pixel at most, so a sub-hundredth-pixel position error stays well under a
/// level.
pub fn texture(x: f64, y: f64, phase: f64) -> f32 {
    (30_000.0
        + 12_000.0 * (0.093 * x + 0.071 * y + phase).sin()
        + 8_000.0 * (0.047 * x - 0.113 * y + 2.0 * phase).cos()) as f32
}

/// Worst `|gpu - cpu|` over two ECC sample readbacks. Panics when one side has
/// a sample the other lacks: both must agree on which taps leave the window.
pub fn worst_ecc_sample_delta(gpu: &[Option<f32>], cpu: &[Option<f32>]) -> f32 {
    assert_eq!(gpu.len(), cpu.len());
    let mut worst = 0.0f32;
    for (i, (g, c)) in gpu.iter().zip(cpu).enumerate() {
        match (g, c) {
            (Some(g), Some(c)) => worst = worst.max((g - c).abs()),
            (None, None) => {}
            _ => panic!("sample {i}: gpu {g:?} against cpu {c:?}"),
        }
    }
    worst
}

/// The `mantis-512` fixture served as `f32` on the 16-bit scale with `offset`
/// added to every sample, so values reach above 65535 (positive `offset`) or
/// below 0 (negative) with the fixture's own gradients.
pub struct MantisF32 {
    pub stack: TiffStack,
    pub offset: f32,
}

impl MantisF32 {
    pub fn open(offset: f32) -> Self {
        Self {
            stack: open_stack(),
            offset,
        }
    }
}

impl TileReader for MantisF32 {
    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        self.stack
            .read(ReadReq::plain(frame, rect), ReadBuf::U16(out))
            .map(drop)
    }

    fn sample_format(&self) -> SampleFormat {
        SampleFormat::F32
    }

    fn read_plain_f32(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        let mut scratch = vec![0u16; out.len()];
        self.stack
            .read(ReadReq::plain(frame, rect), ReadBuf::U16(&mut scratch))?;
        for (o, &s) in out.iter_mut().zip(&scratch) {
            *o = f32::from(s) + self.offset;
        }
        Ok(())
    }
}

/// `128 * f32::EPSILON`: the near-tie bound -- the separable score is 68
/// `f32` adds per pixel at `radius = 8`, so two independently accumulated
/// pipelines can differ by at most ~68 ulps of the score, rounded up to a
/// power of two.
pub const NEAR_TIE_REL: f32 = 128.0 * f32::EPSILON;

/// The unmasked parity contract: the Z-Map equals the CPU's except at proven
/// near-ties between the two best frames, and every sample outside those
/// pixels is within 1 LSB of the 16-bit scale.
pub fn assert_matches_cpu_outside_near_ties<S: Sample, O: Sample>(
    label: &str,
    cpu: &TileOutput<O>,
    gpu: &TileOutput<O>,
    frames: &[&[S]],
    rect: Rect,
    spp: u32,
    levels: u32,
) {
    // Each frame's level-0 score plane, built once for every differing pixel.
    let radius = score_radius(levels, 0);
    let scores: Vec<Vec<f32>> = frames
        .iter()
        .map(|samples| {
            let pyr = pyramid::build(samples, rect.width, rect.height, spp, levels).expect("build");
            score_plane(&pyr.levels()[0], radius)
        })
        .collect();
    let mut near_ties = std::collections::HashSet::new();
    for (pixel, (&c, &g)) in cpu.zmap.iter().zip(&gpu.zmap).enumerate() {
        if c == g {
            continue;
        }
        let mut at: Vec<f32> = scores.iter().map(|plane| plane[pixel]).collect();
        at.sort_by(|a, b| b.partial_cmp(a).expect("scores are always finite"));
        assert!(
            at[0] - at[1] <= NEAR_TIE_REL * at[0],
            "pixel {pixel} differs (gpu={g}, cpu={c}) but is not a proven near-tie: {at:?}"
        );
        near_ties.insert(pixel);
    }
    println!(
        "{label} z-map parity: {} differing index(es), all proven near-ties",
        near_ties.len()
    );

    // A near-tie picks another source, so its own samples may differ by more
    // than a rounding step; every other sample stays within 1 LSB.
    let worst = cpu
        .tile
        .samples
        .chunks_exact(spp as usize)
        .zip(gpu.tile.samples.chunks_exact(spp as usize))
        .enumerate()
        .filter(|(pixel, _)| !near_ties.contains(pixel))
        .flat_map(|(_, (cpu, gpu))| cpu.iter().zip(gpu))
        .map(|(&c, &g)| (c.widen() - g.widen()).abs())
        .max_by(f32::total_cmp)
        .expect("a non-empty composite");
    println!("{label} composite parity: worst |delta|={worst} outside near-tie pixels");
    assert!(
        worst <= 1.0,
        "composite parity exceeded 1 LSB: worst={worst}"
    );
}

/// One `width x height` frame per entry of `sources`, each repeating that
/// `mantis-512` frame across the canvas.
pub fn repeating_mantis(sources: &[usize], width: u32, height: u32) -> MemStack<u16> {
    let stack = open_stack();
    let spp = stack.header(0).samples_per_pixel;
    let source_rect = Rect::new(0, 0, 512, 512);
    let frames = sources
        .iter()
        .map(|&frame| {
            let source = frame_samples(&stack, frame, source_rect, spp as usize, spp as usize);
            let mut samples = Vec::with_capacity((width * height * spp) as usize);
            for y in 0..height {
                for x in 0..width {
                    let at = (((y % 512) * 512 + x % 512) * spp) as usize;
                    samples.extend_from_slice(&source[at..at + spp as usize]);
                }
            }
            samples
        })
        .collect();
    MemStack::new(width, height, spp, frames)
}

/// The size a run over `reader`'s `frame`-sized frames derives for the
/// Laplacian at `options`' depth against `backend`: two threads and a
/// generous host budget, so it exceeds the default on a many-core host too,
/// and the device checked at the warped cost.
pub fn derived_tile_size(
    options: &TileSchedulerOptions,
    reader: &dyn TileReader,
    frame: (u32, u32),
    spp: u32,
    backend: &dyn TileBackend,
) -> u32 {
    let mut options = options.clone();
    options.budget = HostBudget::explicit(20 << 30);
    let warped = [Transform::translation(1.0, 0.0)];
    options.derived_tile_size(
        frame,
        2,
        backend.max_tile_size(spp, levels_only(options.levels)),
        |size| {
            let mut at = options.clone();
            at.tile_size = size;
            at.tile_bytes(reader, frame, spp)
        },
        |size| {
            backend
                .tile_budget_shortfall(
                    size.min(frame.0),
                    size.min(frame.1),
                    spp,
                    levels_only(options.levels),
                    &warped,
                    SampleFormat::U16,
                )
                .is_none()
        },
    )
}

/// One frame's level-0 score plane and the pixels the frame is eligible at.
pub type FrameScores<T = f32> = (Vec<T>, Vec<bool>);

/// Every frame of `ctx`: `score` over its level-0 detail plane, and
/// `eligible` over its coverage mask (every pixel when it has none).
pub fn frame_scores<S: Sample, T>(
    ctx: &TileCtx<'_>,
    rect: Rect,
    spp: u32,
    score: impl Fn(&Plane) -> Vec<T>,
    eligible: impl Fn(&[bool]) -> Vec<bool>,
) -> Vec<FrameScores<T>> {
    let pixels = rect.width as usize * rect.height as usize;
    let mut frames = Vec::new();
    ctx.for_each_frame_as::<S>(|_, samples, covered| {
        let pyr = pyramid::build(samples, rect.width, rect.height, spp, 1).expect("build");
        let eligible = covered.map_or_else(|| vec![true; pixels], &eligible);
        frames.push((score(&pyr.levels()[0]), eligible));
        Ok(())
    })
    .expect("read frames");
    frames
}

/// `u16` frame tiles of `reader` as the device warps them by `transforms`
/// (identity frames are read as they are), with the coverage of the frames
/// the warp leaves uncovered pixels in.
pub fn device_warped_frames(
    backend: &dyn TileBackend,
    reader: &dyn TileReader,
    frame: (u32, u32),
    transforms: &[Transform],
    spp: u32,
    rect: Rect,
) -> (Vec<Tile>, Vec<Option<Vec<bool>>>) {
    let mut tiles = Vec::new();
    let mut coverage = Vec::new();
    for (index, transform) in transforms.iter().enumerate() {
        if *transform == Transform::identity() {
            let mut samples = vec![0u16; rect.width as usize * rect.height as usize * spp as usize];
            reader
                .read(ReadReq::plain(index, rect), ReadBuf::U16(&mut samples))
                .expect("read frame");
            tiles.push(Tile {
                rect,
                samples_per_pixel: spp,
                samples,
            });
            coverage.push(None);
        } else {
            let warped = backend
                .warp_tile(reader, index, frame, spp, rect, transform)
                .expect("device warp");
            coverage.push(warped.covered.contains(&false).then_some(warped.covered));
            tiles.push(warped.tile);
        }
    }
    (tiles, coverage)
}

/// An output format both twins can produce.
pub trait Output: Sample {
    fn cpu(
        algorithm: &dyn StackAlgorithm,
        ctx: &TileCtx<'_>,
        cfg: &ParamValues,
    ) -> TileOutput<Self>;

    #[allow(clippy::too_many_arguments)]
    fn gpu(
        backend: &dyn TileBackend,
        reader: &dyn TileReader,
        frame: (u32, u32),
        transforms: &[Transform],
        rect: Rect,
        spp: u32,
        method: FuseMethod,
    ) -> Result<TileOutput<Self>, AlgorithmError>;
}

impl Output for u16 {
    fn cpu(
        algorithm: &dyn StackAlgorithm,
        ctx: &TileCtx<'_>,
        cfg: &ParamValues,
    ) -> TileOutput<Self> {
        algorithm.fuse(ctx, cfg).expect("cpu fuse")
    }

    fn gpu(
        backend: &dyn TileBackend,
        reader: &dyn TileReader,
        frame: (u32, u32),
        transforms: &[Transform],
        rect: Rect,
        spp: u32,
        method: FuseMethod,
    ) -> Result<TileOutput<Self>, AlgorithmError> {
        backend.warp_fuse_tile(
            reader,
            frame,
            &TransformSlots::from(transforms),
            rect,
            rect,
            spp,
            method,
        )
    }
}

impl Output for f32 {
    fn cpu(
        algorithm: &dyn StackAlgorithm,
        ctx: &TileCtx<'_>,
        cfg: &ParamValues,
    ) -> TileOutput<Self> {
        algorithm.fuse_f32(ctx, cfg).expect("cpu f32 fuse")
    }

    fn gpu(
        backend: &dyn TileBackend,
        reader: &dyn TileReader,
        frame: (u32, u32),
        transforms: &[Transform],
        rect: Rect,
        spp: u32,
        method: FuseMethod,
    ) -> Result<TileOutput<Self>, AlgorithmError> {
        backend.warp_fuse_tile_f32(
            reader,
            frame,
            &TransformSlots::from(transforms),
            rect,
            rect,
            spp,
            method,
        )
    }
}

pub fn identity(frames: usize) -> Vec<Transform> {
    vec![Transform::identity(); frames]
}

/// A run of `algorithm` over `reader` into a float TIFF through the
/// scheduler, on the host or through `backend` fusing `method`; returns the
/// file's bytes and the consumer's counts (`fallback_tiles`, `device_tiles`).
pub fn fuse_f32_through_scheduler(
    algorithm: &'static dyn StackAlgorithm,
    values: ParamValues,
    method: FuseMethod,
    reader: &MemStack<f32>,
    label: &str,
    backend: Option<&dyn TileBackend>,
) -> (Vec<u8>, usize, usize) {
    let frame_count = reader.frames.len();
    let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let mut options = TileSchedulerOptions::new(tmp.join(format!("{}_{label}", algorithm.id())));
    options.apply_support(algorithm.tile_support(&values));
    options.tile_size = 80;
    let path = tmp.join(format!("{}_{label}.tif", algorithm.id()));
    let sink = FusionConsumer::create_as(
        algorithm,
        values,
        &path,
        None,
        FusionGeometry {
            width: reader.width,
            height: reader.height,
            samples_per_pixel: 1,
            frame_count: frame_count as u32,
            crop: None,
            description: None,
        },
        SampleFormat::F32,
    )
    .expect("create the composite");
    let scheduler = TileScheduler::new(
        reader,
        StackContext::new(frame_count, reader.width, reader.height, 1),
        1,
        &options,
    )
    .expect("scheduler");
    let counts = match backend {
        None => {
            scheduler.run(&sink).expect("host run");
            (0, 0)
        }
        Some(backend) => {
            let slots = TransformSlots::from(identity(frame_count));
            let consumer = BackendFusionConsumer::new(
                backend,
                reader,
                (reader.width, reader.height),
                &slots,
                1,
                method,
                &sink,
            );
            scheduler.run(&consumer).expect("device run");
            (consumer.fallback_tiles(), consumer.device_tiles())
        }
    };
    sink.finish().expect("finish");
    (
        std::fs::read(&path).expect("read the composite"),
        counts.0,
        counts.1,
    )
}

/// Frame 0 stays put, the others take a similarity that leaves pixels at the
/// frame corner uncovered.
pub fn warped(frames: usize) -> Vec<Transform> {
    (0..frames)
        .map(|f| match f {
            0 => Transform::identity(),
            f if f % 2 == 1 => Transform::similarity(1.0, 0.02, -6.0, -4.0),
            _ => Transform::similarity(1.005, 0.0075, 0.4, -0.25),
        })
        .collect()
}

pub fn noise(x: u32, y: u32, c: u32, f: u32) -> u32 {
    let mut v = x.wrapping_mul(0x9E37_79B1)
        ^ y.wrapping_mul(0x85EB_CA77)
        ^ c.wrapping_mul(0xC2B2_AE3D)
        ^ f.wrapping_mul(0x27D4_EB2F);
    v ^= v >> 15;
    v = v.wrapping_mul(0x2C1B_3C6D);
    v ^= v >> 12;
    v = v.wrapping_mul(0x297A_2D39);
    v ^ (v >> 15)
}

/// `frames` frames of `width x height` at `spp` samples, each pixel `0` or
/// `high` by a hash of its position, channel and frame.
pub fn binary_noise<S: Copy>(
    width: u32,
    height: u32,
    spp: u32,
    frames: u32,
    (low, high): (S, S),
) -> MemStack<S> {
    let frames = (0..frames)
        .map(|f| {
            let mut samples = Vec::new();
            for y in 0..height {
                for x in 0..width {
                    for c in 0..spp {
                        samples.push(if noise(x, y, c, f) & 1 == 1 {
                            high
                        } else {
                            low
                        });
                    }
                }
            }
            samples
        })
        .collect();
    MemStack::new(width, height, spp, frames)
}

pub const DISC_SIZE: usize = 80;
const DISC_RADIUS: i64 = 12;
const DISC_BLURS: [i64; 3] = [0, 5, 11];

/// Three frames of a disc at the centre of an 80 x 80 image, sharp in frame 0
/// and box-blurred by 5 and 11 px in the others, built with integer
/// arithmetic only: a horizontal then a vertical edge-clamped box pass, each
/// divided by the window size and floored. `checksum` is the FNV-1a of the
/// frames' samples as little-endian bytes, which the call asserts.
pub fn disc_stack(disc: [i64; 3], ground: [i64; 3], checksum: u64) -> MemStack<u16> {
    let n = DISC_SIZE as i64;
    let centre = n / 2;
    let blur = |plane: &[i64], radius: i64, horizontal: bool| -> Vec<i64> {
        (0..n * n)
            .map(|p| {
                let (x, y) = (p % n, p / n);
                let sum: i64 = (-radius..=radius)
                    .map(|d| {
                        let (sx, sy) = if horizontal { (x + d, y) } else { (x, y + d) };
                        plane[(sy.clamp(0, n - 1) * n + sx.clamp(0, n - 1)) as usize]
                    })
                    .sum();
                sum / (2 * radius + 1)
            })
            .collect()
    };
    let sharp: Vec<Vec<i64>> = (0..3)
        .map(|c| {
            (0..n * n)
                .map(|p| {
                    let (dx, dy) = (p % n - centre, p / n - centre);
                    if dx * dx + dy * dy <= DISC_RADIUS * DISC_RADIUS {
                        disc[c]
                    } else {
                        ground[c]
                    }
                })
                .collect()
        })
        .collect();
    let frames: Vec<Vec<u16>> = DISC_BLURS
        .iter()
        .map(|&radius| {
            let planes: Vec<Vec<i64>> = sharp
                .iter()
                .map(|plane| blur(&blur(plane, radius, true), radius, false))
                .collect();
            (0..DISC_SIZE * DISC_SIZE)
                .flat_map(|p| [planes[0][p], planes[1][p], planes[2][p]])
                .map(|v| v as u16)
                .collect()
        })
        .collect();
    assert_eq!(frames_hash(&frames), checksum, "the disc frames changed");
    MemStack::new(DISC_SIZE as u32, DISC_SIZE as u32, 3, frames)
}

/// FNV-1a of the frames' samples as little-endian bytes.
fn frames_hash(frames: &[Vec<u16>]) -> u64 {
    frames
        .iter()
        .flatten()
        .flat_map(|v| v.to_le_bytes())
        .fold(0xcbf2_9ce4_8422_2325u64, |h, byte| {
            (h ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// The 3-sample `rgb` disc stack in a channel layout of `spp` samples: grey is
/// the Rec.601 luma of each pixel narrowed to `u16`, grey with alpha adds an
/// opaque alpha sample, and RGBA keeps the colour and adds it. `checksum` is
/// the frames' FNV-1a, which the call asserts.
pub fn layout_stack(rgb: &MemStack<u16>, spp: u32, checksum: u64) -> MemStack<u16> {
    const OPAQUE: u16 = 65535;
    let frames: Vec<Vec<u16>> = rgb
        .frames
        .iter()
        .map(|frame| {
            frame
                .chunks_exact(3)
                .flat_map(|px| {
                    let [r, g, b] = [px[0], px[1], px[2]].map(f32::from);
                    let luma = (r * 0.299 + g * 0.587 + b * 0.114).clamp(0.0, 65535.0);
                    let grey = (luma + 0.5) as u16;
                    match spp {
                        1 => vec![grey],
                        2 => vec![grey, OPAQUE],
                        _ => vec![px[0], px[1], px[2], OPAQUE],
                    }
                })
                .collect()
        })
        .collect();
    assert_eq!(frames_hash(&frames), checksum, "the layout frames changed");
    MemStack::new(rgb.width, rgb.height, spp, frames)
}

/// The two disc scenes, a bright disc on dark ground and the reverse: name,
/// disc colour, ground colour, frames checksum.
pub const DISC_SCENES: [(&str, [i64; 3], [i64; 3], u64); 2] = [
    (
        "bright disc on dark ground",
        [60000, 52000, 44000],
        [20000, 16000, 12000],
        0xcf9d_95b1_b303_4f3d,
    ),
    (
        "dark disc on bright ground",
        [6000, 5000, 4000],
        [56000, 52000, 48000],
        0xe346_3fe1_9b99_b218,
    ),
];

/// Range-projection parity of GPU against CPU `(on, off)` composites over the
/// frames of `ctx` (read as `S`). Pixels whose opened state or voted frame
/// differ (the exception set) lie within `2 * radius + 1` of a seed: a pixel
/// that is above `RANGE_VIOLATION_THRESHOLD` on one twin and not on the other,
/// or whose violated bound sits in another frame, off by at most 1 LSB of
/// luma; elsewhere every sample is within 1 LSB, or `2 + gap / 257`
/// where the feather blends partially.
pub fn assert_range_projection_parity<S: Sample, O: Sample>(
    label: &str,
    ctx: &TileCtx<'_>,
    radius: u32,
    cpu: (&TileOutput<O>, &TileOutput<O>),
    gpu: (&TileOutput<O>, &TileOutput<O>),
) {
    assert_parity_over::<S, O>(label, ctx, radius, cpu, gpu, None);
}

/// [`assert_range_projection_parity`] where the GPU's decisions come from
/// `gpu_range`, the range the GPU folded from its own warped frames, which
/// lie up to 1/64 from the CPU's: a violation within that of the threshold
/// can open on one twin only.
pub fn assert_range_projection_parity_on_gpu_range<S: Sample, O: Sample>(
    label: &str,
    ctx: &TileCtx<'_>,
    radius: u32,
    cpu: (&TileOutput<O>, &TileOutput<O>),
    gpu: (&TileOutput<O>, &TileOutput<O>),
    gpu_range: &LumaRange,
) {
    assert_parity_over::<S, O>(label, ctx, radius, cpu, gpu, Some(gpu_range));
}

/// The range the GPU folds from `reader`'s frames warped by `transforms` on
/// the device, read back through the kernels' accessor, for the GPU's
/// off-range-projection `composite`.
pub fn gpu_warped_f32_range(
    reader: &dyn TileReader,
    frame: (u32, u32),
    transforms: &[Transform],
    rect: Rect,
    composite: &[f32],
) -> LumaRange {
    let shared = shared_device_or_skip().expect("a GPU device for the warped frames");
    let pipelines = WarpPipelines::new();
    let (w, h) = (rect.width as usize, rect.height as usize);
    let spp = (composite.len() / (w * h)) as u32;
    let (mut frames, mut covers) = (Vec::new(), Vec::new());
    for (i, t) in transforms.iter().enumerate() {
        let (samples, covered) =
            warp_tile_f32_gpu(shared, &pipelines, reader, i, frame, spp, rect, t)
                .expect("warp a frame on the device");
        frames.push(samples);
        covers.push(Some(covered));
    }
    let stages = run_stages(
        shared,
        &FusionPipelines::new(),
        composite,
        &frames,
        &covers,
        (rect.width, rect.height),
        2,
        false,
    )
    .expect("fold on the device");
    let mut range = LumaRange::new(w * h);
    for (p, &(lo, hi, ilo, ihi)) in stages.range.iter().enumerate().filter(|(_, r)| r.2 != 0) {
        (range.lo[p], range.hi[p]) = (lo, hi);
        (range.ilo[p], range.ihi[p]) = ((ilo - 1) as u16, (ihi - 1) as u16);
    }
    range
}

fn assert_parity_over<S: Sample, O: Sample>(
    label: &str,
    ctx: &TileCtx<'_>,
    radius: u32,
    cpu: (&TileOutput<O>, &TileOutput<O>),
    gpu: (&TileOutput<O>, &TileOutput<O>),
    gpu_range: Option<&LumaRange>,
) {
    let rect = ctx.rect();
    let (w, h) = (rect.width as usize, rect.height as usize);
    let mut range = LumaRange::new(w * h);
    let mut frames: Vec<Vec<f32>> = Vec::new();
    let mut covers: Vec<Option<Vec<bool>>> = Vec::new();
    ctx.for_each_frame_as::<S>(|f, samples, covered| {
        range.fold(f, samples, covered);
        frames.push(samples.iter().map(|v| v.widen()).collect());
        covers.push(covered.map(<[bool]>::to_vec));
        Ok(())
    })
    .expect("fold the source range");
    let spp = cpu.1.tile.samples.len() / (w * h);
    let on_cpu = choose::<O>(&cpu.1.tile.samples, w, h, &range, radius);
    let on_gpu = choose::<O>(
        &gpu.1.tile.samples,
        w,
        h,
        gpu_range.unwrap_or(&range),
        radius,
    );
    let opened = on_cpu.opened.iter().filter(|&&o| o).count();
    assert!(opened > 0, "{label}: the CPU opened no pixel");

    let differs = |p: usize| {
        on_cpu.opened[p] != on_gpu.opened[p]
            || (on_cpu.opened[p] && on_cpu.chosen[p] != on_gpu.chosen[p])
    };
    let set: Vec<usize> = (0..w * h).filter(|&p| differs(p)).collect();
    let seeds: Vec<usize> = (0..w * h)
        .filter(|&p| {
            (on_cpu.violation[p] > RANGE_VIOLATION_THRESHOLD)
                != (on_gpu.violation[p] > RANGE_VIOLATION_THRESHOLD)
                || on_cpu.own[p] != on_gpu.own[p]
        })
        .collect();
    for &p in &seeds {
        let v = on_cpu.violation[p].max(on_gpu.violation[p]);
        assert!(v <= 1.0 + 1e-3, "{label}: seed {p} has violation {v}");
    }
    let reach = 2 * radius as usize + 1;
    for &p in &set {
        let (x, y) = (p % w, p / w);
        assert!(
            seeds
                .iter()
                .any(|&q| (q % w).abs_diff(x) <= reach && (q / w).abs_diff(y) <= reach),
            "{label}: pixel ({x}, {y}) differs without a seed within {reach} px"
        );
    }
    // A violation under the feather blends partially, so a 1 LSB difference
    // of the off composite moves the weight by `1 / 257` and the sample by
    // that fraction of its distance to the picked sample, besides the 1 LSB
    // itself and the rounding of both sides: the bound is `2 + gap / 257`,
    // where `gap` is the distance the CPU blends over. A saturated pixel
    // keeps 1 LSB plus the rounding.
    let in_set: std::collections::HashSet<usize> = set.iter().copied().collect();
    let (mut strict, mut excess) = (0.0f32, 0.0f32);
    let mut beyond_one_lsb = 0usize;
    for p in (0..w * h).filter(|p| !in_set.contains(p)) {
        let feathered =
            on_cpu.opened[p] && on_cpu.violation[p].max(on_gpu.violation[p]) < RANGE_FEATHER;
        let (own, voted) = (usize::from(on_cpu.own[p]), usize::from(on_cpu.chosen[p]));
        let source = if covers[voted].as_ref().is_none_or(|covered| covered[p]) {
            voted
        } else {
            own
        };
        for c in 0..spp {
            let i = p * spp + c;
            let delta = (cpu.0.tile.samples[i].widen() - gpu.0.tile.samples[i].widen()).abs();
            strict = strict.max(delta);
            beyond_one_lsb += usize::from(delta > 1.0);
            let allowed = if feathered {
                let gap = (frames[source][i] - cpu.1.tile.samples[i].widen()).abs();
                2.0 + gap / RANGE_FEATHER
            } else {
                1.0
            };
            excess = excess.max(delta - allowed);
        }
    }
    println!(
        "{label} r={radius}: opened {opened} of {} px, exception set {} px ({} seeds), worst \
         |delta| {strict} outside it, {beyond_one_lsb} samples beyond 1 LSB",
        w * h,
        set.len(),
        seeds.len()
    );
    assert!(
        excess <= 0.0,
        "{label}: a sample exceeds its bound by {excess} outside the set"
    );
}
