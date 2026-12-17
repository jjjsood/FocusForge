// SPDX-License-Identifier: GPL-3.0-only

//! Whole-tile parity between the device depth map
//! (`TileBackend::warp_fuse_tile{,_f32}` with `FuseMethod::DepthMap`) and its
//! CPU twin `DepthMap::fuse{,_f32}`, over the same reader and transforms: the
//! Z-Map equal except at proven near-ties of the smoothed score, every other
//! composite sample within 1 LSB of the 16-bit scale.

use std::collections::HashSet;
use std::path::PathBuf;

use focusforge_core::algorithm::{
    AlgorithmError, ReadBuf, ReadReq, Sharpness, StackAlgorithm, TileCtx, TileOutput, TileReader,
};
use focusforge_core::align::{Transform, TransformSlots, WarpingReader};
use focusforge_core::fuse::depth_map::{DepthMap, eligible_mask};
use focusforge_core::fuse::laplacian::score_plane;
use focusforge_core::fuse::{BackendFusionConsumer, FusionConsumer, FusionGeometry};
use focusforge_core::gpu::{FuseMethod, TileBackend};
use focusforge_core::io::TiffStack;
use focusforge_core::params::{ParamValue, ParamValues, StackContext};
use focusforge_core::test_algorithms::MemStack;
use focusforge_core::tile::{
    Rect, Sample, SampleFormat, TilePlan, TileScheduler, TileSchedulerOptions,
};
use focusforge_core::zmap::NO_SOURCE;
use focusforge_gpu::fuse::select;
use focusforge_gpu::harness::gpu_backend;

use crate::common::{
    FrameScores, NEAR_TIE_REL, Output, binary_noise, device_warped_frames, frame_scores,
    fuse_f32_through_scheduler, identity, non_identity_transforms, open_stack, repeating_mantis,
    warped, worst_delta,
};

fn cfg(score_radius: u32, smoothing_radius: u32) -> ParamValues {
    let mut cfg = ParamValues::new();
    cfg.insert(
        "score-radius".to_string(),
        ParamValue::Int(i64::from(score_radius)),
    );
    cfg.insert(
        "smoothing-radius".to_string(),
        ParamValue::Int(i64::from(smoothing_radius)),
    );
    cfg
}

fn method(score_radius: u32, smoothing_radius: u32) -> FuseMethod {
    FuseMethod::DepthMap {
        score_radius,
        smoothing_radius,
    }
}

/// The sum of `plane` over the clamp-to-edge `(2 * radius + 1)`-square window
/// of every pixel, in `f64`.
fn box_sum(plane: &[f32], width: u32, height: u32, radius: u32) -> Vec<f64> {
    let (w, h, r) = (width as i64, height as i64, radius as i64);
    let at =
        |x: i64, y: i64| f64::from(plane[(y.clamp(0, h - 1) * w + x.clamp(0, w - 1)) as usize]);
    let mut rows = vec![0f64; plane.len()];
    for y in 0..h {
        for x in 0..w {
            rows[(y * w + x) as usize] = (-r..=r).map(|d| at(x + d, y)).sum();
        }
    }
    let row = |x: i64, y: i64| rows[(y.clamp(0, h - 1) * w + x) as usize];
    (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .map(|(x, y)| (-r..=r).map(|d| row(x, y + d)).sum())
        .collect()
}

/// One tile of `reader` warped by `transforms`, fused by both twins.
/// `device_warped` hands the CPU twin the frames the device warped, so a
/// sub-LSB difference between the two warps cannot move a score; without it
/// the CPU warps itself, which is exact for identity and whole-pixel shifts.
struct Case<'a> {
    label: String,
    reader: &'a dyn TileReader,
    frame: (u32, u32),
    transforms: Vec<Transform>,
    device_warped: bool,
    rect: Rect,
    spp: u32,
    score_radius: u32,
    smoothing_radius: u32,
}

