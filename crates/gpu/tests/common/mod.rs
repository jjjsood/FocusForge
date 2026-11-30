// SPDX-License-Identifier: GPL-3.0-or-later

//! Path and parity helpers shared by this crate's integration tests, resolving
//! upward from `CARGO_MANIFEST_DIR` -- never a bare relative string, since a
//! test binary's own cwd is not the workspace root.

use std::path::{Path, PathBuf};

use focusforge_core::algorithm::{AlgorithmError, TileOutput, TileReader};
use focusforge_core::align::Transform;
use focusforge_core::fuse::laplacian::{score_plane, score_radius};
use focusforge_core::fuse::pyramid;
use focusforge_core::gpu::TileBackend;
use focusforge_core::io::TiffStack;
use focusforge_core::tile::{HostBudget, Rect, Sample, SampleFormat, TileSchedulerOptions};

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
        .read_tile_into(frame, rect, &mut all)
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
    fn read_tile_into(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [u16],
    ) -> Result<(), AlgorithmError> {
        TileReader::read_tile_into(&self.stack, frame, rect, out)
    }

    fn sample_format(&self) -> SampleFormat {
        SampleFormat::F32
    }

    fn read_tile_f32_into(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        let mut scratch = vec![0u16; out.len()];
        TileReader::read_tile_into(&self.stack, frame, rect, &mut scratch)?;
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

/// Whole frames held in memory, each `width` pixels wide at `spp` samples.
pub struct InMemoryFrames {
    pub frames: Vec<Vec<u16>>,
    pub width: u32,
    pub spp: u32,
}

impl InMemoryFrames {
    /// One `width x height` frame per entry of `sources`, each repeating that
    /// `mantis-512` frame across the canvas.
    pub fn repeating_mantis(sources: &[usize], width: u32, height: u32) -> Self {
        let stack = open_stack();
        let spp = stack.header(0).samples_per_pixel;
        let source_rect = Rect {
            x: 0,
            y: 0,
            width: 512,
            height: 512,
        };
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
        InMemoryFrames { frames, width, spp }
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// `(width, height)` of every frame.
    pub fn dimensions(&self) -> (u32, u32) {
        let row = (self.width * self.spp) as usize;
        (self.width, (self.frames[0].len() / row) as u32)
    }
}

impl TileReader for InMemoryFrames {
    fn read_tile_into(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [u16],
    ) -> Result<(), AlgorithmError> {
        let row_len = (rect.width * self.spp) as usize;
        for row in 0..rect.height {
            let from = (((rect.y + row) * self.width + rect.x) * self.spp) as usize;
            let to = row as usize * row_len;
            out[to..to + row_len].copy_from_slice(&self.frames[frame][from..from + row_len]);
        }
        Ok(())
    }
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
        backend.max_tile_size(spp),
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
                    options.levels,
                    &warped,
                    SampleFormat::U16,
                )
                .is_none()
        },
    )
}
