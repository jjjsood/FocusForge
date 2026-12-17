// SPDX-License-Identifier: GPL-3.0-only

//! Parity between the GPU's range projection and `focusforge_core::fuse::
//! range_projection`: end to end through `GpuBackend::warp_fuse_tile` against
//! `Laplacian::fuse` (every opening radius 2..=8 on the disc and warped-f32
//! stacks; 2, 4 and 8 on the mantis stack and the pixel layouts), and stage by
//! stage through the kernels' accessor at every radius 2..=8.

use std::sync::Mutex;

use focusforge_core::algorithm::{AlgorithmError, StackAlgorithm, TileCtx, TileOutput, TileReader};
use focusforge_core::align::{Transform, TransformSlots, WarpingReader};
use focusforge_core::fuse::laplacian::Laplacian;
use focusforge_core::gpu::{FuseMethod, TileBackend};
use focusforge_core::io::TiffStack;
use focusforge_core::params::{ParamValue, ParamValues};
use focusforge_core::test_algorithms::MemStack;
use focusforge_core::tile::{Rect, Sample, SampleFormat};
use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};
use focusforge_gpu::budget::{device_bytes_per_tile, range_projection_bytes, resident_frame_bytes};
use focusforge_gpu::device::shared_device_or_skip;
use focusforge_gpu::harness::{GpuBackend, gpu_backend};

use crate::common::{
    DISC_SCENES, DISC_SIZE, assert_range_projection_parity,
    assert_range_projection_parity_on_gpu_range, disc_stack, gpu_warped_f32_range,
    non_identity_transforms, open_stack, repeating_mantis,
};

/// `Laplacian`'s settings at `levels` with range projection on at `radius`.
fn cfg(levels: u32, radius: Option<u32>) -> ParamValues {
    let mut cfg = ParamValues::new();
    cfg.insert("levels".to_string(), ParamValue::Int(i64::from(levels)));
    if let Some(radius) = radius {
        cfg.insert("range-projection".to_string(), ParamValue::Bool(true));
        cfg.insert(
            "range-projection-radius".to_string(),
            ParamValue::Int(i64::from(radius)),
        );
    }
    cfg
}

/// Fuses `rect` of `reader` with range projection on and off through the
/// GPU and through the CPU twin, and asserts the parity contract.
#[allow(clippy::too_many_arguments)]
fn assert_matches_cpu(
    label: &str,
    reader: &dyn TileReader,
    frame: (u32, u32),
    transforms: &[Transform],
    rect: Rect,
    spp: u32,
    levels: u32,
    radius: u32,
) {
    let warping = WarpingReader::new(reader, frame, spp, transforms.to_vec());
    let ctx = TileCtx::on_demand(rect, transforms.len(), spp, &warping);
    let cpu_on = Laplacian
        .fuse(&ctx, &cfg(levels, Some(radius)))
        .expect("cpu fuse");
    let cpu_off = Laplacian.fuse(&ctx, &cfg(levels, None)).expect("cpu fuse");
    let backend = gpu_backend().expect("gpu backend");
    let gpu = |range_projection| {
        backend
            .warp_fuse_tile(
                reader,
                frame,
                &TransformSlots::from(transforms),
                rect,
                rect,
                spp,
                FuseMethod::Laplacian {
                    levels,
                    range_projection,
                },
            )
            .expect("gpu fuse")
    };
    let gpu_on = gpu(Some(radius));
    let gpu_off = gpu(None);
    assert_range_projection_parity::<u16, u16>(
        label,
        &ctx,
        radius,
        (&cpu_on, &cpu_off),
        (&gpu_on, &gpu_off),
    );
}

/// The `u16` frames of `narrow` as native `f32` frames.
fn widen(narrow: &MemStack<u16>, n: u32, spp: u32) -> MemStack<f32> {
    MemStack::new(
        n,
        n,
        spp,
        narrow
            .frames
            .iter()
            .map(|f| f.iter().map(|&v| f32::from(v)).collect())
            .collect(),
    )
}

/// Fuses `rect` of the native-`f32` stack `wide` at three levels with range
/// projection on and off through the GPU and the CPU twin, and asserts the
/// parity contract against the GPU's own range.
fn assert_f32_matches_cpu(
    label: &str,
    wide: &MemStack<f32>,
    n: u32,
    transforms: &[Transform],
    rect: Rect,
    spp: u32,
    radius: u32,
) {
    let warping = WarpingReader::new(wide, (n, n), spp, transforms.to_vec());
    let ctx = TileCtx::on_demand(rect, 3, spp, &warping);
    let cpu_on = Laplacian
        .fuse_f32(&ctx, &cfg(3, Some(radius)))
        .expect("cpu fuse");
    let cpu_off = Laplacian.fuse_f32(&ctx, &cfg(3, None)).expect("cpu fuse");
    let backend = gpu_backend().expect("gpu backend");
    let gpu = |range_projection| {
        backend
            .warp_fuse_tile_f32(
                wide,
                (n, n),
                &TransformSlots::from(transforms),
                rect,
                rect,
                spp,
                FuseMethod::Laplacian {
                    levels: 3,
                    range_projection,
                },
            )
            .expect("gpu fuse")
    };
    let (gpu_on, gpu_off) = (gpu(Some(radius)), gpu(None));
    let range = gpu_warped_f32_range(wide, (n, n), transforms, rect, &gpu_off.tile.samples);
    assert_range_projection_parity_on_gpu_range::<f32, f32>(
        label,
        &ctx,
        radius,
        (&cpu_on, &cpu_off),
        (&gpu_on, &gpu_off),
        &range,
    );
}

#[test]
fn disc_stack_matches_cpu_at_every_radius() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let n = DISC_SIZE as u32;
    let rect = Rect::new(0, 0, n, n);
    for (scene, disc, ground, checksum) in DISC_SCENES {
        let stack = disc_stack(disc, ground, checksum);
        for (kind, transforms) in [
            ("identity", vec![Transform::identity(); 3]),
            ("warped", non_identity_transforms(3)),
        ] {
            for radius in 2..=8 {
                assert_matches_cpu(
                    &format!("{scene} {kind}"),
                    &stack,
                    (n, n),
                    &transforms,
                    rect,
                    3,
                    3,
                    radius,
                );
            }
        }
    }
}