impl Case<'_> {
    /// Runs both twins and holds the device to the parity contract; returns
    /// the CPU and device outputs and how many (frame, pixel) pairs the
    /// coverage masks exclude.
    fn run<O: Output>(&self) -> (TileOutput<O>, TileOutput<O>, usize) {
        let backend = gpu_backend().expect("gpu backend");
        let (warping, tiles, coverage);
        let ctx = if self.device_warped {
            (tiles, coverage) = device_warped_frames(
                backend,
                self.reader,
                self.frame,
                &self.transforms,
                self.spp,
                self.rect,
            );
            TileCtx::new(self.rect, &tiles).with_coverage(&coverage)
        } else {
            warping =
                WarpingReader::new(self.reader, self.frame, self.spp, self.transforms.clone());
            TileCtx::on_demand(self.rect, self.transforms.len(), self.spp, &warping)
        };
        let cpu = O::cpu(
            &DepthMap,
            &ctx,
            &cfg(self.score_radius, self.smoothing_radius),
        );
        let gpu = O::gpu(
            backend,
            self.reader,
            self.frame,
            &self.transforms,
            self.rect,
            self.spp,
            method(self.score_radius, self.smoothing_radius),
        )
        .unwrap_or_else(|err| panic!("{}: device fuse: {err}", self.label));
        let frames = if self.device_warped || self.reader.sample_format() == SampleFormat::U16 {
            self.scores::<u16>(&ctx)
        } else {
            self.scores::<f32>(&ctx)
        };
        self.assert_parity(&cpu, &gpu, &frames);
        let excluded = frames
            .iter()
            .map(|(_, eligible)| eligible.iter().filter(|&&ok| !ok).count())
            .sum();
        (cpu, gpu, excluded)
    }

    /// Each frame's smoothed score and eligibility. The smoothing sums in
    /// `f64`, so two frames whose CPU scores round to one `f32` still differ
    /// here, and only a pair of identical windows is an exact tie.
    fn scores<S: Sample>(&self, ctx: &TileCtx<'_>) -> Vec<FrameScores<f64>> {
        let (width, height) = (self.rect.width, self.rect.height);
        frame_scores::<S, _>(
            ctx,
            self.rect,
            self.spp,
            |level| {
                let raw = score_plane(level, self.score_radius);
                box_sum(&raw, width, height, self.smoothing_radius)
            },
            |covered| {
                eligible_mask(
                    covered,
                    width,
                    height,
                    self.score_radius,
                    self.smoothing_radius,
                )
            },
        )
    }

    /// The most two smoothed scores of one pixel can differ by for want of a
    /// common quantisation: the raw window carries half a unit of the
    /// kernel's `2^-bits` and of the CPU's `2^-21` per sample of its
    /// `(2 * score_radius + 1)^2 * spp` samples, the smoothing window sums
    /// `(2 * smoothing_radius + 1)^2` of those and adds its own `2^-21` each.
    fn score_tolerance(&self) -> f64 {
        let bits = select::score_fraction_bits(self.spp, self.score_radius);
        let side = f64::from(2 * self.score_radius + 1);
        let raw =
            side * side * f64::from(self.spp) * (2f64.powi(-(bits as i32) - 1) + 2f64.powi(-21));
        let smoothing_side = f64::from(2 * self.smoothing_radius + 1);
        let window = smoothing_side * smoothing_side;
        2.0 * window * (raw + 2f64.powi(-21))
    }

    fn assert_parity<O: Output>(
        &self,
        cpu: &TileOutput<O>,
        gpu: &TileOutput<O>,
        frames: &[FrameScores<f64>],
    ) {
        let label = &self.label;
        assert!(
            matches!(cpu.sharpness, Some(Sharpness::Score(_)))
                && matches!(gpu.sharpness, Some(Sharpness::Score(_))),
            "{label}: both twins report scores"
        );
        let tolerance = self.score_tolerance();
        let mut exempt = HashSet::new();
        for (pixel, (&c, &g)) in cpu.zmap.iter().zip(&gpu.zmap).enumerate() {
            if c == g {
                continue;
            }
            // Identical windows give bit-equal device scores, so an exact tie
            // is never a near-tie: the lowest frame index must win.
            let score_of = |frame: u16| {
                frames
                    .get(usize::from(frame))
                    .filter(|(_, eligible)| eligible[pixel])
                    .map(|(scores, _)| scores[pixel])
            };
            let near_tie = matches!(
                (score_of(c), score_of(g)),
                (Some(a), Some(b))
                    if a != b && (a - b).abs() <= f64::from(NEAR_TIE_REL) * a.max(b) + tolerance
            );
            assert!(
                near_tie,
                "{label}: pixel {pixel} differs (gpu={g}, cpu={c}) but is not a proven \
                 near-tie: {:?}",
                (score_of(c), score_of(g))
            );
            exempt.insert(pixel);
        }

        // The winning smoothed score agrees to the two quantisations and the
        // `f32` sums.
        let (cpu_score, gpu_score) = (
            cpu.sharpness.as_ref().expect("scores"),
            gpu.sharpness.as_ref().expect("scores"),
        );
        for pixel in (0..cpu.zmap.len()).filter(|pixel| !exempt.contains(pixel)) {
            let (c, g) = (cpu_score.score(pixel), gpu_score.score(pixel));
            if c.is_finite() {
                assert!(
                    (c - g).abs() <= f64::from(NEAR_TIE_REL) * c + tolerance,
                    "{label}: pixel {pixel} winning score gpu={g} cpu={c}"
                );
            } else {
                assert_eq!(c, g, "{label}: pixel {pixel} has no eligible frame");
            }
        }

        let spp = self.spp as usize;
        let worst = cpu
            .tile
            .samples
            .chunks_exact(spp)
            .zip(gpu.tile.samples.chunks_exact(spp))
            .enumerate()
            .filter(|(pixel, _)| !exempt.contains(pixel))
            .flat_map(|(_, (cpu, gpu))| cpu.iter().zip(gpu))
            .map(|(c, g)| (c.widen() - g.widen()).abs())
            .max_by(f32::total_cmp)
            .expect("a non-empty composite");
        println!(
            "{label}: worst composite |delta|={worst}, {} z-map index(es) at near-ties",
            exempt.len()
        );
        assert!(
            worst <= 1.0,
            "{label}: composite parity exceeded 1 LSB: worst={worst}"
        );
    }
}

