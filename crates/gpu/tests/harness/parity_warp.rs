// SPDX-License-Identifier: GPL-3.0-only

//! Parity between `crates/gpu`'s WGSL bicubic warp kernel and its
//! `crates/core` rayon twin, over `fixtures/mantis-512` and synthetic
//! geometries, each taken from an existing CPU test (`crates/core/tests/it/warp.rs`,
//! `crates/core/src/align/transform.rs`) so the CPU side of every comparison
//! is already known-good, never invented here.

use std::sync::atomic::{AtomicUsize, Ordering};

use focusforge_core::algorithm::{
    AlgorithmError, ReadBuf, ReadReq, StackAlgorithm, TileCtx, TileReader,
};
use focusforge_core::align::warp::{warp_from_tile, warp_tile_samples};
use focusforge_core::align::{
    AlignError, SourceFootprint, Transform, TransformSlots, WarpingReader,
};
use focusforge_core::fuse::laplacian::Laplacian;
use focusforge_core::gpu::{FuseMethod, TileBackend};
use focusforge_core::io::TiffStack;
use focusforge_core::params::{ParamValue, ParamValues};
use focusforge_core::pipeline::plan_tile_size;
use focusforge_core::test_algorithms::MemStack;
use focusforge_core::tile::{HostBudget, Rect, SampleFormat, Tile, TileSchedulerOptions};
use focusforge_gpu::device::shared_device_or_skip;
use focusforge_gpu::harness::gpu_backend;
use focusforge_gpu::warp::{WarpPipelines, warp_from_tile_gpu, warp_tile_f32_gpu};

use crate::common::{
    assert_matches_cpu_outside_near_ties, device_warped_frames, open_stack, repeating_mantis,
    worst_delta,
};

/// A [`TileReader`] that counts calls, for asserting "no read attempted" --
/// the same shape `crates/core/tests/it/warp.rs`'s own `CountingReader` uses.
struct CountingReader<'a> {
    inner: &'a TiffStack,
    calls: AtomicUsize,
}

impl<'a> TileReader for CountingReader<'a> {
    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner
            .read_tile_into(frame, rect, out)
            .map_err(AlgorithmError::from)
    }
}

#[test]
fn identity_transform_is_exact() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let stack = open_stack();
    let (width, height) = stack.dimensions();
    let frame = (width, height);
    let spp = stack.header(0).samples_per_pixel;
    let t = Transform::identity();
    let backend = gpu_backend().expect("gpu backend");

    for dst in [
        Rect::new(200, 200, 96, 96),
        Rect::new(width - 96, height - 96, 96, 96),
    ] {
        let warped = backend
            .warp_tile(&stack, 0, frame, spp, dst, &t)
            .expect("identity warp should succeed");
        assert!(
            warped.covered.iter().all(|&c| c),
            "every pixel must be covered for {dst:?}"
        );
        let expected = stack
            .read_tile(0, dst)
            .expect("reading the same rect directly");
        assert_eq!(
            warped.tile.samples, expected.samples,
            "identity warp must be bit-identical for {dst:?}"
        );
    }
}

#[test]
fn warped_tile_matches_cpu_within_one_lsb() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let stack = open_stack();
    let (width, height) = stack.dimensions();
    let frame = (width, height);
    let spp = stack.header(0).samples_per_pixel;
    let t = Transform::similarity(1.02, 0.03, 1.5, -1.0);
    let dst = Rect::new(128, 128, 200, 200);

    let cpu =
        focusforge_core::align::warp::warp_tile(&stack, 0, frame, spp, dst, &t).expect("cpu warp");
    let backend = gpu_backend().expect("gpu backend");
    let gpu = backend
        .warp_tile(&stack, 0, frame, spp, dst, &t)
        .expect("gpu warp");

    assert_eq!(
        gpu.covered, cpu.covered,
        "coverage must match the CPU twin exactly"
    );
    let (worst, worst_index) = worst_delta(&gpu.tile.samples, &cpu.tile.samples);
    println!("warp parity: worst |delta|={worst} at sample index {worst_index}");
    assert!(
        worst <= 1,
        "warp parity exceeded 1 LSB: worst={worst} at index {worst_index}"
    );
}

