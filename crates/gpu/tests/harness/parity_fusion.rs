// SPDX-License-Identifier: GPL-3.0-only

//! Per-kernel and whole-tile parity between `crates/gpu`'s WGSL fusion
//! kernels and their `crates/core` rayon twins, over `fixtures/mantis-512`,
//! at both the golden geometry (`TilePlan::new(512,512,448,5)`, tile 0 --
//! every read rect there clamps to the frame border, so it is also the
//! overlap-edge case) and a true-interior geometry
//! (`TilePlan::new(512,512,200,3)`, tile 5), both derived from
//! `TilePlan::new` rather than guessed.

use focusforge_core::algorithm::{
    ReadBuf, ReadReq, StackAlgorithm, TileCtx, TileOutput, TileReader,
};
use focusforge_core::align::{Transform, WarpingReader};
use focusforge_core::display::{heat8, heat16};
use focusforge_core::fuse::laplacian::{EligibleMasks, Laplacian, score_plane, score_radius};
use focusforge_core::fuse::pyramid::{self, Plane};
use focusforge_core::gpu::TileBackend;
use focusforge_core::io::TiffStack;
use focusforge_core::params::{ParamValue, ParamValues};
use focusforge_core::test_algorithms::MemStack;
use focusforge_core::tile::{Rect, Tile};
use focusforge_core::zmap::NO_SOURCE;
use focusforge_gpu::fuse::{
    FusionPipelines, TileBatch, convert, fuse_tile_gpu, pyramid as gpu_pyramid, select,
};
use focusforge_gpu::harness::gpu_backend;
use focusforge_gpu::pack::{packed_len, unpack_samples};
use focusforge_gpu::transfer::{create_storage_buffer, download_buffer, download_f32, upload_f32};

use crate::common::{
    NEAR_TIE_REL, assert_matches_cpu_outside_near_ties, open_stack, repeating_mantis, worst_delta,
};

fn read_tile(stack: &TiffStack, frame: usize, rect: Rect, spp: u32) -> Tile {
    let mut samples = vec![0u16; (rect.width * rect.height * spp) as usize];
    stack
        .read(ReadReq::plain(frame, rect), ReadBuf::U16(&mut samples))
        .expect("read fixture tile");
    Tile {
        rect,
        samples_per_pixel: spp,
        samples,
    }
}

/// The sample slices of `tiles`, one per frame.
fn tile_samples(tiles: &[Tile]) -> Vec<&[u16]> {
    tiles.iter().map(|t| t.samples.as_slice()).collect()
}

fn read_all_frames(stack: &TiffStack, rect: Rect, spp: u32) -> Vec<Tile> {
    (0..stack.len())
        .map(|f| read_tile(stack, f, rect, spp))
        .collect()
}

/// Uploads `plane`'s `f32` data through [`upload_f32`], mirroring what
/// [`focusforge_gpu::fuse::convert::plane_from_u16`] would have produced --
/// used by the per-kernel tests below that exercise one kernel in
/// isolation, without also depending on the conversion kernel's own
/// correctness.
fn upload_plane_f32(device: &wgpu::Device, queue: &wgpu::Queue, plane: &Plane) -> wgpu::Buffer {
    upload_f32(device, queue, plane.data()).expect("the upload fits the device")
}