/// A `256 x 240` crop of the fixture's six frames at `spp` samples, as `u16`
/// or as `f32` on the 16-bit scale shifted below zero.
fn crop_frames(spp: u32) -> (MemStack<u16>, MemStack<f32>) {
    let full = repeating_mantis(&[0, 2, 4, 5, 1, 3], 256, 240);
    let frames: Vec<Vec<u16>> = full
        .frames
        .iter()
        .map(|samples| {
            samples
                .chunks_exact(full.spp as usize)
                .flat_map(|pixel| pixel[..spp as usize].to_vec())
                .collect()
        })
        .collect();
    let floats = frames
        .iter()
        .map(|samples| samples.iter().map(|&s| f32::from(s) - 30_000.0).collect())
        .collect();
    (
        MemStack::new(256, 240, spp, frames),
        MemStack::new(256, 240, spp, floats),
    )
}

#[test]
fn depth_map_matches_cpu_over_the_parameter_grid() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let (frame, frames) = ((256u32, 240u32), 6usize);
    // The `u16` stack takes a similarity warp the device performs; the `f32`
    // stack a whole-pixel shift, which both warps compute exactly.
    let shifted: Vec<Transform> = (0..frames)
        .map(|f| match f {
            0 => Transform::identity(),
            f if f % 2 == 1 => Transform::translation(-3.0, -2.0),
            _ => Transform::translation(2.0, 3.0),
        })
        .collect();
    for spp in [1u32, 3] {
        let (u16_stack, f32_stack) = crop_frames(spp);
        let readers: [(&dyn TileReader, &str, Vec<Transform>, bool); 2] = [
            (&u16_stack, "u16", warped(frames), true),
            (&f32_stack, "f32", shifted.clone(), false),
        ];
        for (score_radius, smoothing_radius) in [(0u32, 0u32), (4, 8), (16, 16), (0, 16)] {
            for (reader, source, edge, device_warped) in &readers {
                let places = [
                    (
                        identity(frames),
                        false,
                        Rect::new(40, 30, 160, 128),
                        "interior",
                    ),
                    (
                        edge.clone(),
                        *device_warped,
                        Rect::new(0, 0, 200, 168),
                        "edge, warped",
                    ),
                ];
                for (transforms, device_warped, rect, place) in places {
                    let case = Case {
                        label: format!(
                            "spp {spp} radii ({score_radius}, {smoothing_radius}) {source} source {place}"
                        ),
                        reader: *reader,
                        frame,
                        transforms,
                        device_warped,
                        rect,
                        spp,
                        score_radius,
                        smoothing_radius,
                    };
                    let (_, _, excluded) = case.run::<u16>();
                    case.run::<f32>();
                    assert_eq!(
                        excluded > 0,
                        place == "edge, warped",
                        "{}: the masks exclude pixels only at the frame edge",
                        case.label
                    );
                }
            }
        }
    }
}