#[test]
fn source_rect_crossing_frame_edge_matches_cpu() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let stack = open_stack();
    let (width, height) = stack.dimensions();
    let frame = (width, height);
    let spp = stack.header(0).samples_per_pixel;
    let t = Transform::translation(50.0, 0.0);
    let dst = Rect::new(400, 200, 96, 32);

    let cpu =
        focusforge_core::align::warp::warp_tile(&stack, 0, frame, spp, dst, &t).expect("cpu warp");
    let backend = gpu_backend().expect("gpu backend");
    let gpu = backend
        .warp_tile(&stack, 0, frame, spp, dst, &t)
        .expect("gpu warp");

    assert_eq!(
        gpu.covered, cpu.covered,
        "coverage must match the CPU twin exactly for an edge-crossing tile"
    );
    assert_eq!(
        gpu.tile.samples, cpu.tile.samples,
        "an integer translation must be bit-identical to the CPU twin"
    );
}

#[test]
fn out_of_footprint_matches_cpu() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let stack = open_stack();
    let (width, height) = stack.dimensions();
    let frame = (width, height);
    let spp = stack.header(0).samples_per_pixel;
    let backend = gpu_backend().expect("gpu backend");

    // The edge-crossing tile again: the CPU twin's uncovered value (0) must
    // match exactly on every pixel the CPU twin itself reports uncovered.
    let t = Transform::translation(50.0, 0.0);
    let dst = Rect::new(400, 200, 96, 32);
    let cpu =
        focusforge_core::align::warp::warp_tile(&stack, 0, frame, spp, dst, &t).expect("cpu warp");
    let gpu = backend
        .warp_tile(&stack, 0, frame, spp, dst, &t)
        .expect("gpu warp");
    for (i, &covered) in cpu.covered.iter().enumerate() {
        if covered {
            continue;
        }
        assert!(
            !gpu.covered[i],
            "pixel {i} is uncovered on the CPU side and must be uncovered on the GPU side too"
        );
        for c in 0..spp as usize {
            assert_eq!(
                gpu.tile.samples[i * spp as usize + c],
                cpu.tile.samples[i * spp as usize + c],
                "the out-of-footprint value at pixel {i} channel {c} must match the CPU twin"
            );
        }
    }

    // A destination rect that pulls entirely from outside the frame: no read
    // attempted, all pixels uncovered -- mirrors the CPU twin's own
    // out-of-frame test.
    let counting = CountingReader {
        inner: &stack,
        calls: AtomicUsize::new(0),
    };
    let far_outside = Rect::new(0, 0, 32, 32);
    let t_far = Transform::translation(600.0, 0.0);
    let warped_outside = backend
        .warp_tile(&counting, 0, frame, spp, far_outside, &t_far)
        .expect("entirely-outside warp must not error");
    assert!(warped_outside.covered.iter().all(|&c| !c));
    assert!(warped_outside.tile.samples.iter().all(|&s| s == 0));
    assert_eq!(
        counting.calls.load(Ordering::SeqCst),
        0,
        "an entirely-outside destination rect must not read anything"
    );
}