/// Warped native-`f32` frames, whose flat regions carry per-frame ulp noise.
#[test]
fn warped_f32_frames_match_cpu() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let n = DISC_SIZE as u32;
    let rect = Rect::new(0, 0, n, n);
    let transforms = non_identity_transforms(3);
    for (scene, disc, ground, checksum) in DISC_SCENES {
        let wide = widen(&disc_stack(disc, ground, checksum), n, 3);
        for radius in 2..=8 {
            assert_f32_matches_cpu(
                &format!("{scene} warped f32"),
                &wide,
                n,
                &transforms,
                rect,
                3,
                radius,
            );
        }
    }
}

#[test]
fn mantis_read_rect_matches_cpu_at_five_levels() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let stack: TiffStack = open_stack();
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let transforms = vec![Transform::identity(); stack.len()];
    let rect = Rect::new(96, 96, 256, 256);
    for radius in [2, 4, 8] {
        assert_matches_cpu(
            "mantis-512",
            &stack,
            (width, height),
            &transforms,
            rect,
            spp,
            5,
            radius,
        );
    }
}

/// 2112 x 2111 is 4.46 M pixels, and every range-projection kernel runs one
/// invocation per pixel: two rows of the folded dispatch, where one row holds
/// 4.19 M.
#[test]
fn range_projection_spanning_several_dispatch_rows_matches_cpu() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let (width, height) = (2112, 2111);
    let stack = repeating_mantis(&[0, 2, 4], width, height);
    assert_matches_cpu(
        "several-rows",
        &stack,
        (width, height),
        &[Transform::identity(); 3],
        Rect::new(0, 0, width, height),
        3,
        5,
        4,
    );
}

/// Runs `fuse` and returns its result with the second-pass frame-tiles and
/// nanoseconds it recorded.
fn counted<T>(fuse: impl FnOnce() -> T) -> (T, (u64, u64)) {
    enable_trace_accounting();
    let before = timing_snapshot().expect("enabled accounting");
    let out = fuse();
    let after = timing_snapshot().expect("enabled accounting");
    let counters = (
        after.range_second_pass_frame_tiles - before.range_second_pass_frame_tiles,
        after.range_second_pass_ns - before.range_second_pass_ns,
    );
    (out, counters)
}

fn tile_params(levels: u32, range_projection: Option<u32>) -> FuseMethod {
    FuseMethod::Laplacian {
        levels,
        range_projection,
    }
}

/// `rect` of the disc `stack` through the GPU backend, `u16` output.
fn fuse_u16(
    stack: &MemStack<u16>,
    rect: Rect,
    levels: u32,
    range_projection: Option<u32>,
) -> TileOutput<u16> {
    let n = DISC_SIZE as u32;
    gpu_backend()
        .expect("gpu backend")
        .warp_fuse_tile(
            stack,
            (n, n),
            &TransformSlots::from(vec![Transform::identity(); stack.frames.len()]),
            rect,
            rect,
            3,
            tile_params(levels, range_projection),
        )
        .expect("gpu fuse")
}

/// [`fuse_u16`] with `f32` output.
fn fuse_f32(
    stack: &MemStack<u16>,
    rect: Rect,
    levels: u32,
    range_projection: Option<u32>,
) -> TileOutput<f32> {
    let n = DISC_SIZE as u32;
    gpu_backend()
        .expect("gpu backend")
        .warp_fuse_tile_f32(
            stack,
            (n, n),
            &TransformSlots::from(vec![Transform::identity(); stack.frames.len()]),
            rect,
            rect,
            3,
            tile_params(levels, range_projection),
        )
        .expect("gpu fuse")
}

#[test]
fn second_pass_counters() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let n = DISC_SIZE as u32;
    let (_, disc, ground, checksum) = DISC_SCENES[0];
    let stack = disc_stack(disc, ground, checksum);
    let rect = Rect::new(0, 0, n, n);
    let warping = WarpingReader::new(&stack, (n, n), 3, vec![Transform::identity(); 3]);
    let ctx = TileCtx::on_demand(rect, 3, 3, &warping);
    let (_, (cpu_tiles, _)) = counted(|| Laplacian.fuse(&ctx, &cfg(3, Some(4))).expect("cpu fuse"));
    let (_, (frame_tiles, ns)) = counted(|| fuse_u16(&stack, rect, 3, Some(4)));
    assert!(cpu_tiles > 0, "the disc's halo opens");
    assert_eq!(frame_tiles, cpu_tiles, "the frames the CPU twin sources");
    assert!(ns > 0, "the frame loop takes time");
    let (_, off) = counted(|| fuse_u16(&stack, rect, 3, None));
    assert_eq!(off, (0, 0), "parameter off");
}