/// The widest square read rect the device accepts, one row short: several
/// folded dispatch rows per kernel, the largest buffers at the binding limit.
#[test]
fn depth_map_tile_at_the_device_limit_matches_cpu() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let backend = gpu_backend().expect("gpu backend");
    let method = FuseMethod::DepthMap {
        score_radius: 4,
        smoothing_radius: 8,
    };
    let side = backend.max_tile_size(3, method);
    let reader = repeating_mantis(&[0, 2], side, side - 1);
    let case = Case {
        label: "at-limit".to_string(),
        reader: &reader,
        frame: (side, side - 1),
        transforms: identity(2),
        device_warped: false,
        rect: Rect::new(0, 0, side, side - 1),
        spp: reader.spp,
        score_radius: 4,
        smoothing_radius: 8,
    };
    case.run::<u16>();
}

/// Bottom rows and left columns uncovered, a flat upper half and a textured
/// lower half: pixels with no eligible frame, with a few, and with every
/// score zero.
#[test]
fn depth_map_masked_matches_cpu() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let (width, height, frame_count) = (96u32, 80u32, 4usize);
    let frames = (0..frame_count)
        .map(|f| {
            let mut samples = Vec::new();
            for y in 0..height {
                for x in 0..width {
                    samples.push(if y < 40 {
                        2000 * (f as u16 + 1)
                    } else {
                        (crate::common::noise(x, y, 0, f as u32) & 0xFFFF) as u16
                    });
                }
            }
            samples
        })
        .collect();
    let reader = MemStack::new(width, height, 1, frames);
    let transforms: Vec<Transform> = (0..frame_count)
        .map(|f| Transform::translation(-(f as f64) - 2.0, f as f64 + 1.0))
        .collect();
    let case = Case {
        label: "masked".to_string(),
        reader: &reader,
        frame: (width, height),
        transforms,
        device_warped: false,
        rect: Rect::new(0, 0, width, height),
        spp: 1,
        score_radius: 3,
        smoothing_radius: 5,
    };
    let (cpu, _, excluded) = case.run::<u16>();
    assert!(excluded > 0, "the coverage masks exclude pixels");
    assert!(
        cpu.zmap.contains(&NO_SOURCE),
        "some pixels have no eligible frame"
    );
    assert!(
        cpu.zmap.iter().any(|&z| z != NO_SOURCE && z != 0),
        "pixels with a few eligible frames pick a later one"
    );
    case.run::<f32>();
}

/// `mantis-512` behind a warp that leaves the bottom rows of every frame
/// uncovered, frame 0 included, over a read rect that ends at the frame's
/// last row.
#[test]
fn depth_map_masked_warp_leaves_bottom_rows_uncovered() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let stack = open_stack();
    let (frame, spp, frames) = (
        stack.dimensions(),
        stack.header(0).samples_per_pixel,
        stack.len(),
    );
    let transforms: Vec<Transform> = (0..frames)
        .map(|f| match f {
            0 => Transform::translation(0.0, 21.0),
            _ => Transform::similarity(1.005, 0.0075, 0.4, 13.75),
        })
        .collect();
    let case = Case {
        label: "warp-masked".to_string(),
        reader: &stack,
        frame,
        transforms,
        device_warped: true,
        rect: Rect::new(32, frame.1 - 416, 448, 416),
        spp,
        score_radius: 4,
        smoothing_radius: 8,
    };
    let (cpu, _, excluded) = case.run::<u16>();
    assert!(excluded > 0, "the coverage masks exclude pixels");
    assert!(
        cpu.zmap.contains(&NO_SOURCE),
        "the bottom rows have no source"
    );
    case.run::<f32>();
}