#[test]
fn plane_conversion_matches_cpu() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let device = shared.device();
    let queue = shared.queue();
    let pipelines = FusionPipelines::new();

    let stack = open_stack();
    let spp = stack.header(0).samples_per_pixel;
    // 201x137 on frame 03: odd sample count, exercising the packed-`u32`
    // tail on the conversion path too.
    let rect = Rect::new(50, 50, 201, 137);
    let tile = read_tile(&stack, 3, rect, spp);
    let sample_count = tile.samples.len();
    let word_count = (packed_len(sample_count) / 4) as u32;

    let packed = focusforge_gpu::pack::pack_samples(&tile.samples);
    let packed_buffer = create_storage_buffer(device, packed.len() as u64, "test-fuse-packed-in");
    queue.write_buffer(&packed_buffer, 0, &packed);

    let mut batch = focusforge_gpu::fuse::TileBatch::new(device, queue);
    let f32_buffer = convert::plane_from_u16(
        &mut batch,
        &pipelines,
        &packed_buffer,
        word_count,
        sample_count as u32,
    );
    batch.submit();
    let gpu_f32 = download_f32(device, queue, &f32_buffer, sample_count).expect("download_f32");

    let cpu_plane =
        Plane::from_u16(&tile.samples, rect.width, rect.height, spp).expect("cpu from_u16");
    assert_eq!(
        gpu_f32,
        cpu_plane.data(),
        "plane_from_u16 must be bit-identical to Plane::from_u16"
    );

    let packed_out = convert::plane_to_u16(
        device,
        queue,
        &pipelines,
        &f32_buffer,
        word_count,
        sample_count as u32,
    );
    let out_bytes = download_buffer(device, queue, &packed_out, (word_count as u64) * 4)
        .expect("download_buffer");
    let gpu_u16 = unpack_samples(&out_bytes, sample_count);
    assert_eq!(
        gpu_u16,
        cpu_plane.to_u16(),
        "plane_to_u16 must be bit-identical to Plane::to_u16_into"
    );
}

#[test]
fn gaussian_reduce_matches_cpu() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let device = shared.device();
    let queue = shared.queue();
    let pipelines = FusionPipelines::new();

    let stack = open_stack();
    let spp = stack.header(0).samples_per_pixel;

    // An even and an odd source extent, so both the `ceil`-halving and the
    // clamp-to-edge tail are exercised.
    for &(width, height) in &[(200u32, 136u32), (201u32, 137u32)] {
        let rect = Rect::new(50, 50, width, height);
        let tile = read_tile(&stack, 3, rect, spp);
        let cpu_plane = Plane::from_u16(&tile.samples, width, height, spp).expect("from_u16");

        // The first level reads integer samples; the next two read the
        // previous reduce's fractional output, where the 6/16 product is
        // inexact and a fused multiply-add would round differently.
        let mut input = cpu_plane;
        for level in 0..3 {
            let cpu_reduced = pyramid::reduce(&input);

            let src_buffer = upload_plane_f32(device, queue, &input);
            let mut batch = TileBatch::new(device, queue);
            let (gpu_buffer, out_width, out_height) = gpu_pyramid::reduce(
                &mut batch,
                &pipelines,
                &src_buffer,
                input.width(),
                input.height(),
                spp,
            );
            batch.submit();
            assert_eq!(out_width, cpu_reduced.width());
            assert_eq!(out_height, cpu_reduced.height());
            let gpu_data = download_f32(device, queue, &gpu_buffer, cpu_reduced.data().len())
                .expect("download_f32");

            let differing = gpu_data
                .iter()
                .zip(cpu_reduced.data())
                .filter(|(g, c)| g.to_bits() != c.to_bits())
                .count();
            assert_eq!(
                differing,
                0,
                "reduce must be bit-identical to pyramid::reduce from level {level} to {} at {width}x{height}: {differing} of {} values differ",
                level + 1,
                gpu_data.len()
            );
            input = cpu_reduced;
        }
    }
}