#[test]
fn empty_tile_skips_second_pass() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    // A 16 px tile supports two levels, the whole image three.
    const LEVELS: u32 = 2;
    let n = DISC_SIZE as u32;
    // The corner holds only ground in every frame, so nothing opens there;
    // the whole image holds the disc's halo.
    let corner = Rect::new(0, 0, 16, 16);
    let whole = Rect::new(0, 0, n, n);
    for (scene, disc, ground, checksum) in DISC_SCENES {
        let stack = disc_stack(disc, ground, checksum);
        let warping = WarpingReader::new(&stack, (n, n), 3, vec![Transform::identity(); 3]);
        let ctx = TileCtx::on_demand(corner, 3, 3, &warping);
        for radius in [2, 4, 8] {
            let tag = format!("{scene} r={radius}");
            let (on, counters) = counted(|| fuse_u16(&stack, corner, LEVELS, Some(radius)));
            assert_eq!(counters, (0, 0), "{tag}: an empty tile sources no frame");
            assert_eq!(
                on,
                fuse_u16(&stack, corner, LEVELS, None),
                "{tag}: an empty tile's output is the collapse"
            );
            let (on, counters) = counted(|| fuse_f32(&stack, corner, LEVELS, Some(radius)));
            assert_eq!(
                counters,
                (0, 0),
                "{tag}: f32, an empty tile sources no frame"
            );
            assert_eq!(
                on,
                fuse_f32(&stack, corner, LEVELS, None),
                "{tag}: f32, an empty tile's output is the collapse"
            );

            let cpu = Laplacian
                .fuse(&ctx, &cfg(LEVELS, Some(radius)))
                .expect("cpu fuse");
            let (on, _) = counted(|| fuse_u16(&stack, corner, LEVELS, Some(radius)));
            let worst = (on.tile.samples.iter().zip(&cpu.tile.samples))
                .map(|(&g, &c)| g.abs_diff(c))
                .max()
                .expect("a tile has samples");
            assert!(
                worst <= 1,
                "{tag}: the empty tile is {worst} LSB off the CPU"
            );

            // The whole image opens and sources the frames the CPU twin does.
            let whole_ctx = TileCtx::on_demand(whole, 3, 3, &warping);
            let (_, (cpu_tiles, _)) = counted(|| {
                Laplacian
                    .fuse(&whole_ctx, &cfg(3, Some(radius)))
                    .expect("cpu fuse")
            });
            let (full, (frame_tiles, ns)) = counted(|| fuse_u16(&stack, whole, 3, Some(radius)));
            assert!(cpu_tiles > 0, "{tag}: the whole image opens");
            assert_eq!(
                frame_tiles, cpu_tiles,
                "{tag}: a tile that opens sources the CPU twin's frames"
            );
            assert!(ns > 0, "{tag}: and takes the time");
            assert_ne!(
                full,
                fuse_u16(&stack, whole, 3, None),
                "{tag}: the whole image is projected"
            );
        }
    }
}

/// Frames over `w x h` of which `count` hold a flat 10000 (frame 0), a flat
/// 30000 (frame 1), 20000 with a dip to 5000 at (8, 8) (frame `island`) and a
/// flat value strictly between the first two otherwise. A composite below the
/// range votes frame 0 everywhere and frame `island` at the dip's own pixel.
fn island_frames(w: usize, h: usize, count: usize, island: usize) -> Vec<Vec<u16>> {
    (0..count)
        .map(|k| {
            (0..w * h)
                .flat_map(|p| {
                    let value = match k {
                        0 => 10000,
                        1 => 30000,
                        k if k == island && p == 8 * w + 8 => 5000,
                        k if k == island => 20000,
                        k => 12000 + 400 * k as u16,
                    };
                    [value; 3]
                })
                .collect()
        })
        .collect()
}

#[test]
fn second_pass_sources_only_needed_frames() {
    use focusforge_core::fuse::range_projection::{LumaRange, project};
    use focusforge_core::tile::{Sample, Tile};
    use focusforge_gpu::fuse::FusionPipelines;
    use focusforge_gpu::fuse::range_projection::run_stages;

    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let (w, h) = (23usize, 17usize);
    let rect = Rect::new(0, 0, w as u32, h as u32);
    let wide = |frames: &[Vec<u16>]| -> Vec<Vec<f32>> {
        frames
            .iter()
            .map(|f| f.iter().map(|&v| f32::from(v)).collect())
            .collect()
    };
    // The needed frames are 0 and `island`; 37 frames put `island` into the
    // bitset's second word.
    for (count, island) in [(5, 2), (37, 34)] {
        let frames = island_frames(w, h, count, island);
        let tiles: Vec<Tile> = frames
            .iter()
            .map(|samples| Tile {
                rect,
                samples_per_pixel: 3,
                samples: samples.clone(),
            })
            .collect();
        let ctx = TileCtx::new(rect, &tiles);
        let mut range = LumaRange::new(w * h);
        ctx.for_each_frame_as::<u16>(|f, samples, covered| {
            range.fold(f, samples, covered);
            Ok(())
        })
        .expect("fold");
        let pipelines = FusionPipelines::new();

        // (a composite value, whether it leaves the range, whether `u16`)
        for (value, opens, narrows) in [
            (1000.0f32, true, true),
            (1000.25, true, false),
            (20000.0, false, true),
        ] {
            let tag = format!("{count} frames, composite {value}");
            let composite = vec![value; w * h * 3];
            let run = |composite: &[f32]| {
                counted(|| {
                    run_stages(
                        shared,
                        &pipelines,
                        composite,
                        &wide(&frames),
                        &[],
                        (w as u32, h as u32),
                        4,
                        narrows,
                    )
                    .expect("gpu stages")
                })
            };
            let (gpu, (gpu_tiles, _)) = run(&composite);
            let (cpu, (cpu_tiles, _)) = if narrows {
                let mut cpu = vec![value as u16; w * h * 3];
                let ((), counters) = counted(|| {
                    project::<u16, u16>(&ctx, &mut cpu, &range, 4).expect("project");
                });
                (
                    cpu.iter().map(|v| v.widen()).collect::<Vec<f32>>(),
                    counters,
                )
            } else {
                let mut cpu = composite.clone();
                let ((), counters) = counted(|| {
                    project::<u16, f32>(&ctx, &mut cpu, &range, 4).expect("project");
                });
                (cpu, counters)
            };
            assert_eq!(gpu_tiles, cpu_tiles, "{tag}: frame-tiles sourced");
            if opens {
                assert_eq!(gpu_tiles, 2, "{tag}: frame 0 and the island frame only");
                assert!(gpu_tiles < count as u64);
            } else {
                assert_eq!(
                    gpu_tiles, 0,
                    "{tag}: a tile that opens nothing sources none"
                );
            }
            for (i, (&g, &c)) in gpu.composite.iter().zip(&cpu).enumerate() {
                let g = if narrows {
                    (g.clamp(0.0, 65535.0) + 0.5).floor()
                } else {
                    g
                };
                assert!((g - c).abs() <= 1.0, "{tag}: sample {i} is {g} against {c}");
            }
        }
    }
}