/// For `u16` sources and output a composite sample is the winning frame's own
/// sample at the device's Z-Map index, exactly; a pixel with no eligible frame
/// is `NO_SOURCE` with zero samples and a `-inf` score.
#[test]
fn depth_map_composite_is_its_zmap() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let backend = gpu_backend().expect("gpu backend");
    let stack = open_stack();
    let (frame, spp, frames) = (
        stack.dimensions(),
        stack.header(0).samples_per_pixel,
        stack.len(),
    );
    let transforms: Vec<Transform> = (0..frames)
        .map(|f| match f {
            0 => Transform::translation(0.0, 21.0),
            _ => Transform::similarity(1.005, 0.0075, 0.4, 13.75),
        })
        .collect();
    let rect = Rect::new(32, frame.1 - 416, 448, 416);
    let (tiles, _) = device_warped_frames(backend, &stack, frame, &transforms, spp, rect);
    let out = backend
        .warp_fuse_tile(
            &stack,
            frame,
            &TransformSlots::from(transforms.as_slice()),
            rect,
            rect,
            spp,
            method(4, 8),
        )
        .expect("device fuse");
    let Some(Sharpness::Score(scores)) = &out.sharpness else {
        panic!("the device reports scores");
    };
    let spp = spp as usize;
    let (mut sourced, mut unsourced) = (0usize, 0usize);
    for (pixel, &winner) in out.zmap.iter().enumerate() {
        let got = &out.tile.samples[pixel * spp..(pixel + 1) * spp];
        if winner == NO_SOURCE {
            unsourced += 1;
            assert!(got.iter().all(|&s| s == 0), "pixel {pixel}: zero samples");
            assert_eq!(scores[pixel], f32::NEG_INFINITY, "pixel {pixel}: no score");
        } else {
            sourced += 1;
            let own = &tiles[usize::from(winner)].samples[pixel * spp..(pixel + 1) * spp];
            assert_eq!(got, own, "pixel {pixel}: frame {winner}'s own samples");
        }
    }
    assert!(
        sourced > 0 && unsourced > 0,
        "{sourced} sourced, {unsourced} not"
    );
}

/// A run over `reader` into a float TIFF through the scheduler, on the host
/// or through `backend`; returns the file's bytes and the consumer's counts
/// (`fallback_tiles`, `device_tiles`).
fn fuse_through_scheduler(
    reader: &MemStack<f32>,
    label: &str,
    backend: Option<&dyn TileBackend>,
) -> (Vec<u8>, usize, usize) {
    fuse_f32_through_scheduler(&DepthMap, cfg(0, 0), method(0, 0), reader, label, backend)
}

/// A native `f32` tile with a sample at or past 2^16 goes back to the host,
/// also when the frame holding it loses every pixel to a later frame, and a
/// run through the consumer equals the host run without counting a lost
/// device.
#[test]
fn depth_map_large_f32_samples_finish_on_the_host() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let backend = gpu_backend().expect("gpu backend");
    let fuse = |reader: &MemStack<f32>| {
        let rect = Rect::new(0, 0, reader.width, reader.height);
        backend.warp_fuse_tile_f32(
            reader,
            (reader.width, reader.height),
            &TransformSlots::from(identity(reader.frames.len())),
            rect,
            rect,
            1,
            method(0, 0),
        )
    };
    let reader = binary_noise(160, 120, 1, 3, (1.0e6f32, 1.06e6f32));
    assert!(
        matches!(fuse(&reader), Err(AlgorithmError::HostRequired { .. })),
        "samples past 2^16 need the host"
    );

    // Frame 0 holds the large samples and a weak score; frame 1 is small and
    // sharper, so it wins every pixel.
    let mut losing = binary_noise(160, 120, 1, 2, (0.0f32, 100.0f32));
    for sample in &mut losing.frames[0] {
        *sample = *sample / 100.0 + 1.0e6;
    }
    assert!(
        matches!(fuse(&losing), Err(AlgorithmError::HostRequired { .. })),
        "a large sample of a losing frame still needs the host"
    );

    let (host, _, _) = fuse_through_scheduler(&reader, "host", None);
    let (via_device, fallback, device_tiles) =
        fuse_through_scheduler(&reader, "device", Some(backend));
    assert!(
        host == via_device,
        "the consumer's composite equals the host run's"
    );
    assert_eq!(fallback, 0, "a host-required tile is no device loss");
    assert_eq!(device_tiles, 0, "no tile was fused on the device");
}