#[test]
fn laplacian_expand_matches_cpu() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let device = shared.device();
    let queue = shared.queue();
    let pipelines = FusionPipelines::new();

    let stack = open_stack();
    let spp = stack.header(0).samples_per_pixel;

    let expand_matches = |source: &Plane, out_width: u32, out_height: u32, what: &str| {
        let cpu_expanded = pyramid::expand(source, out_width, out_height);
        let src_buffer = upload_plane_f32(device, queue, source);
        let mut batch = TileBatch::new(device, queue);
        let gpu_buffer = gpu_pyramid::expand(
            &mut batch,
            &pipelines,
            &src_buffer,
            source.width(),
            source.height(),
            spp,
            out_width,
            out_height,
        );
        batch.submit();
        let gpu_data = download_f32(device, queue, &gpu_buffer, cpu_expanded.data().len())
            .expect("download_f32");
        let cpu_data = cpu_expanded.data();
        assert_eq!(gpu_data.len(), cpu_data.len());
        let differing = gpu_data
            .iter()
            .zip(cpu_data)
            .enumerate()
            .filter(|(_, (g, c))| g != c)
            .collect::<Vec<_>>();
        assert!(
            differing.is_empty(),
            "expand must be bit-identical to pyramid::expand {what}: {} of {} samples differ, first at {} (gpu {}, cpu {})",
            differing.len(),
            cpu_data.len(),
            differing[0].0,
            differing[0].1.0,
            differing[0].1.1,
        );
    };

    // Source 101x69 (itself a `ceil`-halved size), target 201x137 -- **not**
    // `2 * src` (202x138), the ambiguity `pyramid::expand`'s doc names.
    let rect = Rect::new(50, 50, 101, 69);
    let tile = read_tile(&stack, 3, rect, spp);
    let integer = Plane::from_u16(&tile.samples, 101, 69, spp).expect("from_u16");
    expand_matches(
        &integer,
        201,
        137,
        "on integer samples at explicit non-2x target dims",
    );

    // A reduce output carries fractional samples with a full mantissa, on
    // which `0.75 * mid` rounds: a device that fuses the product into the sum
    // differs here and not on integers.
    let rect = Rect::new(50, 50, 205, 141);
    let tile = read_tile(&stack, 3, rect, spp);
    let full = Plane::from_u16(&tile.samples, 205, 141, spp).expect("from_u16");
    let fractional = pyramid::reduce(&full);
    assert_eq!((fractional.width(), fractional.height()), (103, 71));
    expand_matches(&fractional, 205, 141, "on a reduce output at an odd size");
}

#[test]
fn score_plane_matches_cpu() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let device = shared.device();
    let queue = shared.queue();
    let pipelines = FusionPipelines::new();

    let stack = open_stack();
    let spp = stack.header(0).samples_per_pixel;
    let levels = 5u32;
    let rect = Rect::new(0, 0, 352, 352);
    let tile = read_tile(&stack, 3, rect, spp);
    let pyr = pyramid::build(&tile.samples, rect.width, rect.height, spp, levels).expect("build");
    let level0 = &pyr.levels()[0];
    let radius = score_radius(levels, 0);
    assert_eq!(radius, 6, "score_radius(5, 0) must be 6");

    let cpu_scores = score_plane(level0, radius);

    let level_buffer =
        upload_f32(device, queue, level0.data()).expect("the upload fits the device");
    let mut batch = TileBatch::new(device, queue);
    let gpu_scores_buffer = select::score(
        &mut batch,
        &pipelines,
        &level_buffer,
        level0.width(),
        level0.height(),
        level0.samples_per_pixel(),
        radius,
    );
    batch.submit();
    let gpu_scores =
        download_f32(device, queue, &gpu_scores_buffer, cpu_scores.len()).expect("download_f32");

    // The kernel sums in `f32` (error up to 68 * 2^-24 relative); `score_plane` sums in
    // fixed point (error up to (2r+1)^2 * spp * 2^-21 absolute).
    let side = f64::from(2 * radius + 1);
    let quantization = side * side * f64::from(level0.samples_per_pixel()) * 2f64.powi(-21);
    for (pixel, (&gpu, &cpu)) in gpu_scores.iter().zip(&cpu_scores).enumerate() {
        let gap = (f64::from(gpu) - f64::from(cpu)).abs();
        assert!(
            gap <= quantization + f64::from(cpu) * 2.0 * 68.0 * 2f64.powi(-24),
            "pixel {pixel}: gpu {gpu} against score_plane {cpu}"
        );
    }
}

/// One whole-tile fusion comparison: the CPU result
/// (`Laplacian::fuse(&TileCtx::new(rect, &tiles), cfg)`) against the GPU
/// result (`fuse_tile_gpu`), both at the same `(rect, levels)`.
struct Comparison {
    cpu: TileOutput<u16>,
    gpu: TileOutput<u16>,
    tiles: Vec<Tile>,
    rect: Rect,
    spp: u32,
    levels: u32,
}