/// Forwards to `inner` and counts the reads of each frame.
struct CountingReader<'a> {
    inner: &'a dyn TileReader,
    reads: Mutex<Vec<u32>>,
}

impl<'a> CountingReader<'a> {
    fn new(inner: &'a dyn TileReader, frames: usize) -> Self {
        Self {
            inner,
            reads: Mutex::new(vec![0; frames]),
        }
    }

    fn reads(&self) -> Vec<u32> {
        self.reads.lock().expect("read counts").clone()
    }
}

impl TileReader for CountingReader<'_> {
    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        self.reads.lock().expect("read counts")[frame] += 1;
        self.inner.read_plain(frame, rect, out)
    }

    fn read_plain_f32(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.reads.lock().expect("read counts")[frame] += 1;
        self.inner.read_plain_f32(frame, rect, out)
    }

    fn sample_format(&self) -> SampleFormat {
        self.inner.sample_format()
    }
}

/// One scene through the GPU under four budgets: one tile and no more (no
/// frame kept), room for one frame, room for all, and range projection off.
/// `reader` serves `S` samples, `fuse` runs a backend over a reader and `cpu`
/// is the twin.
fn assert_resident_frames_are_not_read_again<S: Sample, O: Sample + PartialEq + std::fmt::Debug>(
    label: &str,
    reader: &dyn TileReader,
    transforms: &[Transform],
    fuse: impl Fn(&GpuBackend, &dyn TileReader, Rect, FuseMethod) -> TileOutput<O>,
    cpu: impl Fn(&TileCtx<'_>, &ParamValues) -> TileOutput<O>,
) {
    const LEVELS: u32 = 3;
    const RADIUS: u32 = 4;
    let n = DISC_SIZE as u32;
    // Not square: the tile's rows are not its columns.
    let rect = Rect::new(0, 0, n, n - 16);
    let count = transforms.len();
    let warped = transforms.iter().any(|t| *t != Transform::identity());
    let format = reader.sample_format();
    let tile = device_bytes_per_tile(rect.width, rect.height, 3, LEVELS, warped, format)
        + range_projection_bytes(rect.width, rect.height, warped, count);
    let frame = resident_frame_bytes(rect.width, rect.height, 3, format);
    let run = |max: u64, range_projection: Option<u32>| {
        let backend = GpuBackend::with_max_device_bytes(max).expect("gpu backend");
        let counting = CountingReader::new(reader, count);
        let out = fuse(
            &backend,
            &counting,
            rect,
            tile_params(LEVELS, range_projection),
        );
        let kept = backend.budget().resident_frames(tile, frame, count);
        (out, counting.reads(), kept)
    };

    let (base, reads, kept) = run(tile, Some(RADIUS));
    println!("{label}: reads without room {reads:?}");
    assert_eq!(kept, 0, "{label}: one tile's bytes leave no room");
    assert!(
        reads.iter().all(|&r| r == 1 || r == 2),
        "{label}: {reads:?}"
    );
    assert!(
        reads.contains(&2),
        "{label}: the voted frames are read twice without room: {reads:?}"
    );

    let part = tile + frame + frame / 2;
    assert!(part < 2 * tile, "{label}: one tile in flight");
    let (out, partial, kept) = run(part, Some(RADIUS));
    assert_eq!(kept, 1, "{label}: room for one frame");
    let expected: Vec<u32> = (0..count)
        .map(|i| if i < kept { 1 } else { reads[i] })
        .collect();
    assert_eq!(partial, expected, "{label}: only the frames beyond k again");
    assert_eq!(out, base, "{label}: a partial budget keeps the composite");

    let (out, all, kept) = run(1 << 30, Some(RADIUS));
    assert_eq!(kept, count, "{label}: room for every frame");
    assert_eq!(all, vec![1; count], "{label}: every frame is read once");
    assert_eq!(out, base, "{label}: a full budget keeps the composite");

    let (off, off_reads, _) = run(1 << 30, None);
    assert_eq!(off_reads, vec![1; count], "{label}: off reads each once");
    assert_eq!(off, run(1, None).0, "{label}: off ignores the budget");

    let warping = WarpingReader::new(reader, (n, n), 3, transforms.to_vec());
    let ctx = TileCtx::on_demand(rect, count, 3, &warping);
    let cpu_on = cpu(&ctx, &cfg(LEVELS, Some(RADIUS)));
    let cpu_off = cpu(&ctx, &cfg(LEVELS, None));
    let on_off = ((&cpu_on, &cpu_off), (&out, &off));
    if warped && format == SampleFormat::F32 {
        let composite: Vec<f32> = off.tile.samples.iter().map(|v| v.widen()).collect();
        let range = gpu_warped_f32_range(reader, (n, n), transforms, rect, &composite);
        assert_range_projection_parity_on_gpu_range::<S, O>(
            label, &ctx, RADIUS, on_off.0, on_off.1, &range,
        );
    } else {
        assert_range_projection_parity::<S, O>(label, &ctx, RADIUS, on_off.0, on_off.1);
    }
}

#[test]
fn resident_frames_are_not_read_again() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let n = DISC_SIZE as u32;
    let (_, disc, ground, checksum) = DISC_SCENES[0];
    let narrow = disc_stack(disc, ground, checksum);
    let wide = MemStack::new(
        n,
        n,
        3,
        narrow
            .frames
            .iter()
            .map(|f| f.iter().map(|&v| f32::from(v)).collect())
            .collect::<Vec<Vec<f32>>>(),
    );
    for (kind, transforms) in [
        ("identity", vec![Transform::identity(); 3]),
        ("warped", non_identity_transforms(3)),
    ] {
        let u16_out = |backend: &GpuBackend, reader: &dyn TileReader, rect, params| {
            backend
                .warp_fuse_tile(
                    reader,
                    (n, n),
                    &TransformSlots::from(transforms.as_slice()),
                    rect,
                    rect,
                    3,
                    params,
                )
                .expect("gpu fuse")
        };
        let f32_out = |backend: &GpuBackend, reader: &dyn TileReader, rect, params| {
            backend
                .warp_fuse_tile_f32(
                    reader,
                    (n, n),
                    &TransformSlots::from(transforms.as_slice()),
                    rect,
                    rect,
                    3,
                    params,
                )
                .expect("gpu fuse")
        };
        assert_resident_frames_are_not_read_again::<u16, u16>(
            &format!("{kind} u16 frames, u16 output"),
            &narrow,
            &transforms,
            u16_out,
            |ctx, cfg| Laplacian.fuse(ctx, cfg).expect("cpu fuse"),
        );
        assert_resident_frames_are_not_read_again::<u16, f32>(
            &format!("{kind} u16 frames, f32 output"),
            &narrow,
            &transforms,
            f32_out,
            |ctx, cfg| Laplacian.fuse_f32(ctx, cfg).expect("cpu fuse"),
        );
        assert_resident_frames_are_not_read_again::<f32, f32>(
            &format!("{kind} f32 frames, f32 output"),
            &wide,
            &transforms,
            f32_out,
            |ctx, cfg| Laplacian.fuse_f32(ctx, cfg).expect("cpu fuse"),
        );
    }
}