/// Identical frames tie exactly: the device keeps the lowest index, as the
/// CPU twin does, for the weaker frame that comes first and the three equal
/// frames after it.
#[test]
fn depth_map_exact_ties_keep_the_lowest_frame() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let strong = binary_noise(96, 64, 1, 1, (0u16, 4000u16)).frames.remove(0);
    let weak = strong.iter().map(|sample| sample / 8).collect();
    let reader = MemStack::new(
        96,
        64,
        1,
        vec![weak, strong.clone(), strong.clone(), strong],
    );
    let case = Case {
        label: "exact ties".to_string(),
        reader: &reader,
        frame: (96, 64),
        transforms: identity(4),
        device_warped: false,
        rect: Rect::new(0, 0, 96, 64),
        spp: 1,
        score_radius: 3,
        smoothing_radius: 5,
    };
    let (cpu, gpu, _) = case.run::<u16>();
    assert!(cpu.zmap.iter().all(|&frame| frame == 1), "CPU twin");
    assert!(
        gpu.zmap.iter().all(|&frame| frame == 1),
        "the device keeps the lowest of the tied frames"
    );
    let (_, gpu, _) = case.run::<f32>();
    assert!(gpu.zmap.iter().all(|&frame| frame == 1), "f32 output");
}

/// Tilings of the 512 px crop at 160, 192 and 256 px and one tile over the
/// whole crop give the device the same composite and Z-Map, bit for bit, for
/// identity transforms and for the similarity warps of an aligned stack.
#[test]
fn depth_map_tiled_matches_untiled() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let backend = gpu_backend().expect("gpu backend");
    let stack = open_stack();
    let (frame, spp, frames) = (
        stack.dimensions(),
        stack.header(0).samples_per_pixel,
        stack.len(),
    );
    let values = cfg(4, 8);
    let full = Rect::new(0, 0, frame.0, frame.1);
    let samples_per_row = (frame.0 * spp) as usize;

    for (label, transforms) in [
        ("identity", identity(frames)),
        ("warped", non_identity_transforms(frames)),
    ] {
        let whole = backend
            .warp_fuse_tile(
                &stack,
                frame,
                &TransformSlots::from(transforms.as_slice()),
                full,
                full,
                spp,
                method(4, 8),
            )
            .expect("untiled fuse");
        for tile_size in [160, 192, 256] {
            let plan = TilePlan::new(frame.0, frame.1, tile_size, DepthMap.tile_support(&values))
                .expect("tile plan");
            assert!(plan.len() > 1, "the crop is tiled: {} tiles", plan.len());
            let label = format!("{label} at {tile_size} px ({} tiles)", plan.len());
            let mut composite = vec![0u16; whole.tile.samples.len()];
            let mut zmap = vec![0u16; whole.zmap.len()];
            for tile in plan.tiles() {
                let read = tile.read();
                let interior = tile.interior();
                let out = backend
                    .warp_fuse_tile(
                        &stack,
                        frame,
                        &TransformSlots::from(transforms.as_slice()),
                        read,
                        tile.cone(),
                        spp,
                        method(4, 8),
                    )
                    .expect("tiled fuse");
                for y in interior.y..interior.y + interior.height {
                    let from = ((y - read.y) * read.width + (interior.x - read.x)) as usize;
                    let to = (y * frame.0 + interior.x) as usize;
                    let row = interior.width as usize;
                    zmap[to..to + row].copy_from_slice(&out.zmap[from..from + row]);
                    let (from, to) = (from * spp as usize, to * spp as usize);
                    let row = row * spp as usize;
                    composite[to..to + row].copy_from_slice(&out.tile.samples[from..from + row]);
                }
            }
            let (worst, at) = worst_delta(&composite, &whole.tile.samples);
            assert_eq!(
                worst,
                0,
                "{label}: composite differs by {worst} at sample {at} (row {})",
                at / samples_per_row
            );
            assert!(zmap == whole.zmap, "{label}: the Z-Map differs");
        }
    }
}