#[test]
fn projective_transform_matches_cpu() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    // w = 1 + 0.001*x, not exactly 1 anywhere in either destination rect
    // below, so the divide is genuinely exercised.
    let t = Transform::projective([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.001, 0.0, 1.0]]);

    let width = 64u32;
    let height = 64u32;
    let mut samples = vec![0u16; (width * height) as usize];
    for y in 0..height {
        for x in 0..width {
            samples[(y * width + x) as usize] = (x as u16).wrapping_mul(200) ^ (y as u16);
        }
    }
    let src = Tile {
        rect: Rect::new(0, 0, width, height),
        samples_per_pixel: 1,
        samples,
    };
    let pipelines = WarpPipelines::new();

    for dst in [Rect::new(20, 20, 4, 4), Rect::new(8, 8, 40, 40)] {
        let cpu = warp_from_tile(&src, (width, height), dst, &t).expect("cpu projective warp");
        let gpu = warp_from_tile_gpu(shared, &pipelines, &src, (width, height), dst, &t)
            .expect("gpu projective warp");

        assert_eq!(
            gpu.covered, cpu.covered,
            "coverage must match the CPU twin exactly for {dst:?}"
        );
        let (worst, worst_index) = worst_delta(&gpu.tile.samples, &cpu.tile.samples);
        println!("projective parity ({dst:?}): worst |delta|={worst} at index {worst_index}");
        assert!(
            worst <= 1,
            "projective parity exceeded 1 LSB at {dst:?}: worst={worst} at index {worst_index}"
        );
    }
}

#[test]
fn vanishing_w_matches_cpu() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    // w = 1 - x: column dx=0 (x=0) has w=1 (covered), dx>=1 crosses the
    // horizon. Must go
    // through `warp_from_tile_gpu`, not `warp_tile_gpu`:
    // `source_footprint` rejects the whole rect with `HorizonCrossesRect`
    // if any *corner* is refused, so only the tile-in-hand entry point
    // exercises a per-pixel `w`-vanishing case.
    let t = Transform::projective([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [-1.0, 0.0, 1.0]]);
    let width = 8u32;
    let height = 8u32;
    let mut samples = vec![0u16; (width * height) as usize];
    for y in 0..height {
        for x in 0..width {
            samples[(y * width + x) as usize] = (x as u16) * 1000 + y as u16;
        }
    }
    let src = Tile {
        rect: Rect::new(0, 0, width, height),
        samples_per_pixel: 1,
        samples,
    };
    let frame = (100u32, 100u32);
    let dst = Rect::new(0, 0, 4, 4);
    let pipelines = WarpPipelines::new();

    let cpu = warp_from_tile(&src, frame, dst, &t).expect("cpu vanishing-w warp");
    let gpu =
        warp_from_tile_gpu(shared, &pipelines, &src, frame, dst, &t).expect("gpu vanishing-w warp");

    assert_eq!(gpu.covered, cpu.covered);
    assert_eq!(gpu.tile.samples, cpu.tile.samples);
}

#[test]
fn source_too_small_matches_cpu() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    // Also via `warp_from_tile_gpu`: through the reader-driven path the
    // read rect is already grown by `KERNEL_RADIUS` and clamped to the
    // frame, so the tap window always fits and this error is unreachable
    // by construction there.
    let src = Tile {
        rect: Rect::new(5, 5, 1, 1),
        samples_per_pixel: 1,
        samples: vec![1000],
    };
    let dst = Rect::new(5, 5, 1, 1);
    let t = Transform::identity();
    let frame = (100u32, 100u32);
    let pipelines = WarpPipelines::new();

    let cpu_err = warp_from_tile(&src, frame, dst, &t)
        .expect_err("a source tile with no kernel margin must be refused");
    let gpu_err = warp_from_tile_gpu(shared, &pipelines, &src, frame, dst, &t)
        .expect_err("the GPU twin must refuse the same geometry");

    match (cpu_err, gpu_err) {
        (
            AlignError::SourceTileTooSmall {
                needed: cpu_needed,
                have: cpu_have,
            },
            AlignError::SourceTileTooSmall {
                needed: gpu_needed,
                have: gpu_have,
            },
        ) => {
            assert_eq!(cpu_needed, gpu_needed);
            assert_eq!(cpu_have, gpu_have);
        }
        other => panic!("expected SourceTileTooSmall on both sides, got {other:?}"),
    }
}