/// One gray sample of frame `f` at pixel `p`: luma going down, up, and down
/// then up across frames by pixel class, with frames 0 and 1 tying at every
/// fifth pixel, and frames 0 and 36 tying in the third class.
fn range_sample(f: usize, p: usize) -> f32 {
    let f = if f == 1 && p.is_multiple_of(5) { 0 } else { f };
    let v = match p % 3 {
        0 => 40000 - 500 * f as i32,
        1 => 10000 + 500 * f as i32,
        _ => 20000 + 700 * (f as i32 - 18).abs() + (p as i32 % 7) * 40,
    };
    v as f32
}

#[test]
fn fold_matches_the_cpu_luma_range() {
    use focusforge_core::fuse::range_projection::LumaRange;
    use focusforge_gpu::fuse::FusionPipelines;
    use focusforge_gpu::fuse::range_projection::run_stages;

    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let (w, h, count) = (23usize, 17usize, 37usize);
    let pixels = w * h;
    let frames: Vec<Vec<f32>> = (0..count)
        .map(|f| (0..pixels).flat_map(|p| [range_sample(f, p); 3]).collect())
        .collect();
    // No frame covers a pixel divisible by 11; odd frames also skip p % 4 == 1.
    let coverage: Vec<Option<Vec<bool>>> = (0..count)
        .map(|f| {
            Some(
                (0..pixels)
                    .map(|p| !p.is_multiple_of(11) && (f % 2 == 0 || p % 4 != 1))
                    .collect(),
            )
        })
        .collect();
    let mut cpu = LumaRange::new(pixels);
    for (f, samples) in frames.iter().enumerate() {
        cpu.fold(f, samples, coverage[f].as_deref());
    }
    let gpu = run_stages(
        shared,
        &FusionPipelines::new(),
        &vec![20000.0; pixels * 3],
        &frames,
        &coverage,
        (w as u32, h as u32),
        4,
        false,
    )
    .expect("gpu stages")
    .range;

    assert!(
        (0..pixels).any(|p| cpu.ilo[p] != cpu.ihi[p]),
        "bounds differ"
    );
    for (p, &(lo, hi, ilo, ihi)) in gpu.iter().enumerate() {
        let tag = format!("pixel {p}");
        if cpu.lo[p].is_infinite() {
            assert_eq!((ilo, ihi), (0, 0), "{tag}: uncovered keeps an empty entry");
            continue;
        }
        // The adapter may fuse the luma's multiply-adds, which moves a bound
        // by one ulp; the frames holding the bounds must still agree exactly.
        for (gpu, cpu, name) in [(lo, cpu.lo[p], "lo"), (hi, cpu.hi[p], "hi")] {
            let apart = gpu.to_bits().abs_diff(cpu.to_bits());
            assert!(apart <= 1, "{tag}: {name} {gpu} is {apart} ulp from {cpu}");
        }
        assert_eq!(ilo, u32::from(cpu.ilo[p]) + 1, "{tag}: ilo");
        assert_eq!(ihi, u32::from(cpu.ihi[p]) + 1, "{tag}: ihi");
    }
}

/// `range_sample` as `u16` for channel `c`, spread over the channels so the
/// luma is not a copy of one; frame 5 holds a 0 and frame 6 a 65535.
fn u16_sample(f: usize, p: usize, c: usize) -> u16 {
    match (f, p, c) {
        (5, 3, 0) => 0,
        (6, 3, 2) => 65535,
        _ => (range_sample(f, p) as usize + 1700 * c + p % 5).min(65535) as u16,
    }
}