/// A whole run through `BackendFusionConsumer` with tiles below the image
/// fuses every tile on the device, and its composite equals the host run's
/// within 1 LSB except where the two best smoothed scores of a pixel are
/// within the near-tie bound.
#[test]
fn depth_map_stack_through_the_consumer_matches_cpu() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let backend = gpu_backend().expect("gpu backend");
    let stack = open_stack();
    let (frame, spp, frames) = (
        stack.dimensions(),
        stack.header(0).samples_per_pixel,
        stack.len(),
    );
    let (score_radius, smoothing_radius) = (4, 8);
    let values = cfg(score_radius, smoothing_radius);
    let run = |label: &str, backend: Option<&dyn TileBackend>| {
        let scratch =
            PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("depth_map_stack_{label}"));
        std::fs::create_dir_all(&scratch).expect("scratch dir");
        let mut options = TileSchedulerOptions::new(scratch.join("tiles"));
        options.apply_support(DepthMap.tile_support(&values));
        options.tile_size = 192;
        let path = scratch.join("composite.tif");
        let sink = FusionConsumer::create_as(
            &DepthMap,
            values.clone(),
            &path,
            None,
            FusionGeometry {
                width: frame.0,
                height: frame.1,
                samples_per_pixel: spp,
                frame_count: frames as u32,
                crop: None,
                description: None,
            },
            SampleFormat::U16,
        )
        .expect("create the composite");
        let scheduler = TileScheduler::new(
            &stack,
            StackContext::new(frames, frame.0, frame.1, spp),
            spp,
            &options,
        )
        .expect("scheduler");
        let counts = match backend {
            None => {
                scheduler.run(&sink).expect("host run");
                (0, 0)
            }
            Some(backend) => {
                let slots = TransformSlots::from(identity(frames));
                let consumer = BackendFusionConsumer::new(
                    backend,
                    &stack,
                    frame,
                    &slots,
                    spp,
                    method(score_radius, smoothing_radius),
                    &sink,
                );
                scheduler.run(&consumer).expect("device run");
                (consumer.fallback_tiles(), consumer.device_tiles())
            }
        };
        sink.finish().expect("finish");
        let composite = TiffStack::open_files(&[path]).expect("open the composite");
        let rect = Rect::new(0, 0, frame.0, frame.1);
        let mut samples = vec![0u16; (frame.0 * frame.1 * spp) as usize];
        composite
            .read(ReadReq::plain(0, rect), ReadBuf::U16(&mut samples))
            .expect("read the composite");
        (samples, counts)
    };
    let (host, _) = run("host", None);
    let (device, (fallback, device_tiles)) = run("device", Some(backend));
    assert_eq!(fallback, 0, "no tile fell back to the host");
    assert!(device_tiles > 1, "{device_tiles} tiles fused on the device");

    // Pixels where the two best CPU smoothed scores are within the bound may
    // pick either frame; every other pixel is within 1 LSB.
    let case = Case {
        label: "consumer".to_string(),
        reader: &stack,
        frame,
        transforms: identity(frames),
        device_warped: false,
        rect: Rect::new(0, 0, frame.0, frame.1),
        spp,
        score_radius,
        smoothing_radius,
    };
    let warping = WarpingReader::new(&stack, frame, spp, identity(frames));
    let ctx = TileCtx::on_demand(case.rect, frames, spp, &warping);
    let scores = case.scores::<u16>(&ctx);
    let tolerance = case.score_tolerance();
    let spp = spp as usize;
    let mut near_ties = 0usize;
    for (pixel, (h, d)) in host
        .chunks_exact(spp)
        .zip(device.chunks_exact(spp))
        .enumerate()
    {
        if h.iter().zip(d).all(|(&h, &d)| h.abs_diff(d) <= 1) {
            continue;
        }
        let mut at: Vec<f64> = scores.iter().map(|(plane, _)| plane[pixel]).collect();
        at.sort_by(|a, b| b.total_cmp(a));
        assert!(
            at[0] - at[1] <= f64::from(NEAR_TIE_REL) * at[0] + tolerance,
            "pixel {pixel} differs ({h:?} against {d:?}) but is not a near-tie: {at:?}"
        );
        near_ties += 1;
    }
    println!("consumer run: {near_ties} pixel(s) at near-ties");
}
