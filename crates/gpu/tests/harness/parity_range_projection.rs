// SPDX-License-Identifier: GPL-3.0-only

//! Parity between the GPU's range projection and `focusforge_core::fuse::
//! range_projection`: end to end through `GpuBackend::warp_fuse_tile` against
//! `Laplacian::fuse` (every radius 2..=8 on the disc and warped-f32 stacks; 2,
//! 4 and 8 on the noisy ring, mantis and layout stacks), and stage by stage
//! through the kernels' accessor at every radius 2..=8.

use std::sync::Mutex;

use focusforge_core::algorithm::{AlgorithmError, StackAlgorithm, TileCtx, TileReader};
use focusforge_core::align::{Transform, TransformSlots, WarpingReader};
use focusforge_core::fuse::laplacian::Laplacian;
use focusforge_core::fuse::pyramid::Plane;
use focusforge_core::fuse::range_projection::SmoothedRange;
use focusforge_core::gpu::{FuseMethod, TileBackend};
use focusforge_core::io::TiffStack;
use focusforge_core::params::{ParamValue, ParamValues};
use focusforge_core::test_algorithms::{MemStack, noisy_ring};
use focusforge_core::tile::{Rect, SampleFormat};
use focusforge_gpu::device::shared_device_or_skip;
use focusforge_gpu::fuse::FusionPipelines;
use focusforge_gpu::fuse::range_projection::run_fold_u16;
use focusforge_gpu::harness::{GpuBackend, gpu_backend};

use crate::common::{
    DISC_SCENES, DISC_SIZE, assert_range_projection_parity, disc_stack, gpu_frames,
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

fn laplacian(levels: u32, range_projection: Option<u32>) -> FuseMethod {
    FuseMethod::Laplacian {
        levels,
        range_projection,
    }
}

/// Fuses `rect` of `reader` with range projection on and off through the
/// GPU and through the CPU twin, `u16` output, and asserts the parity bounds.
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
    let cpu = |radius| {
        Laplacian
            .fuse(&ctx, &cfg(levels, radius))
            .expect("cpu fuse")
    };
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
                laplacian(levels, range_projection),
            )
            .expect("gpu fuse")
    };
    assert_range_projection_parity(
        label,
        radius,
        rect,
        &gpu_frames(reader, frame, transforms, rect, spp),
        (&cpu(Some(radius)), &cpu(None)),
        (&gpu(Some(radius)), &gpu(None)),
    );
}

/// The `u16` frames of `narrow` as native `f32` frames.
fn widen(narrow: &MemStack<u16>) -> MemStack<f32> {
    MemStack::new(
        narrow.width,
        narrow.height,
        narrow.spp,
        narrow
            .frames
            .iter()
            .map(|f| f.iter().map(|&v| f32::from(v)).collect())
            .collect(),
    )
}

/// [`assert_matches_cpu`] on `f32` output.
#[allow(clippy::too_many_arguments)]
pub(crate) fn assert_f32_matches_cpu(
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
    let cpu = |radius| {
        Laplacian
            .fuse_f32(&ctx, &cfg(levels, radius))
            .expect("cpu fuse")
    };
    let backend = gpu_backend().expect("gpu backend");
    let gpu = |range_projection| {
        backend
            .warp_fuse_tile_f32(
                reader,
                frame,
                &TransformSlots::from(transforms),
                rect,
                rect,
                spp,
                laplacian(levels, range_projection),
            )
            .expect("gpu fuse")
    };
    assert_range_projection_parity(
        label,
        radius,
        rect,
        &gpu_frames(reader, frame, transforms, rect, spp),
        (&cpu(Some(radius)), &cpu(None)),
        (&gpu(Some(radius)), &gpu(None)),
    );
}