#[test]
fn fold_u16_matches_conversion_then_fold() {
    use focusforge_core::fuse::pyramid::Plane;
    use focusforge_core::fuse::range_projection::LumaRange;
    use focusforge_gpu::fuse::FusionPipelines;
    use focusforge_gpu::fuse::range_projection::run_fold_u16;

    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let (w, h, count) = (23usize, 17usize, 37usize);
    let pixels = w * h;
    let frames: Vec<Vec<u16>> = (0..count)
        .map(|f| {
            (0..pixels)
                .flat_map(|p| (0..3).map(move |c| u16_sample(f, p, c)))
                .collect()
        })
        .collect();
    let coverages: [Vec<Option<Vec<bool>>>; 2] = [
        vec![None; count],
        (0..count)
            .map(|f| {
                Some(
                    (0..pixels)
                        .map(|p| !p.is_multiple_of(11) && (f % 2 == 0 || p % 4 != 1))
                        .collect(),
                )
            })
            .collect(),
    ];
    let pipelines = FusionPipelines::new();
    let size = (w as u32, h as u32);
    for coverage in &coverages {
        let mut cpu = LumaRange::new(pixels);
        for (f, samples) in frames.iter().enumerate() {
            cpu.fold(f, samples, coverage[f].as_deref());
        }
        let separate =
            run_fold_u16(shared, &pipelines, &frames, coverage, size, 3, false).expect("separate");
        let fused =
            run_fold_u16(shared, &pipelines, &frames, coverage, size, 3, true).expect("fused");

        for (f, samples) in frames.iter().enumerate() {
            let plane = Plane::from_u16(samples, size.0, size.1, 3).expect("plane");
            let first_apart = fused.planes[f]
                .iter()
                .zip(plane.data())
                .position(|(gpu, cpu)| gpu.to_bits() != cpu.to_bits());
            assert_eq!(first_apart, None, "frame {f}: first differing sample");
        }
        for (p, (&fused, &separate)) in fused.range.iter().zip(&separate.range).enumerate() {
            let tag = format!("pixel {p}");
            let (lo, hi, ilo, ihi) = fused;
            assert_eq!((ilo, ihi), (separate.2, separate.3), "{tag}: frames");
            if cpu.lo[p].is_infinite() {
                assert_eq!((ilo, ihi), (0, 0), "{tag}: uncovered keeps an empty entry");
                continue;
            }
            assert_eq!(ilo, u32::from(cpu.ilo[p]) + 1, "{tag}: ilo");
            assert_eq!(ihi, u32::from(cpu.ihi[p]) + 1, "{tag}: ihi");
            for (gpu, other, name) in [
                (lo, cpu.lo[p], "lo"),
                (hi, cpu.hi[p], "hi"),
                (lo, separate.0, "lo, separate"),
                (hi, separate.1, "hi, separate"),
            ] {
                let apart = gpu.to_bits().abs_diff(other.to_bits());
                assert!(
                    apart <= 1,
                    "{tag}: {name} {gpu} is {apart} ulp from {other}"
                );
            }
        }
        assert!(
            (0..pixels).any(|p| cpu.ilo[p] != cpu.ihi[p]),
            "bounds differ"
        );
    }
}

mod stages {
    use focusforge_core::algorithm::TileCtx;
    use focusforge_core::fuse::range_projection::{
        LumaRange, choose, ellipse_half_widths, project,
    };
    use focusforge_core::test_algorithms::MemStack;
    use focusforge_core::tile::{Rect, Sample, Tile};
    use focusforge_gpu::device::shared_device_or_skip;
    use focusforge_gpu::fuse::FusionPipelines;
    use focusforge_gpu::fuse::range_projection::run_stages;

    const SIZE: usize = 40;

    fn gray(w: usize, h: usize, value: impl Fn(usize, usize) -> u16) -> Vec<u16> {
        (0..w * h).flat_map(|p| [value(p % w, p / w); 3]).collect()
    }

    /// [`parity_ctx`] over resident `u16` frames.
    fn parity<O: Sample>(
        label: &str,
        (w, h): (usize, usize),
        frames: &[Vec<u16>],
        coverage: &[Option<Vec<bool>>],
        composite: &[O],
        radius: u32,
        narrows: bool,
    ) -> usize {
        let rect = Rect::new(0, 0, w as u32, h as u32);
        let tiles: Vec<Tile> = frames
            .iter()
            .map(|samples| Tile {
                rect,
                samples_per_pixel: 3,
                samples: samples.clone(),
            })
            .collect();
        let ctx = TileCtx::new(rect, &tiles).with_coverage(coverage);
        parity_ctx::<u16, O>(label, &ctx, coverage, composite, radius, narrows)
    }

    /// The CPU's opening and projection against the kernels', over the
    /// frames of `ctx` (read as `S`) with their coverage and a 3-channel
    /// `composite`; `narrows` marks a `u16` composite. Returns the CPU's
    /// opened count.
    fn parity_ctx<S: Sample, O: Sample>(
        label: &str,
        ctx: &TileCtx<'_>,
        coverage: &[Option<Vec<bool>>],
        composite: &[O],
        radius: u32,
        narrows: bool,
    ) -> usize {
        let Some(shared) = shared_device_or_skip() else {
            return 0;
        };
        let rect = ctx.rect();
        let (w, h) = (rect.width as usize, rect.height as usize);
        let mut wide_frames: Vec<Vec<f32>> = Vec::new();
        let mut range = LumaRange::new(w * h);
        ctx.for_each_frame_as::<S>(|f, samples, covered| {
            range.fold(f, samples, covered);
            wide_frames.push(samples.iter().map(|v| v.widen()).collect());
            Ok(())
        })
        .expect("fold");
        let choice = choose::<O>(composite, w, h, &range, radius);
        let mut cpu = composite.to_vec();
        project::<S, O>(ctx, &mut cpu, &range, radius).expect("project");

        let gpu = run_stages(
            shared,
            &FusionPipelines::new(),
            &composite.iter().map(|v| v.widen()).collect::<Vec<_>>(),
            &wide_frames,
            coverage,
            (w as u32, h as u32),
            radius,
            narrows,
        )
        .expect("gpu stages");

        let tag = format!("{label} r={radius}");
        assert_eq!(gpu.opened, choice.opened, "{tag}: opened mask");
        for p in (0..w * h).filter(|&p| choice.opened[p]) {
            assert_eq!(
                gpu.chosen[p],
                Some(choice.chosen[p]),
                "{tag}: chosen frame at ({}, {})",
                p % w,
                p / w
            );
        }
        for (i, (&g, c)) in gpu.composite.iter().zip(&cpu).enumerate() {
            let g = if narrows {
                (g.clamp(0.0, 65535.0) + 0.5).floor()
            } else {
                g
            };
            assert!(
                (g - c.widen()).abs() <= 1.0,
                "{tag}: composite sample {i} is {g} against {}",
                c.widen()
            );
        }
        choice.opened.iter().filter(|&&o| o).count()
    }