fn run_comparison(rect: Rect, levels: u32) -> Comparison {
    let stack = open_stack();
    let spp = stack.header(0).samples_per_pixel;
    let frame_count = stack.len();
    let tiles = read_all_frames(&stack, rect, spp);

    let ctx = TileCtx::new(rect, &tiles);
    let mut cfg = ParamValues::new();
    cfg.insert("levels".to_string(), ParamValue::Int(levels as i64));
    let cpu = Laplacian.fuse(&ctx, &cfg).expect("cpu fuse");

    let shared = focusforge_gpu::device::shared_device().expect("gpu device");
    let gpu = fuse_tile_gpu(
        shared,
        &stack,
        &FusionPipelines::new(),
        frame_count,
        rect,
        spp,
        levels,
        &[],
    )
    .expect("gpu fuse_tile_gpu");

    Comparison {
        cpu,
        gpu,
        tiles,
        rect,
        spp,
        levels,
    }
}

impl Comparison {
    /// Every composite sample within 1 LSB, and a Z-Map equal to the CPU's
    /// except at proven near-ties between the two best frames.
    fn assert_within_one_lsb_and_zmap_near_ties(&self, label: &str) {
        let (worst, worst_index) = worst_delta(&self.gpu.tile.samples, &self.cpu.tile.samples);
        println!("{label} composite parity: worst |delta|={worst} at sample index {worst_index}");
        assert!(
            worst <= 1,
            "{label} composite parity exceeded 1 LSB: worst={worst} at index {worst_index}"
        );
        assert_matches_cpu_outside_near_ties(
            label,
            &self.cpu,
            &self.gpu,
            &tile_samples(&self.tiles),
            self.rect,
            self.spp,
            self.levels,
        );
    }
}

#[test]
fn overlap_edge_tile_matches_cpu() {
    let Some(_shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    // TilePlan::new(512,512,448,5) tile 0: read rect (0,0,352,352) --
    // every read rect at this geometry clamps to the frame border.
    let rect = Rect::new(0, 0, 352, 352);
    run_comparison(rect, 5).assert_within_one_lsb_and_zmap_near_ties("overlap-edge");
}

/// The first `count` frames of `reader` over `rect`, as CPU tiles, with each
/// frame's coverage mask (`None` where every pixel is covered).
fn read_in_memory_tiles(
    reader: &dyn TileReader,
    count: usize,
    rect: Rect,
    spp: u32,
) -> (Vec<Tile>, Vec<Option<Vec<bool>>>) {
    (0..count)
        .map(|frame| {
            let mut samples = vec![0u16; (rect.width * rect.height * spp) as usize];
            let covered = reader
                .read(
                    ReadReq::plain(frame, rect).covered(),
                    ReadBuf::U16(&mut samples),
                )
                .expect("read tile");
            let tile = Tile {
                rect,
                samples_per_pixel: spp,
                samples,
            };
            (tile, covered)
        })
        .unzip()
}

/// Every sample of `out` equals its channel's constant.
fn assert_constant_output(out: &TileOutput, triple: [u16; 3], context: &str) {
    for (i, &sample) in out.tile.samples.iter().enumerate() {
        assert_eq!(sample, triple[i % 3], "{context}: sample {i}");
    }
}

const CONSTANT_TRIPLES: [[u16; 3]; 3] = [[40001; 3], [39835, 49858, 60138], [73, 3073, 5001]];

/// 999 frames of one constant triple on a 128x128 canvas.
fn constant_frames(triple: [u16; 3]) -> MemStack<u16> {
    let (width, height, count) = (128u32, 128u32, 999usize);
    let samples: Vec<u16> = triple
        .iter()
        .copied()
        .cycle()
        .take((width * height * 3) as usize)
        .collect();
    MemStack::new(width, height, 3, vec![samples; count])
}

#[test]
fn residual_large_n_constant_stacks_export_the_constant() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let rect = Rect::new(0, 0, 128, 128);
    let (levels, spp) = (5u32, 3u32);
    let pipelines = FusionPipelines::new();
    // Frame 0 is unmasked and every odd frame excludes the left 16 columns, so
    // the eligible count differs between residual pixels.
    let uncovered_left = Some(
        (0..128u32)
            .flat_map(|_| (0..128u32).map(|x| x >= 16))
            .collect::<Vec<bool>>(),
    );
    let coverage: Vec<Option<Vec<bool>>> = (0..999)
        .map(|f| {
            if f % 2 == 1 {
                uncovered_left.clone()
            } else {
                Some(vec![true; 128 * 128])
            }
        })
        .collect();
    for triple in CONSTANT_TRIPLES {
        let reader = constant_frames(triple);
        let unmasked = fuse_tile_gpu(shared, &reader, &pipelines, 999, rect, spp, levels, &[])
            .expect("gpu fuse_tile_gpu");
        assert_constant_output(&unmasked, triple, &format!("{triple:?} unmasked"));
        let masked = fuse_tile_gpu(
            shared, &reader, &pipelines, 999, rect, spp, levels, &coverage,
        )
        .expect("gpu fuse_tile_gpu");
        assert_constant_output(&masked, triple, &format!("{triple:?} masked"));
    }
}

