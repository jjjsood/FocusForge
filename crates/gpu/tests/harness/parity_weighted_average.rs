// SPDX-License-Identifier: GPL-3.0-only

//! Whole-tile parity between the device weighted average
//! (`TileBackend::warp_fuse_tile{,_f32}` with `FuseMethod::WeightedAverage`)
//! and its CPU twin `WeightedAverage::fuse{,_f32}`, over the same reader and
//! transforms: every composite sample within 1 LSB of the 16-bit scale, the
//! Z-Map equal except at proven near-ties or where the best weight is too
//! small for the device to keep.

use std::collections::HashSet;

use focusforge_core::algorithm::{
    AlgorithmError, Sharpness, StackAlgorithm, TileCtx, TileOutput, TileReader,
};
use focusforge_core::align::{Transform, TransformSlots, WarpingReader};
use focusforge_core::fuse::laplacian::score_plane;
use focusforge_core::fuse::pyramid;
use focusforge_core::fuse::weighted_average::{WeightedAverage, eligible_mask};
use focusforge_core::gpu::{FuseMethod, TileBackend};
use focusforge_core::params::{ParamValue, ParamValues};
use focusforge_core::test_algorithms::MemStack;
use focusforge_core::tile::{Rect, Sample, SampleFormat, TilePlan};
use focusforge_core::zmap::NO_SOURCE;
use focusforge_gpu::fuse::{FusionPipelines, TileBatch, select};
use focusforge_gpu::harness::gpu_backend;
use focusforge_gpu::transfer::{download_f32, upload_f32};

use crate::common::{
    FrameScores, MantisF32, NEAR_TIE_REL, Output, binary_noise, device_warped_frames, frame_scores,
    fuse_f32_through_scheduler, identity, noise, non_identity_transforms, open_stack,
    repeating_mantis, warped, worst_delta,
};

/// A device weight is the CPU weight scaled down by at most 2^-33, so a CPU
/// weight above 2^-80 stays far above the device's smallest normal number.
fn weak_weight() -> f64 {
    2.0f64.powi(-80)
}

fn cfg(radius: u32, exponent: f32) -> ParamValues {
    let mut cfg = ParamValues::new();
    cfg.insert("radius".to_string(), ParamValue::Int(i64::from(radius)));
    cfg.insert(
        "weight-exponent".to_string(),
        ParamValue::Float(f64::from(exponent)),
    );
    cfg
}

fn method(radius: u32, exponent: f32) -> FuseMethod {
    FuseMethod::WeightedAverage { radius, exponent }
}