#[test]
fn far_origin_coordinate_matches_cpu() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    // The gradient regime named in `crates/core/src/align/warp.rs`'s module
    // doc: a hard horizontal
    // edge at frame coordinates near 8192 px, where `ulp(8192.0f32)` against
    // a 1117 LSB/px neighbour delta is already ~1 LSB of coordinate-rounding
    // error -- the regime the 512 px fixture cannot reach.
    const DELTA_PER_PIXEL: i64 = 1117;
    let tile_origin_x = 8176u32; // 8192 - 16
    let width = 32u32;
    let mut samples = vec![0u16; width as usize];
    for (i, s) in samples.iter_mut().enumerate() {
        *s = (i as i64 * DELTA_PER_PIXEL).clamp(0, 65535) as u16;
    }
    let src = Tile {
        rect: Rect::new(tile_origin_x, 0, width, 1),
        samples_per_pixel: 1,
        samples,
    };
    let frame = (tile_origin_x + width + 16, 1);
    let dst = Rect::new(8192, 0, 1, 1);
    let t = Transform::translation(0.00045, 0.0);
    let pipelines = WarpPipelines::new();

    let cpu = warp_from_tile(&src, frame, dst, &t).expect("cpu far-origin warp");
    let gpu =
        warp_from_tile_gpu(shared, &pipelines, &src, frame, dst, &t).expect("gpu far-origin warp");

    let delta = (i32::from(gpu.tile.samples[0]) - i32::from(cpu.tile.samples[0])).abs();
    println!("far-origin coordinate parity: worst |delta|={delta}");
    assert!(
        delta <= 1,
        "far-origin coordinate parity exceeded 1 LSB: delta={delta}"
    );
}

/// Full-range noise at frame position `(x, y)`: neighbours differ by up to the
/// whole 16-bit range, so a coordinate error shows in the sample.
fn noise(x: u32, y: u32) -> u16 {
    ((x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503)).wrapping_mul(2_246_822_519) >> 16)
        as u16
}

/// A single-channel noise frame served as `f32`. The column it names holds 1e38,
/// so a tap that reads it shows even at a weight of 1e-19.
struct NoiseF32(Option<u32>);

impl TileReader for NoiseF32 {
    fn read_plain(&self, _: usize, _: Rect, _: &mut [u16]) -> Result<(), AlgorithmError> {
        unreachable!("the f32 paths read f32")
    }

    fn sample_format(&self) -> SampleFormat {
        SampleFormat::F32
    }

    fn read_plain_f32(&self, _: usize, rect: Rect, out: &mut [f32]) -> Result<(), AlgorithmError> {
        for (i, s) in out.iter_mut().enumerate() {
            let i = i as u32;
            let (x, y) = (rect.x + i % rect.width, rect.y + i / rect.width);
            *s = if self.0 == Some(x) {
                1e38
            } else {
                f32::from(noise(x, y))
            };
        }
        Ok(())
    }
}

/// Warps `dst` out of the noise tile covering exactly its source footprint, on
/// both twins, and asserts equal coverage and at most 1 LSB.
fn assert_noise_warp_matches_cpu(frame: (u32, u32), dst: Rect, t: &Transform) -> Rect {
    let shared = shared_device_or_skip().expect("gpu device");
    let read = match t.source_footprint(dst, frame).expect("footprint") {
        SourceFootprint::Covers { read, .. } => read,
        other => panic!("expected a covering footprint, got {other:?}"),
    };
    let src = Tile {
        rect: read,
        samples_per_pixel: 1,
        samples: (0..read.height)
            .flat_map(|y| (0..read.width).map(move |x| noise(read.x + x, read.y + y)))
            .collect(),
    };
    let cpu = warp_from_tile(&src, frame, dst, t).expect("cpu warp");
    let gpu =
        warp_from_tile_gpu(shared, &WarpPipelines::new(), &src, frame, dst, t).expect("gpu warp");

    assert_eq!(gpu.covered, cpu.covered, "{dst:?}: coverage");
    assert!(cpu.covered.iter().all(|&c| c), "{dst:?}: all covered");
    let (worst, at) = worst_delta(&gpu.tile.samples, &cpu.tile.samples);
    println!("noise warp {dst:?}: worst |delta|={worst} at sample index {at}");
    assert!(worst <= 1, "{dst:?}: worst={worst} at index {at}");
    read
}