#[test]
fn residual_large_n_matches_cpu() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let (spp, levels) = (3u32, 5u32);
    let rect = Rect::new(0, 0, 128, 128);
    let sources: Vec<usize> = (0..999).map(|i| i % 8).collect();
    let reader = repeating_mantis(&sources, 128, 128);
    let (tiles, _) = read_in_memory_tiles(&reader, sources.len(), rect, spp);
    let mut cfg = ParamValues::new();
    cfg.insert("levels".to_string(), ParamValue::Int(i64::from(levels)));
    let cpu = Laplacian
        .fuse(&TileCtx::new(rect, &tiles), &cfg)
        .expect("cpu fuse");
    let gpu = fuse_tile_gpu(
        shared,
        &reader,
        &FusionPipelines::new(),
        sources.len(),
        rect,
        spp,
        levels,
        &[],
    )
    .expect("gpu fuse_tile_gpu");
    assert_matches_cpu_outside_near_ties(
        "large-n",
        &cpu,
        &gpu,
        &tile_samples(&tiles),
        rect,
        spp,
        levels,
    );
}

#[test]
fn tile_at_the_device_limit_matches_cpu() {
    let Some(_shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let backend = gpu_backend().expect("gpu backend");
    // The widest square read rect the device accepts, one row short so the
    // height is odd at the full-resolution level.
    let side = backend.max_tile_size(3);
    assert_laplace_fuse_matches_cpu("at-limit", Rect::new(0, 0, side, side - 1), 3);
}

/// 1792 x 1791 at 3 samples per pixel is 9.6 M invocations: three rows of the
/// folded dispatch, where one row holds 4.19 M.
#[test]
fn fuse_spanning_several_dispatch_rows_matches_cpu() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    assert_laplace_fuse_matches_cpu("several-rows", Rect::new(0, 0, 1792, 1791), 3);
}

/// Fuses two repeated mantis frames over `rect` on both twins and compares
/// them outside near ties.
fn assert_laplace_fuse_matches_cpu(label: &str, rect: Rect, spp: u32) {
    let shared = focusforge_gpu::device::shared_device_or_skip().expect("gpu device");
    let levels = 5;
    let reader = repeating_mantis(&[0, 2], rect.width, rect.height);
    let (tiles, _) = read_in_memory_tiles(&reader, 2, rect, spp);

    let mut cfg = ParamValues::new();
    cfg.insert("levels".to_string(), ParamValue::Int(i64::from(levels)));
    let cpu = Laplacian
        .fuse(&TileCtx::new(rect, &tiles), &cfg)
        .expect("cpu fuse");
    let gpu = fuse_tile_gpu(
        shared,
        &reader,
        &FusionPipelines::new(),
        2,
        rect,
        spp,
        levels,
        &[],
    )
    .unwrap_or_else(|err| panic!("{label}: gpu fuse_tile_gpu: {err}"));

    assert_matches_cpu_outside_near_ties(
        label,
        &cpu,
        &gpu,
        &tile_samples(&tiles),
        rect,
        spp,
        levels,
    );
}