/// One tile of `reader` warped by `transforms`, fused by both twins.
/// `device_warped` hands the CPU twin the frames the device warped, so a
/// sub-LSB difference between the two warps cannot move a weight; without it
/// the CPU warps itself, which is exact for identity and whole-pixel shifts.
struct Case<'a> {
    label: String,
    reader: &'a dyn TileReader,
    frame: (u32, u32),
    transforms: Vec<Transform>,
    device_warped: bool,
    rect: Rect,
    spp: u32,
    radius: u32,
    exponent: f32,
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
        let cpu = O::cpu(&WeightedAverage, &ctx, &cfg(self.radius, self.exponent));
        let gpu = O::gpu(
            backend,
            self.reader,
            self.frame,
            &self.transforms,
            self.rect,
            self.spp,
            method(self.radius, self.exponent),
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

    fn scores<S: Sample>(&self, ctx: &TileCtx<'_>) -> Vec<FrameScores> {
        frame_scores::<S, _>(
            ctx,
            self.rect,
            self.spp,
            |level| score_plane(level, self.radius),
            |covered| eligible_mask(covered, self.rect.width, self.rect.height, self.radius),
        )
    }

    /// The most two scores of one pixel can differ by for want of a common
    /// quantisation: each carries half a unit of the kernel's `2^-bits` and of
    /// the CPU's `2^-21` per sample of the `(2 * radius + 1)^2 * spp` window.
    fn score_tolerance(&self) -> f64 {
        let bits = select::score_fraction_bits(self.spp, self.radius);
        let side = f64::from(2 * self.radius + 1);
        let window = side * side * f64::from(self.spp);
        2.0 * window * (2f64.powi(-(bits as i32) - 1) + 2f64.powi(-21))
    }

    fn assert_parity<O: Output>(
        &self,
        cpu: &TileOutput<O>,
        gpu: &TileOutput<O>,
        frames: &[FrameScores],
    ) {
        let label = &self.label;
        let Some(Sharpness::Weight { weights, .. }) = &cpu.sharpness else {
            panic!("{label}: the CPU twin reports weights");
        };
        assert!(
            matches!(gpu.sharpness, Some(Sharpness::Weight { .. })),
            "{label}: the device reports weights"
        );
        let mut exempt = HashSet::new();
        for (pixel, (&c, &g)) in cpu.zmap.iter().zip(&gpu.zmap).enumerate() {
            if c == g {
                continue;
            }
            let mut at: Vec<f32> = frames
                .iter()
                .filter(|(_, eligible)| eligible[pixel])
                .map(|(scores, _)| scores[pixel])
                .collect();
            at.sort_by(|a, b| b.total_cmp(a));
            // Identical windows give bit-equal device scores, so an exact tie
            // is never a near-tie: the lowest frame index must win. Otherwise
            // the two winners' CPU scores must lie within the f32 sum error of
            // the two twins and the kernel's quantisation.
            let score_of = |frame: u16| {
                frames
                    .get(usize::from(frame))
                    .filter(|(_, eligible)| eligible[pixel])
                    .map(|(scores, _)| scores[pixel])
            };
            let near_tie = matches!(
                (score_of(c), score_of(g)),
                (Some(a), Some(b))
                    if a != b && (a - b).abs() <= NEAR_TIE_REL * a.max(b) + self.score_tolerance() as f32
            );
            let weak = weights[pixel] >= 0.0 && weights[pixel] < weak_weight();
            assert!(
                near_tie || weak,
                "{label}: pixel {pixel} differs (gpu={g}, cpu={c}) but is neither a proven \
                 near-tie nor a weight the device flushes: {at:?}, weight {}",
                weights[pixel]
            );
            exempt.insert(pixel);
        }

        // The winning score read back from the weight agrees to the `f32`
        // score's rounding.
        for (pixel, &weight) in weights.iter().enumerate().take(cpu.zmap.len()) {
            if exempt.contains(&pixel) {
                continue;
            }
            let (c, g) = (
                cpu.sharpness.as_ref().expect("weights").score(pixel),
                gpu.sharpness.as_ref().expect("weights").score(pixel),
            );
            if c.is_finite() && weight >= weak_weight() {
                assert!(
                    (c - g).abs() <= 2e-4 * c + self.score_tolerance(),
                    "{label}: pixel {pixel} winning score gpu={g} cpu={c}"
                );
            } else if !c.is_finite() {
                assert_eq!(c, g, "{label}: pixel {pixel} has no eligible frame");
            }
        }

        let widen = |samples: &[O]| samples.iter().map(|s| s.widen()).collect::<Vec<f32>>();
        let (cpu_samples, gpu_samples) = (widen(&cpu.tile.samples), widen(&gpu.tile.samples));
        assert!(
            gpu_samples.iter().all(|s| s.is_finite()),
            "{label}: the device wrote a non-finite sample"
        );
        let worst = cpu_samples
            .iter()
            .zip(&gpu_samples)
            .map(|(c, g)| (c - g).abs())
            .max_by(f32::total_cmp)
            .expect("a non-empty composite");
        println!(
            "{label}: worst composite |delta|={worst}, {} z-map index(es) at near-ties or weak \
             weights",
            exempt.len()
        );
        assert!(
            worst <= 1.0,
            "{label}: composite parity exceeded 1 LSB: worst={worst}"
        );
    }
}