    /// Runs `parity` at every radius 2..=8, for a `u16` composite and for an
    /// `f32` composite with fractional values. Returns the `u16` run's opened
    /// count at each radius, in ascending radius order.
    fn every_radius(
        label: &str,
        frames: &[Vec<u16>],
        coverage: &[Option<Vec<bool>>],
        composite: &[u16],
    ) -> Vec<usize> {
        let fractional: Vec<f32> = composite
            .iter()
            .enumerate()
            .map(|(i, &v)| f32::from(v) + [0.0, 0.3, 0.7][i % 3])
            .collect();
        (2..=8)
            .map(|radius| {
                let opened = parity::<u16>(
                    &format!("{label} u16"),
                    (SIZE, SIZE),
                    frames,
                    coverage,
                    composite,
                    radius,
                    true,
                );
                parity::<f32>(
                    &format!("{label} f32"),
                    (SIZE, SIZE),
                    frames,
                    coverage,
                    &fractional,
                    radius,
                    false,
                );
                opened
            })
            .collect()
    }

    /// Two flat frames spanning [30000, 40000] and a composite of 35000 with
    /// `inside(x, y)` pixels at 10000, below the range.
    fn region(inside: impl Fn(usize, usize) -> bool) -> (Vec<Vec<u16>>, Vec<u16>) {
        let frames = vec![
            gray(SIZE, SIZE, |_, _| 30000),
            gray(SIZE, SIZE, |_, _| 40000),
        ];
        let composite = gray(SIZE, SIZE, |x, y| if inside(x, y) { 10000 } else { 35000 });
        (frames, composite)
    }

    /// Whether `(x, y)` is in the opening element of `radius` centred at 20, 20.
    fn in_ellipse(radius: u32, x: usize, y: usize) -> bool {
        let r = radius as i64;
        let (dx, dy) = (x as i64 - 20, y as i64 - 20);
        dy.abs() <= r
            && dx.unsigned_abs() as usize <= ellipse_half_widths(radius)[(dy + r) as usize]
    }

    #[test]
    fn ellipse_and_its_near_misses_at_every_radius() {
        if shared_device_or_skip().is_none() {
            return;
        }
        for radius in 2..=8u32 {
            type Shape = Box<dyn Fn(usize, usize) -> bool>;
            let shapes: [(&str, Shape); 3] = [
                ("ellipse", Box::new(move |x, y| in_ellipse(radius, x, y))),
                (
                    "one px short",
                    Box::new(move |x, y| in_ellipse(radius - 1, x, y)),
                ),
                (
                    "square 2r-1",
                    Box::new(move |x, y| {
                        let side = radius as usize - 1;
                        x.abs_diff(20) < side + 1 && y.abs_diff(20) < side + 1
                    }),
                ),
            ];
            for (shape, inside) in shapes {
                let (frames, composite) = region(&inside);
                let opened = parity::<u16>(
                    shape,
                    (SIZE, SIZE),
                    &frames,
                    &[None, None],
                    &composite,
                    radius,
                    true,
                );
                if shape == "ellipse" {
                    assert!(
                        opened > 0,
                        "the element-sized region must open at r={radius}"
                    );
                }
                let fractional: Vec<f32> = composite.iter().map(|&v| f32::from(v) + 0.4).collect();
                parity::<f32>(
                    shape,
                    (SIZE, SIZE),
                    &frames,
                    &[None, None],
                    &fractional,
                    radius,
                    false,
                );
            }
        }
    }

    #[test]
    fn planted_block_opens_and_planted_line_does_not() {
        if shared_device_or_skip().is_none() {
            return;
        }
        let (frames, block) = region(|x, y| (8..32).contains(&x) && (8..32).contains(&y));
        let opened = every_radius("24 x 24 block", &frames, &[None, None], &block);
        assert!(opened.iter().all(|&n| n > 0), "the block opens: {opened:?}");
        let (frames, line) = region(|_, y| y == 20);
        let opened = every_radius("1 px line", &frames, &[None, None], &line);
        assert!(opened.iter().all(|&n| n == 0), "the line stays: {opened:?}");
    }

    #[test]
    fn violations_inside_the_feather_blend_partially() {
        if shared_device_or_skip().is_none() {
            return;
        }
        // Below the range's 30000 by 4 to 188 counts across the block, under
        // the feather's 257.
        let (frames, mut composite) = region(|_, _| false);
        for (p, px) in composite.chunks_exact_mut(3).enumerate() {
            let (x, y) = (p % SIZE, p / SIZE);
            if (8..32).contains(&x) && (8..32).contains(&y) {
                px.fill(30000 - 4 - 8 * (x as u16 - 8));
            }
        }
        let opened = every_radius("feathered block", &frames, &[None, None], &composite);
        assert!(opened.iter().all(|&n| n > 0), "{opened:?}");
    }

    /// `base` moved by `ulps` representable `f32` steps.
    fn ulps_from(base: f32, ulps: i32) -> f32 {
        f32::from_bits(base.to_bits().wrapping_add_signed(ulps))
    }