#[test]
fn interior_tile_matches_cpu() {
    let Some(_shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    // TilePlan::new(512,512,200,3) tile 5: read rect (128,128,200,200) --
    // touches no frame border.
    let rect = Rect::new(128, 128, 200, 200);
    run_comparison(rect, 3).assert_within_one_lsb_and_zmap_near_ties("interior");
}

/// Frames 0, 2, 4, 5 and 7 of `mantis-512`, cropped to a non-square
/// `352x224` rect, with the coverage cases the eligibility rule has to
/// honour: frame 0 uncovered in a 20-column left band (so it cannot seed the
/// selection), frame 1 uncovered everywhere, frame 2 uncovered in a 20-column
/// right band, and a bottom-right block no frame covers.
fn masked_case() -> (MemStack<u16>, Rect, Vec<Option<Vec<bool>>>) {
    let (width, height) = (352u32, 224u32);
    let reader = repeating_mantis(&[0, 2, 4, 5, 7], width, height);
    let rect = Rect::new(0, 0, width, height);
    let mask = |uncovered: &dyn Fn(u32, u32) -> bool| -> Option<Vec<bool>> {
        Some(
            (0..height)
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .map(|(x, y)| !(uncovered(x, y) || x >= width - 40 && y >= height - 40))
                .collect(),
        )
    };
    let coverage = vec![
        mask(&|x, _| x < 20),
        mask(&|_, _| true),
        mask(&|x, _| x >= width - 20),
        mask(&|_, _| false),
        mask(&|_, _| false),
    ];
    (reader, rect, coverage)
}

#[test]
fn masked_fuse_matches_cpu() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let (reader, rect, coverage) = masked_case();
    let cpu =
        assert_masked_fuse_matches_cpu(shared, "masked", &reader, rect, reader.spp, 5, &coverage);
    let uncovered = cpu.zmap.iter().filter(|&&z| z == NO_SOURCE).count();
    assert!(
        uncovered > 0,
        "the corner block must leave pixels without a source"
    );
}

/// `mantis-512` behind a warp that leaves the bottom rows of every frame
/// uncovered, frame 0 included, fused over a 448x416 read rect that ends at
/// the frame's last row, so every level's cone reaches the uncovered rows.
#[test]
fn masked_fuse_matches_cpu_where_warp_leaves_bottom_rows_uncovered() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let stack = open_stack();
    let (frame, spp, frame_count) = (
        stack.dimensions(),
        stack.header(0).samples_per_pixel,
        stack.len(),
    );
    let transforms: Vec<Transform> = (0..frame_count)
        .map(|f| match f {
            0 => Transform::translation(0.0, 21.0),
            _ => Transform::similarity(1.005, 0.0075, 0.4, 13.75),
        })
        .collect();
    let reader = WarpingReader::new(&stack, frame, spp, transforms);
    let rect = Rect::new(32, frame.1 - 416, 448, 416);
    let (_, coverage) = read_in_memory_tiles(&reader, frame_count, rect, spp);
    let frame0 = coverage[0]
        .as_ref()
        .expect("the shifted frame 0 has uncovered pixels");
    let bottom = (rect.width * (rect.height - 34)) as usize;
    assert!(
        frame0[bottom..].iter().any(|&ok| !ok),
        "frame 0 must be uncovered within the bottom 34 rows"
    );
    assert!(
        frame0[..bottom].iter().all(|&ok| ok),
        "frame 0 must be covered above the bottom 34 rows"
    );
    assert_masked_fuse_matches_cpu(shared, "warp-masked", &reader, rect, spp, 5, &coverage);
}