#[test]
fn weighted_average_matches_cpu_over_the_parameter_grid() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let u16_stack = open_stack();
    // Samples reach below zero but stay inside the 2^16 the device has room for.
    let f32_stack = MantisF32::open(-30_000.0);
    let (frame, spp, frames) = (
        u16_stack.dimensions(),
        u16_stack.header(0).samples_per_pixel,
        u16_stack.len(),
    );
    // The `u16` stack takes a similarity warp the device performs; the `f32`
    // stack a whole-pixel shift, which both warps compute exactly.
    let shifted: Vec<Transform> = (0..frames)
        .map(|f| match f {
            0 => Transform::identity(),
            f if f % 2 == 1 => Transform::translation(-3.0, -2.0),
            _ => Transform::translation(2.0, 3.0),
        })
        .collect();
    let readers: [(&dyn TileReader, &str, Vec<Transform>, bool); 2] = [
        (&u16_stack, "u16", warped(frames), true),
        (&f32_stack, "f32", shifted, false),
    ];
    for radius in [0u32, 5, 16] {
        for exponent in [1.0f32, 4.0, 8.0] {
            for (reader, source, edge, device_warped) in &readers {
                let places = [
                    (
                        identity(frames),
                        false,
                        Rect::new(128, 128, 200, 168),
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
                            "radius {radius} exponent {exponent} {source} source {place}"
                        ),
                        reader: *reader,
                        frame,
                        transforms,
                        device_warped,
                        rect,
                        spp,
                        radius,
                        exponent,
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

/// 61 frames cycling through the fixture's frames: the device's `f32` sums
/// against the CPU's `f64` ones, where the weights are flattest (exponent 1)
/// and where they are not.
#[test]
fn weighted_average_61_frames_match_cpu() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let sources: Vec<usize> = (0..61).map(|i| [0, 2, 4, 5, 1, 3][i % 6]).collect();
    let reader = repeating_mantis(&sources, 256, 240);
    for (radius, exponent) in [(5u32, 1.0f32), (5, 4.0), (16, 8.0)] {
        let case = Case {
            label: format!("61 frames radius {radius} exponent {exponent}"),
            reader: &reader,
            frame: (reader.width, reader.height),
            transforms: identity(sources.len()),
            device_warped: false,
            rect: Rect::new(0, 0, reader.width, reader.height),
            spp: reader.spp,
            radius,
            exponent,
        };
        case.run::<u16>();
        case.run::<f32>();
    }
}

/// The widest square read rect the device accepts, one row short: several
/// folded dispatch rows per kernel, the largest buffers at the binding limit.
#[test]
fn weighted_average_tile_at_the_device_limit_matches_cpu() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let backend = gpu_backend().expect("gpu backend");
    let method = FuseMethod::WeightedAverage {
        radius: 5,
        exponent: 4.0,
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
        radius: 5,
        exponent: 4.0,
    };
    case.run::<u16>();
}

/// Bottom rows and left columns uncovered, a flat upper half and a textured
/// lower half: pixels with no eligible frame, with a few, and with every
/// weight zero.
#[test]
fn weighted_average_masked_matches_cpu() {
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
                        (noise(x, y, 0, f as u32) & 0xFFFF) as u16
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
        radius: 5,
        exponent: 4.0,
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
    let flat = (0..30 * width as usize).filter(|&p| cpu.zmap[p] != NO_SOURCE);
    assert!(flat.count() > 0, "the flat half has eligible pixels");
    case.run::<f32>();
}

/// `mantis-512` behind a warp that leaves the bottom rows of every frame
/// uncovered, frame 0 included, over a read rect that ends at the frame's
/// last row.
#[test]
fn weighted_average_masked_warp_leaves_bottom_rows_uncovered() {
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
        radius: 5,
        exponent: 4.0,
    };
    let (cpu, _, excluded) = case.run::<u16>();
    assert!(excluded > 0, "the coverage masks exclude pixels");
    assert!(
        cpu.zmap.contains(&NO_SOURCE),
        "the bottom rows have no source"
    );
    case.run::<f32>();
}

/// (a) Window scores past 65,000 at exponent 8 and radius 16 are fused on the
/// device: finite, within 1 LSB.
#[test]
fn weighted_average_high_contrast_scores_are_fused_on_the_device() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let reader = binary_noise(96, 64, 3, 3, (0u16, 65535u16));
    let case = Case {
        label: "high contrast".to_string(),
        reader: &reader,
        frame: (96, 64),
        transforms: identity(3),
        device_warped: false,
        rect: Rect::new(0, 0, 96, 64),
        spp: 3,
        radius: 16,
        exponent: 8.0,
    };
    let (cpu, _, _) = case.run::<u16>();
    let sharpness = cpu.sharpness.as_ref().expect("weights");
    let top = (0..cpu.zmap.len())
        .map(|p| sharpness.score(p))
        .fold(0.0, f64::max);
    assert!(top > 65_000.0, "the fixture reaches scores of {top}");
    case.run::<f32>();
}