/// Three identity transforms, and three that warp frames 1 and 2.
fn both_alignments() -> [(&'static str, Vec<Transform>); 2] {
    [
        ("identity", vec![Transform::identity(); 3]),
        ("warped", non_identity_transforms(3)),
    ]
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
        for (kind, transforms) in both_alignments() {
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
    let transforms = non_identity_transforms(3);
    let n = DISC_SIZE as u32;
    let rect = Rect::new(0, 0, n, n);
    for (scene, disc, ground, checksum) in DISC_SCENES {
        let wide = widen(&disc_stack(disc, ground, checksum));
        for radius in 2..=8 {
            assert_f32_matches_cpu(
                &format!("{scene} warped f32"),
                &wide,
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

#[test]
fn noisy_ring_stack_matches_cpu() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    for sigma in [0.004, 0.009] {
        let stack = noisy_ring::stack(sigma);
        let n = (stack.width, stack.height);
        let count = stack.frames.len();
        for (kind, transforms) in [
            ("identity", vec![Transform::identity(); count]),
            ("warped", non_identity_transforms(count)),
        ] {
            for radius in [2, 4, 8] {
                assert_matches_cpu(
                    &format!("noisy ring sigma {sigma} {kind}"),
                    &stack,
                    n,
                    &transforms,
                    Rect::new(0, 0, n.0, n.1),
                    3,
                    5,
                    radius,
                );
            }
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

#[test]
fn a_flat_corner_keeps_the_collapsed_composite() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let n = DISC_SIZE as u32;
    // The corner holds only ground in every frame.
    let corner = Rect::new(0, 0, 16, 16);
    let backend = gpu_backend().expect("gpu backend");
    for (scene, disc, ground, checksum) in DISC_SCENES {
        let stack = disc_stack(disc, ground, checksum);
        for radius in [2, 4, 8] {
            let fuse = |range_projection| {
                backend
                    .warp_fuse_tile(
                        &stack,
                        (n, n),
                        &TransformSlots::from(vec![Transform::identity(); 3]),
                        corner,
                        corner,
                        3,
                        laplacian(2, range_projection),
                    )
                    .expect("gpu fuse")
            };
            assert_eq!(fuse(Some(radius)), fuse(None), "{scene} r={radius}");
        }
    }
}

/// Forwards to `inner` and counts the reads of each frame.
struct CountingReader<'a> {
    inner: &'a dyn TileReader,
    reads: Mutex<Vec<u32>>,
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

#[test]
fn each_frame_is_read_once() {
    let Some(_shared) = shared_device_or_skip() else {
        return;
    };
    let n = DISC_SIZE as u32;
    let (_, disc, ground, checksum) = DISC_SCENES[0];
    let narrow = disc_stack(disc, ground, checksum);
    let wide = widen(&narrow);
    let rect = Rect::new(0, 0, n, n);
    let readers: [(&str, &dyn TileReader); 2] = [("u16", &narrow), ("f32", &wide)];
    // A device budget of one byte leaves no room beside the tile.
    let backend = GpuBackend::with_max_device_bytes(1).expect("gpu backend");
    for (format, reader) in readers {
        for (kind, transforms) in both_alignments() {
            for range_projection in [None, Some(4)] {
                let counting = CountingReader {
                    inner: reader,
                    reads: Mutex::new(vec![0; 3]),
                };
                backend
                    .warp_fuse_tile_f32(
                        &counting,
                        (n, n),
                        &TransformSlots::from(transforms.as_slice()),
                        rect,
                        rect,
                        3,
                        laplacian(3, range_projection),
                    )
                    .expect("gpu fuse");
                assert_eq!(
                    *counting.reads.lock().expect("read counts"),
                    [1; 3],
                    "{format} {kind} {range_projection:?}"
                );
            }
        }
    }
}

/// One gray sample of frame `f` at pixel `p`: luma going down, up, and down
/// then up across frames by pixel class.
fn range_sample(f: usize, p: usize) -> f32 {
    let v = match p % 3 {
        0 => 40000 - 500 * f as i32,
        1 => 10000 + 500 * f as i32,
        _ => 20000 + 700 * (f as i32 - 18).abs() + (p as i32 % 7) * 40,
    };
    v as f32
}

/// The coverage of 37 frames of `pixels` pixels: no frame covers a pixel
/// divisible by 11, and odd frames also miss `p % 4 == 1`.
fn patchy_coverage(pixels: usize) -> Vec<Option<Vec<bool>>> {
    (0..37)
        .map(|f| {
            Some(
                (0..pixels)
                    .map(|p| !p.is_multiple_of(11) && (f % 2 == 0 || p % 4 != 1))
                    .collect(),
            )
        })
        .collect()
}

/// Asserts that the device's `(lo, hi)` per pixel are finite, say the same
/// about coverage as the CPU's and lie within 1 count of them.
fn assert_bounds(label: &str, gpu: &[(f32, f32)], cpu: &SmoothedRange) {
    let (lo, hi) = cpu.bounds();
    assert_eq!(gpu.len(), lo.len(), "{label}");
    for (p, (&(gpu_lo, gpu_hi), (&lo, &hi))) in gpu.iter().zip(lo.iter().zip(hi)).enumerate() {
        assert!(
            gpu_lo.is_finite() && gpu_hi.is_finite(),
            "{label}: pixel {p}"
        );
        assert_eq!(
            gpu_lo <= gpu_hi,
            lo.is_finite(),
            "{label}: pixel {p} covered"
        );
        if lo.is_finite() {
            let worst = (gpu_lo - lo).abs().max((gpu_hi - hi).abs());
            assert!(
                worst <= 1.0,
                "{label}: pixel {p} has bounds ({gpu_lo}, {gpu_hi}) against ({lo}, {hi})"
            );
        }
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
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let (w, h) = (23usize, 17usize);
    let pixels = w * h;
    let frames: Vec<Vec<u16>> = (0..37)
        .map(|f| {
            (0..pixels)
                .flat_map(|p| (0..3).map(move |c| u16_sample(f, p, c)))
                .collect()
        })
        .collect();
    let pipelines = FusionPipelines::new();
    let size = (w as u32, h as u32);
    for coverage in [vec![None; 37], patchy_coverage(pixels)] {
        let mut cpu = SmoothedRange::new(size.0, size.1, 4);
        for (samples, covered) in frames.iter().zip(&coverage) {
            cpu.fold(samples, covered.as_deref());
        }
        let run = |fused| {
            run_fold_u16(shared, &pipelines, &frames, &coverage, size, 3, 4, fused).expect("fold")
        };
        let (separate, fused) = (run(false), run(true));

        for (f, samples) in frames.iter().enumerate() {
            let plane = Plane::from_u16(samples, size.0, size.1, 3).expect("plane");
            let first_apart = fused.planes[f]
                .iter()
                .zip(plane.data())
                .position(|(gpu, cpu)| gpu.to_bits() != cpu.to_bits());
            assert_eq!(first_apart, None, "frame {f}: first differing sample");
        }
        assert_bounds("conversion then fold", &separate.bounds, &cpu);
        assert_bounds("fused conversion", &fused.bounds, &cpu);
        // An adapter may fuse the luma's multiply-adds in one kernel only, and
        // the smoothing's sums carry that difference into a few ulp.
        for (p, (a, b)) in fused.bounds.iter().zip(&separate.bounds).enumerate() {
            for (a, b) in [(a.0, b.0), (a.1, b.1)] {
                let apart = a.to_bits().abs_diff(b.to_bits());
                assert!(apart <= 8, "pixel {p}: {a} is {apart} ulp from {b}");
            }
        }
    }
}

mod stages {
    use focusforge_core::fuse::range_projection::SmoothedRange;
    use focusforge_core::tile::Sample;
    use focusforge_gpu::device::shared_device_or_skip;
    use focusforge_gpu::fuse::FusionPipelines;
    use focusforge_gpu::fuse::range_projection::run_stages;

    use super::assert_bounds;
    use crate::common::noise;

    /// What one correction changed, over one tile.
    struct Changed {
        /// Per pixel, whether the CPU moved any sample.
        pixels: Vec<bool>,
        /// Samples the CPU raised.
        raised: usize,
        /// Samples the CPU lowered.
        lowered: usize,
        /// Samples the device's composite holds differently from its input.
        device_moved: usize,
    }

    /// Runs the CPU correction and the kernels on the same `composite` and
    /// `frames` and asserts stage parity: the bounds and their coverage, every
    /// sample within 1 LSB of the CPU's, and the composite's own bits in every
    /// alpha sample and every pixel no frame covers. `narrows` marks a `u16`
    /// composite.
    fn parity<O: Sample>(
        label: &str,
        (w, h): (usize, usize),
        frames: &[Vec<f32>],
        coverage: &[Option<Vec<bool>>],
        composite: &[O],
        radius: u32,
        narrows: bool,
    ) -> Changed {
        let shared = shared_device_or_skip().expect("the caller found a device");
        let pixels = w * h;
        let spp = composite.len() / pixels;
        let mut range = SmoothedRange::new(w as u32, h as u32, radius);
        for (i, samples) in frames.iter().enumerate() {
            range.fold(samples, coverage.get(i).and_then(|c| c.as_deref()));
        }
        let mut cpu = composite.to_vec();
        range.apply(&mut cpu);
        let wide: Vec<f32> = composite.iter().map(|v| v.widen()).collect();
        let gpu = run_stages(
            shared,
            &FusionPipelines::new(),
            &wide,
            frames,
            coverage,
            (w as u32, h as u32),
            radius,
            narrows,
        )
        .expect("gpu stages");

        let label = format!("{label} {w}x{h}x{spp} r={radius}");
        assert_bounds(&label, &gpu.bounds, &range);
        let mut changed = Changed {
            pixels: vec![false; pixels],
            raised: 0,
            lowered: 0,
            device_moved: 0,
        };
        for (i, (&g, c)) in gpu.composite.iter().zip(&cpu).enumerate() {
            let (p, channel) = (i / spp, i % spp);
            let narrowed = if narrows {
                (g.clamp(0.0, 65535.0) + 0.5).floor()
            } else {
                g
            };
            assert!(
                (narrowed - c.widen()).abs() <= 1.0,
                "{label}: sample {i} is {g} against {}",
                c.widen()
            );
            let alpha = spp.is_multiple_of(2) && channel == spp - 1;
            if alpha || !range.bounds().0[p].is_finite() {
                assert_eq!(
                    g.to_bits(),
                    wide[i].to_bits(),
                    "{label}: sample {i} is kept"
                );
            }
            changed.pixels[p] |= c.widen() != wide[i];
            changed.raised += usize::from(c.widen() > wide[i]);
            changed.lowered += usize::from(c.widen() < wide[i]);
            changed.device_moved += usize::from(g.to_bits() != wide[i].to_bits());
        }
        changed
    }

    /// `composite` as `f32`, moved off the whole levels by 0, 0.3 or 0.7.
    fn fractional(composite: &[u16]) -> Vec<f32> {
        composite
            .iter()
            .enumerate()
            .map(|(i, &v)| f32::from(v) + [0.0, 0.3, 0.7][i % 3])
            .collect()
    }

    /// [`parity`] at every radius for the `u16` composite and for an `f32` one
    /// with fractional values; `check` sees every run.
    fn every_radius(
        label: &str,
        size: (usize, usize),
        frames: &[Vec<f32>],
        coverage: &[Option<Vec<bool>>],
        composite: &[u16],
        check: impl Fn(&Changed),
    ) {
        if shared_device_or_skip().is_none() {
            return;
        }
        let fractional = fractional(composite);
        for radius in 2..=8 {
            let u16_label = format!("{label} u16");
            check(&parity(
                &u16_label, size, frames, coverage, composite, radius, true,
            ));
            let f32_label = format!("{label} f32");
            check(&parity(
                &f32_label,
                size,
                frames,
                coverage,
                &fractional,
                radius,
                false,
            ));
        }
    }

    /// `w x h x spp` samples from `value(x, y, c)`.
    fn image<T>(
        (w, h, spp): (usize, usize, usize),
        value: impl Fn(usize, usize, usize) -> T,
    ) -> Vec<T> {
        (0..w * h * spp)
            .map(|i| value(i / spp % w, i / spp / w, i % spp))
            .collect()
    }

    /// Grain of up to `amplitude` levels, its own per sample and `seed`.
    fn grain(x: usize, y: usize, c: usize, seed: u32, amplitude: u32) -> u32 {
        noise(x as u32, y as u32, c as u32, seed) % amplitude
    }

    /// Three textured frames around 30000, 36000 and 42000.
    fn spread_frames(size: (usize, usize, usize)) -> Vec<Vec<f32>> {
        (0..3)
            .map(|f| {
                image(size, |x, y, c| {
                    (30000 + 6000 * f + 700 * c as u32 + grain(x, y, c, f, 1500)) as f32
                })
            })
            .collect()
    }

    /// A textured composite at 35000, inside [`spread_frames`]' range, with
    /// `outside(x, y)` set to its own level.
    fn composite_over(
        size: (usize, usize, usize),
        outside: impl Fn(usize, usize) -> Option<u32>,
    ) -> Vec<u16> {
        image(size, |x, y, c| {
            let level = outside(x, y).unwrap_or(35000);
            (level + 700 * c as u32 + grain(x, y, c, 9, 600)) as u16
        })
    }

    #[test]
    fn corrections_in_both_directions_touching_every_edge() {
        // A border below the frames' range, then one above it; the centre lies
        // more than the widest window's reach inside.
        const SIZE: usize = 72;
        let border = |x: usize, y: usize| x < 10 || y < 10 || x >= SIZE - 10 || y >= SIZE - 10;
        for (level, raises) in [(8000, true), (60000, false)] {
            for spp in 1..=4 {
                let size = (SIZE, SIZE, spp);
                every_radius(
                    "edge ring",
                    (SIZE, SIZE),
                    &spread_frames(size),
                    &[None, None, None],
                    &composite_over(size, |x, y| border(x, y).then_some(level)),
                    |changed| {
                        let edge = (0..SIZE).flat_map(|i| {
                            [i, (SIZE - 1) * SIZE + i, i * SIZE, i * SIZE + SIZE - 1]
                        });
                        for p in edge {
                            assert!(changed.pixels[p], "({}, {})", p % SIZE, p / SIZE);
                        }
                        assert!(!changed.pixels[SIZE / 2 * SIZE + SIZE / 2], "the centre");
                        assert_eq!(changed.raised > 0, raises);
                        assert_eq!(changed.lowered > 0, !raises);
                    },
                );
            }
        }
    }

    #[test]
    fn uncovered_strip_and_corner_with_nan_under_the_mask() {
        const SIZE: usize = 48;
        let corner = |x: usize, y: usize| x < 8 && y < 8;
        let coverage: Vec<Option<Vec<bool>>> = (0..3)
            .map(|f| {
                Some(image((SIZE, SIZE, 1), |x, y, _| {
                    !corner(x, y) && (f != 1 || x >= 14)
                }))
            })
            .collect();
        for spp in 1..=4 {
            let size = (SIZE, SIZE, spp);
            let mut frames = spread_frames(size);
            for (samples, covered) in frames.iter_mut().zip(&coverage) {
                let covered = covered.as_ref().expect("masked");
                for (i, sample) in samples.iter_mut().enumerate() {
                    if !covered[i / spp] {
                        *sample = f32::NAN;
                    }
                }
            }
            every_radius(
                "uncovered",
                (SIZE, SIZE),
                &frames,
                &coverage,
                &composite_over(size, |x, _| (x < 24).then_some(9000)),
                |changed| assert!(changed.raised > 0),
            );
        }
    }

    #[test]
    fn a_flat_stack_is_left_as_it_is() {
        if shared_device_or_skip().is_none() {
            return;
        }
        const COVERED: [Option<Vec<bool>>; 3] = [None, None, None];
        for spp in 1..=4 {
            let size = (24, 20, spp);
            let frames = vec![image(size, |_, _, _| 20000.0f32); 3];
            let composite = image(size, |_, _, _| 20000u16);
            let between_levels = fractional(&composite);
            for radius in 2..=8 {
                let changed = parity(
                    "flat u16",
                    (24, 20),
                    &frames,
                    &COVERED,
                    &composite,
                    radius,
                    true,
                );
                assert_eq!(
                    (changed.raised, changed.lowered, changed.device_moved),
                    (0, 0, 0),
                    "spp={spp} r={radius}"
                );
                parity(
                    "flat f32",
                    (24, 20),
                    &frames,
                    &COVERED,
                    &between_levels,
                    radius,
                    false,
                );
            }
        }
    }

    #[test]
    fn tiles_narrower_than_the_window() {
        for (w, h) in [(9, 7), (1, 30), (30, 1), (3, 3)] {
            for spp in 1..=4 {
                let size = (w, h, spp);
                every_radius(
                    "narrow",
                    (w, h),
                    &spread_frames(size),
                    &[None, None, None],
                    &composite_over(size, |_, _| Some(12000)),
                    |changed| assert!(changed.pixels.iter().all(|&c| c)),
                );
            }
        }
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
        // Flat stripes near 40000, where each frame sits 0 to 2 ulp from the
        // stripe's base and the composite from 1 ulp below to 3 above it.
        const STRIPE: usize = 17;
        let size = (12 * STRIPE, 40, 3);
        let base = |x: usize| 40000.0 + 9.37 * (x / STRIPE) as f32;
        let frames: Vec<Vec<f32>> = (0..3)
            .map(|f| {
                image(size, |x, _, _| {
                    ulps_from(base(x), ((f + x / STRIPE) % 3) as i32)
                })
            })
            .collect();
        let composite = image(size, |x, _, _| {
            ulps_from(base(x), [-1, 0, 1, 2, 3][x / STRIPE % 5])
        });
        for radius in 2..=8 {
            parity(
                "ulp noise",
                (size.0, size.1),
                &frames,
                &[None, None, None],
                &composite,
                radius,
                false,
            );
        }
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
                let wide = widen(&narrow);
                for (kind, transforms) in both_alignments() {
                    for radius in [2, 4, 8] {
                        let label = format!("{layout}, {scene}, {kind}");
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
                            (n, n),
                            &transforms,
                            rect,
                            spp,
                            3,
                            radius,
                        );
                    }
                }
            }
        }
    }
}