/// `fuse_tile_gpu` against `Laplacian::fuse` on `reader`'s frames over `rect`
/// with `coverage`: the Z-Maps differ only at proven near-ties among the
/// frames eligible there, and every other sample is within 1 LSB. Returns the
/// CPU output.
fn assert_masked_fuse_matches_cpu(
    shared: &focusforge_gpu::device::SharedDevice,
    label: &str,
    reader: &dyn TileReader,
    rect: Rect,
    spp: u32,
    levels: u32,
    coverage: &[Option<Vec<bool>>],
) -> TileOutput<u16> {
    let frame_count = coverage.len();
    let (tiles, _) = read_in_memory_tiles(reader, frame_count, rect, spp);
    let mut cfg = ParamValues::new();
    cfg.insert("levels".to_string(), ParamValue::Int(i64::from(levels)));
    let cpu = Laplacian
        .fuse(&TileCtx::new(rect, &tiles).with_coverage(coverage), &cfg)
        .expect("cpu fuse");
    let gpu = fuse_tile_gpu(
        shared,
        reader,
        &FusionPipelines::new(),
        frame_count,
        rect,
        spp,
        levels,
        coverage,
    )
    .expect("gpu fuse_tile_gpu");
    let uncovered = cpu.zmap.iter().filter(|&&z| z == NO_SOURCE).count();

    // A pixel may differ only where the two best frames eligible there score
    // within the near-tie bound.
    let radius = score_radius(levels, 0);
    let pixel_count = (rect.width * rect.height) as usize;
    let eligible: Vec<Vec<bool>> = coverage
        .iter()
        .map(|mask| match mask {
            Some(covered) => {
                EligibleMasks::new(covered, rect.width, rect.height, levels).levels[0].clone()
            }
            None => vec![true; pixel_count],
        })
        .collect();
    let scores: Vec<Vec<f32>> = tiles
        .iter()
        .map(|tile| {
            let pyr =
                pyramid::build(&tile.samples, rect.width, rect.height, spp, levels).expect("build");
            score_plane(&pyr.levels()[0], radius)
        })
        .collect();
    let mut near_ties = std::collections::HashSet::new();
    for (pixel, (&c, &g)) in cpu.zmap.iter().zip(&gpu.zmap).enumerate() {
        if c == g {
            continue;
        }
        let mut at: Vec<f32> = (0..frame_count)
            .filter(|&f| eligible[f][pixel])
            .map(|f| scores[f][pixel])
            .collect();
        at.sort_by(|a, b| b.partial_cmp(a).expect("scores are always finite"));
        assert!(
            at.len() >= 2 && at[0] - at[1] <= NEAR_TIE_REL * at[0],
            "pixel {pixel} differs (gpu={g}, cpu={c}) but is not a proven near-tie among the \
             eligible frames: {at:?}"
        );
        near_ties.insert(pixel);
    }
    println!(
        "{label} parity: {uncovered} pixels without a source, {} near-tie index(es)",
        near_ties.len()
    );

    let deltas: Vec<i32> = cpu
        .tile
        .samples
        .chunks_exact(spp as usize)
        .zip(gpu.tile.samples.chunks_exact(spp as usize))
        .enumerate()
        .filter(|(pixel, _)| !near_ties.contains(pixel))
        .flat_map(|(_, (cpu, gpu))| cpu.iter().zip(gpu))
        .map(|(&c, &g)| (i32::from(c) - i32::from(g)).abs())
        .collect();
    let worst = *deltas.iter().max().expect("a non-empty composite");
    let over = deltas.iter().filter(|&&d| d > 1).count();
    println!(
        "{label} composite parity: worst |delta|={worst}, {over} sample(s) over 1, outside \
         near-tie pixels"
    );
    assert!(
        worst <= 1,
        "{label}: composite parity exceeded 1 LSB: worst={worst}, {over} sample(s) over 1"
    );
    cpu
}

#[test]
fn masked_fuse_with_full_coverage_matches_unmasked() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let (reader, rect, _) = masked_case();
    let frame_count = reader.frames.len();
    let pipelines = FusionPipelines::new();
    let full = vec![Some(vec![true; (rect.width * rect.height) as usize]); frame_count];
    let run = |coverage: &[Option<Vec<bool>>]| {
        fuse_tile_gpu(
            shared,
            &reader,
            &pipelines,
            frame_count,
            rect,
            reader.spp,
            5,
            coverage,
        )
        .expect("gpu fuse_tile_gpu")
    };
    let unmasked = run(&[]);
    let masked = run(&full);
    assert_eq!(masked.tile.samples, unmasked.tile.samples);
    assert_eq!(masked.zmap, unmasked.zmap);
}