/// The frames of (b): `f32` samples a thousandfold past the 16-bit range, so
/// every score is past the window ceiling.
fn out_of_range_frames() -> MemStack<f32> {
    binary_noise(160, 120, 1, 3, (0.0f32, 1.0e6f32))
}

fn fuse_through_scheduler(
    reader: &MemStack<f32>,
    label: &str,
    exponent: f32,
    backend: Option<&dyn TileBackend>,
) -> (Vec<u8>, usize, usize) {
    fuse_f32_through_scheduler(
        &WeightedAverage,
        cfg(0, exponent),
        method(0, exponent),
        reader,
        label,
        backend,
    )
}

/// (b) A native `f32` tile whose score passes the window ceiling goes back to
/// the host, and a run through the consumer equals the host run exactly
/// without counting a lost device.
#[test]
fn weighted_average_high_contrast_f32_scores_past_the_ceiling_finish_on_the_host() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let backend = gpu_backend().expect("gpu backend");
    let reader = out_of_range_frames();
    let rect = Rect::new(0, 0, reader.width, reader.height);
    let frames = identity(reader.frames.len());
    let result = backend.warp_fuse_tile_f32(
        &reader,
        (reader.width, reader.height),
        &TransformSlots::from(frames.as_slice()),
        rect,
        rect,
        1,
        method(0, 4.0),
    );
    assert!(
        matches!(result, Err(AlgorithmError::HostRequired { .. })),
        "a score past the ceiling needs the host, got {:?}",
        result.map(|out| out.zmap.len())
    );

    let (host, _, _) = fuse_through_scheduler(&reader, "host", 4.0, None);
    let (via_device, fallback, device_tiles) =
        fuse_through_scheduler(&reader, "device", 4.0, Some(backend));
    assert!(
        host == via_device,
        "the consumer's composite equals the host run's"
    );
    assert_eq!(fallback, 0, "a host-required tile is no device loss");
    assert_eq!(device_tiles, 0, "no tile was fused on the device");
}

/// (c) A native `f32` tile whose samples pass the 2^16 the device weight leaves
/// room for goes back to the host even when every score is far under the
/// window ceiling (60,000 against 65,535 at radius 0): the weighted sums
/// would overflow. The run through the
/// consumer equals the host run exactly, without counting a lost device.
#[test]
fn weighted_average_large_f32_samples_finish_on_the_host() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let backend = gpu_backend().expect("gpu backend");
    let reader = binary_noise(160, 120, 1, 3, (1.0e6f32, 1.06e6f32));
    let rect = Rect::new(0, 0, reader.width, reader.height);
    let result = backend.warp_fuse_tile_f32(
        &reader,
        (reader.width, reader.height),
        &TransformSlots::from(identity(reader.frames.len())),
        rect,
        rect,
        1,
        method(0, 1.0),
    );
    assert!(
        matches!(result, Err(AlgorithmError::HostRequired { .. })),
        "samples past 2^16 need the host, got {:?}",
        result.map(|out| out.tile.samples.iter().any(|s| !s.is_finite()))
    );

    let (host, _, _) = fuse_through_scheduler(&reader, "large_host", 1.0, None);
    let (via_device, fallback, device_tiles) =
        fuse_through_scheduler(&reader, "large_device", 1.0, Some(backend));
    assert!(
        host == via_device,
        "the consumer's composite equals the host run's"
    );
    assert_eq!(fallback, 0, "a host-required tile is no device loss");
    assert_eq!(device_tiles, 0, "no tile was fused on the device");
}