/// [`assert_noise_warp_matches_cpu`] through the `f32` entry points: equal
/// coverage and at most 1.0 apart.
fn assert_noise_f32_warp_matches_cpu(
    reader: &NoiseF32,
    frame: (u32, u32),
    dst: Rect,
    t: &Transform,
) {
    let shared = shared_device_or_skip().expect("gpu device");
    let (cpu, cpu_covered) =
        warp_tile_samples::<f32>(reader, 0, frame, 1, dst, t).expect("cpu f32 warp");
    let (gpu, gpu_covered) =
        warp_tile_f32_gpu(shared, &WarpPipelines::new(), reader, 0, frame, 1, dst, t)
            .expect("gpu f32 warp");
    assert_eq!(gpu_covered, cpu_covered, "{dst:?}: f32 coverage");
    let worst = gpu
        .iter()
        .zip(&cpu)
        .map(|(g, c)| (g - c).abs())
        .max_by(f32::total_cmp)
        .expect("a non-empty destination");
    println!("noise f32 warp {dst:?}: worst |delta|={worst}");
    assert!(worst <= 1.0, "{dst:?}: f32 worst={worst}");
}

#[test]
fn similarity_at_a_50000_px_origin_matches_cpu() {
    if shared_device_or_skip().is_none() {
        return;
    }
    let frame = (50_000, 64);
    let dst = Rect::new(47_936, 8, 2048, 16);
    let t = Transform::similarity(0.97, 0.01, 1450.0, -470.0);
    assert_noise_warp_matches_cpu(frame, dst, &t);
    assert_noise_f32_warp_matches_cpu(&NoiseF32(None), frame, dst, &t);
}

/// The kernel runs one invocation per packed word, so 2944 x 2943 at one
/// sample per pixel is 4.33 M invocations: two rows of the folded dispatch,
/// where one row holds 4.19 M. The similarity uploads one record per row, the
/// projective transform one per pixel (104 MB).
#[test]
fn warp_spanning_several_dispatch_rows_matches_cpu() {
    if shared_device_or_skip().is_none() {
        return;
    }
    let frame = (3200, 3200);
    let dst = Rect::new(128, 128, 2944, 2943);
    let similarity = Transform::similarity(1.0, 0.004, 5.0, -3.0);
    let projective = Transform::projective([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.00001, 0.0, 1.0]]);
    for t in [similarity, projective] {
        assert_noise_warp_matches_cpu(frame, dst, &t);
    }
}

/// A column step of `1 - 2^-49` is 1 in the kernel's 47 fraction bits, so the
/// kernel lands just past each integer the CPU twin stays just below, and the
/// last column's outermost tap falls past a source rect that is exactly the
/// footprint. No tap inside that rect reads its first column.
#[test]
fn near_integer_translation_reads_inside_a_minimal_source_rect() {
    if shared_device_or_skip().is_none() {
        return;
    }
    let frame = (100, 100);
    let dst = Rect::new(20, 20, 32, 8);
    let t = Transform::similarity(1.0 - 2f64.powi(-49), 0.0, 3.0 + 2f64.powi(-45), 0.5);
    let read = assert_noise_warp_matches_cpu(frame, dst, &t);
    assert_eq!(
        (read.x, read.x + read.width - 1),
        (20, 55),
        "the footprint's columns"
    );
    assert_noise_f32_warp_matches_cpu(&NoiseF32(Some(read.x)), frame, dst, &t);
}

const TILE_LEVELS: u32 = 3;