    #[test]
    fn ulp_noise_f32_frames_keep_stage_parity() {
        if shared_device_or_skip().is_none() {
            return;
        }
        // Twelve flat stripes 17 columns wide (the radius-8 ellipse) near
        // 40000, where each frame sits 0 to 2 ulp from the stripe's base and
        // the composite 1 ulp outside, on or inside the span, so a strict
        // mask opens a stripe on whichever twin folds a bound one ulp further
        // out. Right of them the frames are 10000, 50000 and 30000 with the
        // composite at 5000: a violated block 18 columns wide.
        const STRIPE: usize = 17;
        let (edge, w, h) = (12 * STRIPE, 12 * STRIPE + 18, SIZE);
        let base = |x: usize| 40000.0 + 9.37 * (x / STRIPE) as f32;
        let frames: Vec<Vec<f32>> = (0..3)
            .map(|f| {
                (0..w * h)
                    .flat_map(|p| {
                        let x = p % w;
                        let v = if x < edge {
                            ulps_from(base(x), ((f + x / STRIPE) % 3) as i32)
                        } else {
                            [10000.0, 50000.0, 30000.0][f]
                        };
                        [v; 3]
                    })
                    .collect()
            })
            .collect();
        let composite: Vec<f32> = (0..w * h)
            .flat_map(|p| {
                let x = p % w;
                let v = if x < edge {
                    ulps_from(base(x), [-1, 0, 1, 2, 3][x / STRIPE % 5])
                } else {
                    5000.0
                };
                [v; 3]
            })
            .collect();
        let stack = MemStack::new(w as u32, h as u32, 3, frames);
        let rect = Rect::new(0, 0, w as u32, h as u32);
        let ctx = TileCtx::on_demand(rect, 3, 3, &stack);
        for radius in 2..=8 {
            let opened = parity_ctx::<f32, f32>(
                "ulp noise",
                &ctx,
                &[None, None, None],
                &composite,
                radius,
                false,
            );
            assert_eq!(
                opened,
                (w - edge) * h,
                "r={radius}: only the violated block opens"
            );
        }
    }

    #[test]
    fn region_touching_every_edge() {
        if shared_device_or_skip().is_none() {
            return;
        }
        let ring = |x: usize, y: usize| x < 12 || y < 12 || x >= SIZE - 12 || y >= SIZE - 12;
        let (frames, composite) = region(ring);
        let opened = every_radius("edge ring", &frames, &[None, None], &composite);
        assert!(opened.iter().all(|&n| n > 0), "{opened:?}");
    }

    #[test]
    fn vote_over_scattered_frames_with_ties() {
        if shared_device_or_skip().is_none() {
            return;
        }
        // Four frames, each the minimum at a hash-scattered quarter of the
        // pixels, so every 3 x 3 window mixes frames, with ties of every size.
        let min_frame = |x: usize, y: usize| (x * 7 + y * 13 + (x * y) % 5) % 4;
        let frames: Vec<Vec<u16>> = (0..4)
            .map(|f| {
                gray(SIZE, SIZE, |x, y| {
                    if min_frame(x, y) == f {
                        10000
                    } else {
                        20000 + 2000 * f as u16
                    }
                })
            })
            .collect();
        let composite = gray(SIZE, SIZE, |x, y| {
            if (8..32).contains(&x) && (8..32).contains(&y) {
                5000
            } else {
                15000
            }
        });
        let coverage = vec![None; 4];
        let opened = every_radius("scattered vote", &frames, &coverage, &composite);
        assert!(opened.iter().all(|&n| n > 0), "{opened:?}");
    }

    #[test]
    fn uncovered_pixels_reach_the_fold_and_the_gather() {
        if shared_device_or_skip().is_none() {
            return;
        }
        // Frame 1 holds the minimum but misses its left columns, and no frame
        // covers the top-left corner.
        let frames = vec![
            gray(SIZE, SIZE, |_, _| 20000),
            gray(SIZE, SIZE, |_, _| 10000),
            gray(SIZE, SIZE, |_, _| 30000),
        ];
        let corner = |x: usize, y: usize| x < 4 && y < 4;
        let covers = |f: usize| -> Option<Vec<bool>> {
            Some(
                (0..SIZE * SIZE)
                    .map(|p| {
                        let (x, y) = (p % SIZE, p / SIZE);
                        !corner(x, y) && (f != 1 || x >= 12)
                    })
                    .collect(),
            )
        };
        let coverage = vec![covers(0), covers(1), covers(2)];
        let composite = gray(
            SIZE,
            SIZE,
            |x, y| {
                if x < 30 && y < 30 { 5000 } else { 15000 }
            },
        );
        let opened = every_radius("uncovered", &frames, &coverage, &composite);
        assert!(opened.iter().all(|&n| n > 0), "{opened:?}");
    }
}

/// Grey, grey with alpha and RGBA stacks derived from the disc scenes, through
/// `warp_fuse_tile` and `warp_fuse_tile_f32` against the CPU twin.
mod layouts {
    use super::*;
    use crate::common::layout_stack;

    /// Name, samples per pixel and the frames' checksum per disc scene.
    const LAYOUTS: [(&str, u32, [u64; 2]); 3] = [
        ("grey", 1, [0xe7fb_fa39_c51e_bf09, 0x25ee_7e58_ec6c_5e00]),
        (
            "grey with alpha",
            2,
            [0x1287_c333_b26c_48a1, 0x2361_9b65_d9a1_a7c0],
        ),
        ("RGBA", 4, [0xfe96_e716_5d09_a705, 0xaaf2_c560_eeea_62d8]),
    ];

    #[test]
    fn layouts_match_cpu_in_u16_and_f32() {
        let Some(_shared) = shared_device_or_skip() else {
            return;
        };
        let n = DISC_SIZE as u32;
        let rect = Rect::new(0, 0, n, n);
        for (layout, spp, checksums) in LAYOUTS {
            for ((scene, disc, ground, rgb_checksum), checksum) in
                DISC_SCENES.into_iter().zip(checksums)
            {
                let narrow = layout_stack(&disc_stack(disc, ground, rgb_checksum), spp, checksum);
                let wide = widen(&narrow, n, spp);
                for (kind, transforms) in [
                    ("identity", vec![Transform::identity(); 3]),
                    ("warped", non_identity_transforms(3)),
                ] {
                    for radius in [2, 4, 8] {
                        let label = format!("{layout}, {scene}, {kind}, radius {radius}");
                        assert_matches_cpu(
                            &format!("{label}, u16"),
                            &narrow,
                            (n, n),
                            &transforms,
                            rect,
                            spp,
                            3,
                            radius,
                        );

                        assert_f32_matches_cpu(
                            &format!("{label}, f32"),
                            &wide,
                            n,
                            &transforms,
                            rect,
                            spp,
                            radius,
                        );
                    }
                }
            }
        }
    }
}