/// (d) Identical frames tie exactly: the device keeps the lowest index, as the
/// CPU twin does, for the weaker frame that comes first and the three equal
/// frames after it.
#[test]
fn weighted_average_exact_ties_keep_the_lowest_frame() {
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
        radius: 5,
        exponent: 4.0,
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
fn weighted_average_tiled_matches_untiled() {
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
    let values = cfg(5, 4.0);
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
                method(5, 4.0),
            )
            .expect("untiled fuse");
        for tile_size in [160, 192, 256] {
            let plan = TilePlan::new(
                frame.0,
                frame.1,
                tile_size,
                WeightedAverage.tile_support(&values),
            )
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
                        method(5, 4.0),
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

/// One `|v|` as the integer score kernel quantises it at `bits` fraction bits.
fn quantize(v: f32, bits: u32) -> u64 {
    let scaled = v.abs().min(131_072.0) * (1u32 << bits) as f32;
    (if scaled >= 8_388_608.0 {
        scaled
    } else {
        scaled + 0.5
    }) as u64
}

/// The exact integer window sums the kernel's row and column passes compute
/// over `data` (`width x height x spp`), clamping at the plane edge.
fn integer_window_sums(
    data: &[f32],
    (width, height, spp): (usize, usize, usize),
    radius: usize,
    bits: u32,
) -> Vec<u64> {
    let clamp = |v: isize, len: usize| v.clamp(0, len as isize - 1) as usize;
    let reach = -(radius as isize)..=radius as isize;
    let mut rows = vec![0u64; width * height];
    for y in 0..height {
        let magnitude: Vec<u64> = (0..width)
            .map(|x| {
                (0..spp)
                    .map(|c| quantize(data[(y * width + x) * spp + c], bits))
                    .sum()
            })
            .collect();
        for x in 0..width {
            rows[y * width + x] = reach
                .clone()
                .map(|dx| magnitude[clamp(x as isize + dx, width)])
                .sum();
        }
    }
    let mut sums = vec![0u64; width * height];
    for y in 0..height {
        for x in 0..width {
            sums[y * width + x] = reach
                .clone()
                .map(|dy| rows[clamp(y as isize + dy, height) * width + x])
                .sum();
        }
    }
    sums
}

/// Samples in `[-300, 300]` with exact zeros and a few far past the quantiser's
/// 2^17 cap.
fn score_plane_samples(len: usize, seed: u32) -> Vec<f32> {
    (0..len)
        .map(|i| match i {
            i if i % 97 == 13 => 200_000.0,
            i if i % 89 == 5 => -150_000.0,
            i if i % 53 == 0 => 0.0,
            i => ((noise(i as u32, 7, 3, seed) % 60_001) as f32 - 30_000.0) / 100.0,
        })
        .collect()
}

fn device_integer_score(
    data: &[f32],
    (width, height, spp): (usize, usize, usize),
    radius: u32,
) -> Vec<f32> {
    let shared = focusforge_gpu::device::shared_device_or_skip().expect("a device");
    let (device, queue) = (shared.device(), shared.queue());
    let level = upload_f32(device, queue, data);
    let mut batch = TileBatch::new(device, queue);
    let scores = select::score_integer(
        &mut batch,
        &FusionPipelines::new(),
        &level,
        width as u32,
        height as u32,
        spp as u32,
        radius,
    );
    batch.submit();
    download_f32(device, queue, &scores, width * height).expect("download the scores")
}

/// The device score of a random plane against the exact quantised window sums:
/// bit for bit where the sum is exact in `f32`, within two ulps otherwise.
fn assert_integer_score_matches_model(
    (width, height, spp): (usize, usize, usize),
    radius: u32,
    seed: u32,
) {
    let data = score_plane_samples(width * height * spp, seed);
    let bits = select::score_fraction_bits(spp as u32, radius);
    let expected = integer_window_sums(&data, (width, height, spp), radius as usize, bits);
    let got = device_integer_score(&data, (width, height, spp), radius);
    for (pixel, (&g, &sum)) in got.iter().zip(&expected).enumerate() {
        let want = (sum as f64 / f64::from(1u32 << bits)) as f32;
        if sum < 1 << 24 {
            assert_eq!(
                g.to_bits(),
                want.to_bits(),
                "{width}x{height} spp {spp} radius {radius} pixel {pixel}: exact sum {sum}"
            );
        } else {
            assert!(
                (g - want).abs() <= 2.0 * f32::EPSILON * want,
                "{width}x{height} spp {spp} radius {radius} pixel {pixel}: {g} against {want}"
            );
        }
    }
}

/// The integer score kernel computes the exact quantised window sums over
/// sizes that cross the workgroup (64 px), column segment (64 rows) and tile
/// edges, radii larger than the plane, constant planes (every window equal, so
/// every score bit-equal) and samples past the quantiser's cap.
#[test]
fn integer_score_matches_the_quantised_window_sums() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let cases = [
        (1usize, 1usize, 1usize, 0u32),
        (70, 66, 1, 0),
        (64, 64, 1, 2),
        (65, 130, 3, 5),
        (97, 193, 3, 16),
        (129, 129, 2, 16),
        (13, 200, 2, 1),
        (5, 5, 3, 16),
    ];
    for (seed, (width, height, spp, radius)) in cases.into_iter().enumerate() {
        assert_integer_score_matches_model((width, height, spp), radius, seed as u32);
    }
    for (width, height, spp, radius) in [(70usize, 130usize, 3usize, 16u32), (33, 9, 1, 0)] {
        let plane = vec![-7.25; width * height * spp];
        let got = device_integer_score(&plane, (width, height, spp), radius);
        assert!(got[0] > 0.0, "a non-zero constant scores above zero");
        assert!(
            got.iter().all(|score| score.to_bits() == got[0].to_bits()),
            "{width}x{height} radius {radius}: the score varies over a constant plane"
        );
    }
}

/// A plane whose row pass needs more than 65,535 workgroups: the dispatch
/// folds into a second row of workgroups whose trailing ones lie past the last
/// pixel row and must write nothing, the bottom-right pixel included. Only a
/// backend that clamps an out-of-range store into the last element can fail
/// this; one that discards such stores passes either way.
#[test]
fn integer_score_covers_a_plane_whose_dispatch_folds_past_a_row() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    assert_integer_score_matches_model((2048, 2049, 1), 1, 21);
}