/// The 8-bit heat of every pixel of `output`'s sharpness plane.
fn heat_bytes(output: &TileOutput, max_score: f64) -> Vec<u8> {
    let sharpness = output
        .sharpness
        .as_ref()
        .expect("laplacian supplies a score plane");
    (0..output.zmap.len())
        .map(|pixel| heat8(heat16(sharpness.score(pixel), max_score)))
        .collect()
}

/// Per-pixel heat of the GPU's score plane against the CPU twin's: the worst
/// difference, which must be at most one, and how many pixels are cold.
fn assert_heat_matches(label: &str, cpu: &TileOutput, gpu: &TileOutput, spp: u32, levels: u32) {
    let mut cfg = ParamValues::new();
    cfg.insert("levels".to_string(), ParamValue::Int(i64::from(levels)));
    let max_score = Laplacian
        .heat_scale(&cfg, spp)
        .expect("laplacian has a heat scale");
    let (cpu_heat, gpu_heat) = (heat_bytes(cpu, max_score), heat_bytes(gpu, max_score));
    let worst = cpu_heat
        .iter()
        .zip(&gpu_heat)
        .map(|(&c, &g)| c.abs_diff(g))
        .max()
        .expect("a non-empty tile");
    let cold = cpu_heat.iter().filter(|&&h| h == 0).count();
    println!(
        "{label} heat parity: worst |delta|={worst} over {} pixels, {cold} cold, hottest cpu={} gpu={}",
        cpu_heat.len(),
        cpu_heat.iter().max().unwrap(),
        gpu_heat.iter().max().unwrap()
    );
    assert!(worst <= 1, "{label}: heat parity exceeded 1: worst={worst}");
}

#[test]
fn sharpness_heatmap_parity() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    // A true-interior rect and the border-clamped tile-0 rect of the golden geometry.
    for (label, rect, levels) in [
        ("interior", Rect::new(128, 128, 200, 200), 3u32),
        ("golden tile 0", Rect::new(0, 0, 352, 352), 5),
    ] {
        let stack = open_stack();
        let spp = stack.header(0).samples_per_pixel;
        let tiles = read_all_frames(&stack, rect, spp);
        let mut cfg = ParamValues::new();
        cfg.insert("levels".to_string(), ParamValue::Int(i64::from(levels)));
        let cpu = Laplacian
            .fuse(&TileCtx::new(rect, &tiles), &cfg)
            .expect("cpu fuse");
        let gpu = fuse_tile_gpu(
            shared,
            &stack,
            &FusionPipelines::new(),
            stack.len(),
            rect,
            spp,
            levels,
            &[],
        )
        .expect("gpu fuse_tile_gpu");
        assert_heat_matches(label, &cpu, &gpu, spp, levels);
    }

    let (reader, rect, coverage) = masked_case();
    let (spp, levels, frame_count) = (reader.spp, 5u32, reader.frames.len());
    let (tiles, _) = read_in_memory_tiles(&reader, frame_count, rect, spp);
    let mut cfg = ParamValues::new();
    cfg.insert("levels".to_string(), ParamValue::Int(i64::from(levels)));
    let cpu = Laplacian
        .fuse(&TileCtx::new(rect, &tiles).with_coverage(&coverage), &cfg)
        .expect("cpu fuse");
    let gpu = fuse_tile_gpu(
        shared,
        &reader,
        &FusionPipelines::new(),
        frame_count,
        rect,
        spp,
        levels,
        &coverage,
    )
    .expect("gpu fuse_tile_gpu");
    let uncovered = cpu.zmap.iter().filter(|&&z| z == NO_SOURCE).count();
    assert!(
        uncovered > 0,
        "the corner block must leave pixels without a source"
    );
    for (pixel, &z) in cpu.zmap.iter().enumerate() {
        if z == NO_SOURCE {
            let score = gpu.sharpness.as_ref().expect("a score plane").score(pixel);
            assert_eq!(
                score,
                f64::NEG_INFINITY,
                "pixel {pixel} has no eligible frame"
            );
        }
    }
    assert_heat_matches("masked", &cpu, &gpu, spp, levels);
}