/// Frame 0 identity, every other frame a distinct whole-pixel translation,
/// which both warps reproduce bit for bit, so the fused tiles differ only by
/// the fusion's own parity. `outside` names one frame moved wholly off the
/// 512 px frame.
fn integer_translations(frame_count: usize, outside: Option<usize>) -> Vec<Transform> {
    (0..frame_count)
        .map(|frame| match frame {
            0 => Transform::identity(),
            f if Some(f) == outside => Transform::translation(2000.0, 0.0),
            f => Transform::translation(f as f64, -(f as f64)),
        })
        .collect()
}

fn laplacian_cfg() -> ParamValues {
    let mut cfg = ParamValues::new();
    cfg.insert(
        "levels".to_string(),
        ParamValue::Int(i64::from(TILE_LEVELS)),
    );
    cfg
}

/// Fuses `rect` of `reader`'s `frame`-sized frames through the GPU's
/// warp-and-fuse tile and through the CPU twin over the same warped frames,
/// and asserts the parity contract.
fn assert_warped_tile_matches_cpu(
    label: &str,
    reader: &dyn TileReader,
    frame: (u32, u32),
    spp: u32,
    transforms: &[Transform],
    rect: Rect,
) {
    let warping = WarpingReader::new(reader, frame, spp, transforms.to_vec());
    let ctx = TileCtx::on_demand(rect, transforms.len(), spp, &warping);
    let cpu = Laplacian.fuse(&ctx, &laplacian_cfg()).expect("cpu fuse");
    let gpu = gpu_backend()
        .expect("gpu backend")
        .warp_fuse_tile(
            reader,
            frame,
            &TransformSlots::from(transforms),
            rect,
            rect,
            spp,
            FuseMethod::Laplacian {
                levels: TILE_LEVELS,
                range_projection: None,
            },
        )
        .expect("gpu fuse");

    let frames: Vec<Vec<u16>> = (0..transforms.len())
        .map(|frame| {
            let mut samples = vec![0u16; rect.width as usize * rect.height as usize * spp as usize];
            warping
                .read(ReadReq::plain(frame, rect), ReadBuf::U16(&mut samples))
                .expect("read the warped frame");
            samples
        })
        .collect();
    let frames: Vec<&[u16]> = frames.iter().map(Vec::as_slice).collect();
    assert_matches_cpu_outside_near_ties(label, &cpu, &gpu, &frames, rect, spp, TILE_LEVELS);
}

/// A canvas wider than the fixture's 512 px repetition, three distinct
/// frames, and the tile side this adapter plans for an aligned Laplacian
/// over it.
fn planned_canvas() -> (MemStack<u16>, u32) {
    const CANVAS: u32 = 6144;
    let canvas = repeating_mantis(&[0, 2, 5], CANVAS, CANVAS);
    let backend = gpu_backend().expect("gpu backend");
    let mut options = TileSchedulerOptions::new(
        std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("warped_planned_side"),
    );
    options.budget = HostBudget::explicit(20 << 30);
    options.apply_support(Laplacian.tile_support(&laplacian_cfg()));
    let planned = plan_tile_size(
        &options,
        None,
        &canvas,
        (CANVAS, CANVAS),
        canvas.spp,
        true,
        Some((
            backend,
            FuseMethod::Laplacian {
                levels: TILE_LEVELS,
                range_projection: None,
            },
        )),
    );
    println!("planned warped Laplacian tile side: {} px", planned.size);
    assert!(
        planned.size > 512,
        "the planned side must exceed the fixture's 512 px repetition, got {}",
        planned.size
    );
    (canvas, planned.size)
}

/// A warped tile at the side the planner picks on this adapter, over a canvas
/// whose content repeats every 512 px, matches the CPU twin.
#[test]
fn warped_tile_at_the_planned_device_size_matches_cpu() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let (canvas, side) = planned_canvas();
    let rect = Rect::new(128, 128, side, side);
    assert_warped_tile_matches_cpu(
        "planned side",
        &canvas,
        (canvas.width, canvas.height),
        canvas.spp,
        &integer_translations(canvas.frames.len(), None),
        rect,
    );
}