/// The integer score agrees with `score_plane` to the two quantisations: the
/// kernel's half unit at `2^-bits` and the CPU's at `2^-21`, per sample of
/// the window, plus a few `f32` ulps.
#[test]
fn integer_score_agrees_with_the_cpu_score_within_the_quantisation() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    for (width, height, spp, radius) in [(97usize, 70usize, 3usize, 16u32), (65, 66, 3, 5)] {
        // The CPU caps a sample at 2^30, the kernel at 2^17: stay under both.
        let data: Vec<f32> = score_plane_samples(width * height * spp, 11)
            .into_iter()
            .map(|v| v.clamp(-300.0, 300.0))
            .collect();
        let plane = pyramid::Plane::from_samples(&data, width as u32, height as u32, spp as u32)
            .expect("a plane");
        let cpu = score_plane(&plane, radius);
        let got = device_integer_score(&data, (width, height, spp), radius);
        let bits = select::score_fraction_bits(spp as u32, radius);
        let side = f64::from(2 * radius + 1);
        let window = side * side * spp as f64;
        let quantization = window * (2f64.powi(-(bits as i32) - 1) + 2f64.powi(-21));
        for (pixel, (&g, &c)) in got.iter().zip(&cpu).enumerate() {
            let gap = (f64::from(g) - f64::from(c)).abs();
            assert!(
                gap <= quantization + 4.0 * f64::from(f32::EPSILON) * f64::from(c),
                "{width}x{height} radius {radius} pixel {pixel}: {g} against {c}"
            );
        }
    }
}

/// The kernel's shared-memory halo holds the largest weighted-average radius.
#[test]
#[should_panic(expected = "radius")]
fn integer_score_refuses_a_radius_past_the_halo() {
    select::score_fraction_bits(1, 17);
}