/// The same side with the rect ending at the canvas's right and bottom edge
/// and two frames translated partly outside it: the device coverage equals
/// the CPU's frame for frame, and the fused tile matches.
#[test]
fn warped_tile_ending_at_the_frame_edge_matches_cpu() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let (canvas, side) = planned_canvas();
    let frame = (canvas.width, canvas.height);
    let rect = Rect::new(frame.0 - side, frame.1 - side, side, side);
    let transforms = vec![
        Transform::identity(),
        Transform::translation(1.0, 1.0),
        Transform::translation(40.0, 25.0),
    ];

    let backend = gpu_backend().expect("gpu backend");
    let (_, device_coverage) =
        device_warped_frames(backend, &canvas, frame, &transforms, canvas.spp, rect);
    let warping = WarpingReader::new(&canvas, frame, canvas.spp, transforms.clone());
    let mut uncovered = 0;
    for (index, device) in device_coverage.iter().enumerate() {
        let mut samples =
            vec![0u16; rect.width as usize * rect.height as usize * canvas.spp as usize];
        let cpu = warping
            .read(
                ReadReq::plain(index, rect).covered(),
                ReadBuf::U16(&mut samples),
            )
            .expect("read the warped frame")
            .filter(|covered| covered.contains(&false));
        assert_eq!(
            device, &cpu,
            "frame {index}: the device coverage must equal the CPU twin's"
        );
        uncovered += usize::from(cpu.is_some());
    }
    assert_eq!(
        uncovered, 2,
        "both translated frames leave pixels uncovered"
    );

    assert_warped_tile_matches_cpu("frame edge", &canvas, frame, canvas.spp, &transforms, rect);
}

/// A frame whose footprint lies outside the frame, between covered frames of
/// one tile, contributes nothing: the tile equals the CPU twin's, so the
/// buffers the covered frames left behind never reach the result.
#[test]
fn outside_frame_after_a_covered_frame_matches_cpu() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let stack = open_stack();
    let rect = Rect::new(128, 128, 200, 200);
    let transforms = integer_translations(4, Some(2));
    let frame = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    assert_warped_tile_matches_cpu(
        "outside after covered",
        &stack,
        frame,
        spp,
        &transforms,
        rect,
    );
}

/// Fails the read of one frame, serves every other from `inner`.
struct FailingAt<'a> {
    inner: &'a TiffStack,
    frame: usize,
}

impl TileReader for FailingAt<'_> {
    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        if frame == self.frame {
            return Err(AlgorithmError::Failed {
                algorithm: "test-reader".to_string(),
                detail: "injected read failure".to_string(),
            });
        }
        self.inner
            .read_tile_into(frame, rect, out)
            .map_err(AlgorithmError::from)
    }
}

/// A reader failing at frame 2 of a warped tile returns its read error, and
/// the next tile on the same backend is the CPU twin's.
#[test]
fn a_frame_failing_mid_tile_leaves_the_next_tile_correct() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let stack = open_stack();
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let transforms = integer_translations(stack.len(), None);
    let rect = Rect::new(128, 128, 200, 200);
    let backend = gpu_backend().expect("gpu backend");

    let failing = FailingAt {
        inner: &stack,
        frame: 2,
    };
    let err = backend
        .warp_fuse_tile(
            &failing,
            (width, height),
            &TransformSlots::from(transforms.as_slice()),
            rect,
            rect,
            spp,
            FuseMethod::Laplacian {
                levels: TILE_LEVELS,
                range_projection: None,
            },
        )
        .expect_err("a reader failing at frame 2 must fail the tile");
    assert!(
        err.to_string().contains("injected read failure"),
        "the tile must return the reader's error, got: {err}"
    );

    assert_warped_tile_matches_cpu(
        "after a failed tile",
        &stack,
        (width, height),
        spp,
        &transforms,
        rect,
    );
}
