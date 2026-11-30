// SPDX-License-Identifier: GPL-3.0-or-later

//! The blend kernel against `focusforge_core::retouch::blend::apply`, over
//! `fixtures/mantis-512`. Integer throughout on both sides, so the expected
//! worst |delta| is exactly 0.

use focusforge_core::io::TiffStack;
use focusforge_core::project::{BrushMode, Op, Point, StrokeSource};
use focusforge_core::retouch::blend;
use focusforge_core::tile::Rect;
use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};
use focusforge_core::zmap::ZMapInfo;
use focusforge_gpu::blend::{BlendError, Blender};
use focusforge_gpu::device::{SharedDevice, shared_device_or_skip};
use focusforge_gpu::pack::packed_len;

use crate::common::{self, frame_samples, worst_delta};

const OUT_FRAME: usize = 1;
const SRC_FRAME: usize = 6;

fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

fn pt(x: i32, y: i32) -> Point {
    Point { x, y }
}

fn stroke(path: Vec<Point>, radius: f32, softness: f32) -> Op {
    Op::frame_stroke(SRC_FRAME as u16, path, radius, softness)
}

fn blender(shared: &SharedDevice) -> Blender {
    Blender::new(shared.device(), shared.queue())
}

/// What the device blend of one segment cost, from the process-wide counters.
#[derive(Debug, Default, Clone, Copy)]
struct Work {
    buffer_creations: u64,
    pipeline_creations: u64,
    submissions: u64,
    upload_bytes: u64,
    readback_bytes: u64,
}

/// What one device-versus-CPU blend left behind.
struct Outcome {
    /// What the device blend cost.
    work: Work,
    /// Worst |delta| between device and CPU samples.
    worst: i32,
    /// Samples the CPU blend changed.
    changed: usize,
    /// Pixels of `region` with a non-zero scaled alpha that the CPU left as
    /// they were.
    untouched: usize,
}

/// `region`'s samples of the source frame, at `spp` samples a pixel.
fn source_frame(stack: &TiffStack, region: Rect, spp: usize) -> Vec<u16> {
    let native = stack.header(0).samples_per_pixel as usize;
    frame_samples(stack, SRC_FRAME, region, spp, native)
}

/// `region`'s samples of a rendered checkpoint: the output frame with a
/// stroke from the source frame already blended in, so it equals neither.
fn checkpoint_samples(stack: &TiffStack, region: Rect, spp: usize) -> Vec<u16> {
    let native = stack.header(0).samples_per_pixel as usize;
    let info = ZMapInfo::new(512, 512, 8).unwrap();
    let mut rendered = frame_samples(stack, OUT_FRAME, region, spp, native);
    let frame = source_frame(stack, region, spp);
    let (x, y) = (region.x as i32, region.y as i32);
    let (w, h) = (region.width as i32, region.height as i32);
    let earlier = styled(
        vec![pt(x + w / 4, y + h / 2), pt(x + 3 * w / 4, y + h / 2)],
        30.0,
        0.5,
        BrushMode::Normal,
        0.7,
    );
    blend::apply(&earlier, info, region, &mut rendered, region, &frame, spp)
        .expect("render the checkpoint");
    assert_ne!(rendered, frame, "the checkpoint differs from the frame");
    rendered
}

/// Blends `op` over `out_rect`'s samples, on the device and on the CPU,
/// reading `src` over `region`.
#[allow(clippy::too_many_arguments)]
fn parity_case(
    stack: &TiffStack,
    blender: &Blender,
    label: &str,
    op: &Op,
    out_rect: Rect,
    region: Rect,
    src: &[u16],
    spp: usize,
) -> Outcome {
    let native = stack.header(0).samples_per_pixel as usize;
    let info = ZMapInfo::new(512, 512, 8).unwrap();
    let base = frame_samples(stack, OUT_FRAME, out_rect, spp, native);

    let mut cpu = base.clone();
    blend::apply(op, info, out_rect, &mut cpu, region, src, spp).expect("cpu blend");
    let mut gpu = base.clone();
    enable_trace_accounting();
    let before = timing_snapshot().expect("accounting is enabled");
    blender
        .apply(op, info, out_rect, &mut gpu, region, src, spp)
        .expect("gpu blend");
    let after = timing_snapshot().expect("accounting is enabled");
    let work = Work {
        buffer_creations: after.buffer_creations - before.buffer_creations,
        pipeline_creations: after.pipeline_creations - before.pipeline_creations,
        submissions: after.cpu_submissions - before.cpu_submissions,
        upload_bytes: after.upload_bytes - before.upload_bytes,
        readback_bytes: after.readback_bytes - before.readback_bytes,
    };

    let (worst, at) = worst_delta(&gpu, &cpu);
    let changed = cpu.iter().zip(&base).filter(|(c, b)| c != b).count();
    let Op::BrushStroke { opacity, .. } = op else {
        unreachable!("parity cases are brush strokes")
    };
    let q = u64::from(blend::opacity_q16(*opacity));
    let mut untouched = 0;
    for y in region.y..region.y + region.height {
        for x in region.x..region.x + region.width {
            let alpha = u64::from(blend::alpha(op, info, x, y).unwrap());
            if (alpha * q + 32768) >> 16 == 0 {
                continue;
            }
            let at = ((y - out_rect.y) as usize * out_rect.width as usize
                + (x - out_rect.x) as usize)
                * spp;
            untouched += usize::from(cpu[at..at + spp] == base[at..at + spp]);
        }
    }
    println!("blend {label}: worst |delta|={worst} at sample {at}, {changed} samples changed");
    Outcome {
        work,
        worst,
        changed,
        untouched,
    }
}

/// The median, in microseconds, of the `runs` timings of `f` that returned
/// `true`, or `None` when none did, and the number of runs that returned `false`.
fn median_micros(runs: usize, mut f: impl FnMut() -> bool) -> (Option<f64>, usize) {
    let mut times = Vec::new();
    for _ in 0..runs {
        let started = std::time::Instant::now();
        if f() {
            times.push(started.elapsed().as_secs_f64() * 1e6);
        }
    }
    times.sort_by(f64::total_cmp);
    (times.get(times.len() / 2).copied(), runs - times.len())
}

/// Prints the median CPU and device blend time of a one-segment stroke over
/// its footprint at each brush radius, and the smallest blend buffer, in
/// samples, where the device is faster. Three untimed device blends warm the
/// device up first. A device blend that returns an error is counted, not
/// timed; a row where every one failed counts as the device not faster.
#[test]
#[ignore = "measurement: CPU and device blend time per live-tick region size"]
fn blend_cost_by_region_area() {
    const RUNS: usize = 20;
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let blender = blender(shared);
    let stack = common::open_stack();
    let info = ZMapInfo::new(512, 512, 8).unwrap();
    let native = stack.header(0).samples_per_pixel as usize;
    let spp = 3;

    let mut crossover: Option<usize> = None;
    for mode in [BrushMode::Normal, BrushMode::Detail] {
        println!("{mode:?}: radius, samples, cpu us, device us, device errors");
        let mut mode_crossover: Option<usize> = None;
        for radius in [8.0f32, 16.0, 32.0, 64.0, 128.0, 256.0] {
            let op = styled(vec![pt(251, 256), pt(261, 256)], radius, 0.5, mode, 1.0);
            let footprint = blend::grow(rect(251, 256, 11, 1), radius.ceil() as u32 + 1, info);
            let margin = blend::read_margin(&op, info).expect("a valid stroke");
            let out_rect = blend::grow(footprint, margin, info);
            let src = source_frame(&stack, out_rect, spp);
            let base = frame_samples(&stack, OUT_FRAME, out_rect, spp, native);
            let samples = base.len();

            let mut device_blend = || {
                let mut out = base.clone();
                blender
                    .apply(&op, info, out_rect, &mut out, out_rect, &src, spp)
                    .is_ok()
            };
            let warm_up_errors = (0..3).filter(|_| !device_blend()).count();
            let (cpu, _) = median_micros(RUNS, || {
                let mut out = base.clone();
                blend::apply(&op, info, out_rect, &mut out, out_rect, &src, spp)
                    .expect("cpu blend");
                true
            });
            let cpu = cpu.expect("the CPU blend never fails");
            let (device, errors) = median_micros(RUNS, &mut device_blend);
            let errors = errors + warm_up_errors;
            let device_text = device.map_or("-".to_string(), |us| format!("{us:.0}"));
            println!("{radius}, {samples}, {cpu:.0}, {device_text}, {errors}");
            if device.is_some_and(|us| us < cpu) && mode_crossover.is_none() {
                mode_crossover = Some(samples);
            }
        }
        println!("{mode:?}: the device is faster from {mode_crossover:?} samples");
        crossover = crossover.max(mode_crossover);
    }
    println!("the device is faster from {crossover:?} samples in both modes");
}

const MODES: [BrushMode; 4] = [
    BrushMode::Normal,
    BrushMode::Lighten,
    BrushMode::Darken,
    BrushMode::Detail,
];

type Place = (&'static str, Rect, Rect, Vec<(&'static str, Vec<Point>)>);

/// The regions and paths the parity cases cover: a region at the origin, and
/// one at a non-zero origin inside a larger output rect; each with a path
/// crossing the region's edge, a single point, a serpentine of short segments
/// reaching 60 px past the region, most of them out of each pixel's reach,
/// and a path doubling back.
fn places() -> Vec<Place> {
    let regions = [
        ("origin", rect(0, 0, 128, 96), rect(0, 0, 128, 96)),
        ("offset", rect(40, 30, 300, 200), rect(97, 61, 150, 120)),
    ];
    regions
        .into_iter()
        .map(|(place, out_rect, region)| {
            let (x, y) = (region.x as i32, region.y as i32);
            let (w, h) = (region.width as i32, region.height as i32);
            let paths = vec![
                (
                    "crossing the edge",
                    vec![
                        pt(x - 20, y + h / 2),
                        pt(x + w / 2, y + h / 3),
                        pt(x + w + 20, y + h / 2),
                    ],
                ),
                ("one point", vec![pt(x + w / 2, y + h / 2)]),
                (
                    "serpentine",
                    (0..(h + 120) / 24)
                        .flat_map(|row| {
                            let along = (-60..w + 60).step_by(6);
                            let xs: Vec<i32> = if row % 2 == 0 {
                                along.collect()
                            } else {
                                along.rev().collect()
                            };
                            xs.into_iter().map(move |dx| pt(x + dx, y - 60 + row * 24))
                        })
                        .collect(),
                ),
                (
                    "doubling back",
                    vec![
                        pt(x + 10, y + 10),
                        pt(x + w - 10, y + h - 10),
                        pt(x + 10, y + 10),
                        pt(x + w / 2, y + h - 5),
                    ],
                ),
            ];
            (place, out_rect, region, paths)
        })
        .collect()
}

#[test]
fn blend_parity_matches_cpu() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let blender = blender(shared);

    let stack = common::open_stack();
    let mut touched = 0;
    for (place, out_rect, region, paths) in places() {
        for spp in [3, 1] {
            for softness in [0.0f32, 0.5, 1.0] {
                for radius in [1.5f32, 12.0, 40.0] {
                    for (shape, path) in &paths {
                        let op = stroke(path.clone(), radius, softness);
                        let label =
                            format!("{place} spp {spp} soft {softness} radius {radius} {shape}");
                        let src = source_frame(&stack, region, spp);
                        let case =
                            parity_case(&stack, &blender, &label, &op, out_rect, region, &src, spp);
                        assert_eq!(case.worst, 0, "{label}: expected bit-exact agreement");
                        touched += 1;
                    }
                }
            }
        }
    }
    println!("blend parity: {touched} cases, all exact");
}

/// A 64 x 64 fixture tile placed at `at` in a map as large as the kernel's
/// coordinate range, blended on the device and on the CPU.
fn bounds_case(
    blender: &Blender,
    label: &str,
    at: (u32, u32),
    op: &Op,
) -> Result<(i32, Vec<u16>), BlendError> {
    let stack = common::open_stack();
    let native = stack.header(0).samples_per_pixel as usize;
    let info = ZMapInfo::new(16_384, 16_384, 8).unwrap();
    let tile = rect(at.0, at.1, 64, 64);
    let fixture = rect(0, 0, 64, 64);
    let base = frame_samples(&stack, OUT_FRAME, fixture, native, native);
    let src = frame_samples(&stack, SRC_FRAME, fixture, native, native);

    let mut gpu = base.clone();
    blender.apply(op, info, tile, &mut gpu, tile, &src, native)?;
    let mut cpu = base.clone();
    blend::apply(op, info, tile, &mut cpu, tile, &src, native).expect("cpu blend");
    let (worst, _) = worst_delta(&gpu, &cpu);
    let changed = cpu.iter().zip(&base).filter(|(c, b)| c != b).count();
    println!("blend bounds {label}: worst |delta|={worst}, {changed} samples changed");
    assert_ne!(changed, 0, "{label}: the stroke must blend something");
    Ok((worst, base))
}

#[test]
fn blend_parity_at_the_kernel_bounds() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let blender = blender(shared);
    let lim = 16_383;

    let accepted = [
        (
            "far corner",
            (16_320, 16_320),
            stroke(
                vec![pt(lim, lim), pt(16_340, 16_350), pt(lim, 16_330)],
                12.0,
                0.5,
            ),
        ),
        (
            "negative extreme, long segment",
            (0, 0),
            stroke(vec![pt(-lim, -lim), pt(30, 30)], 40.0, 1.0),
        ),
        (
            "anti-diagonal across the range",
            (0, 0),
            stroke(vec![pt(lim, -lim), pt(-lim, lim)], 40.0, 0.5),
        ),
        (
            "radius under 4096, soft",
            (0, 0),
            stroke(vec![pt(2_800, 2_800)], 4_095.9, 1.0),
        ),
        (
            "radius under 4096, long segment",
            (0, 0),
            stroke(vec![pt(-2_000, 3_000), pt(2_800, 2_800)], 4_095.9, 0.3),
        ),
    ];
    for (label, at, op) in &accepted {
        let (worst, _) =
            bounds_case(&blender, label, *at, op).unwrap_or_else(|err| panic!("{label}: {err}"));
        assert_eq!(worst, 0, "{label}: expected bit-exact agreement");
    }

    let refused = [
        (
            "radius 4096",
            (0, 0),
            stroke(vec![pt(30, 30)], 4_096.0, 0.5),
            "radius",
        ),
        (
            "endpoint at 2^14",
            (0, 0),
            stroke(vec![pt(30, 30), pt(16_384, 30)], 40.0, 0.5),
            "coordinate",
        ),
        (
            "endpoint at -2^14",
            (0, 0),
            stroke(vec![pt(30, 30), pt(30, -16_384)], 40.0, 0.5),
            "coordinate",
        ),
    ];
    for (label, at, op, limit) in &refused {
        match bounds_case(&blender, label, *at, op) {
            Err(BlendError::Refused { limit: got, .. }) => assert_eq!(got, *limit, "{label}"),
            Err(other) => panic!("{label}: expected a refusal, got {other}"),
            Ok(_) => panic!("{label}: expected a refusal"),
        }
    }

    // A region pixel at 2^14 is refused too, with `out` untouched.
    let info = ZMapInfo::new(16_400, 64, 8).unwrap();
    let tile = rect(16_380, 0, 8, 8);
    let op = stroke(vec![pt(16_383, 4)], 6.0, 0.5);
    let base: Vec<u16> = (0..8 * 8).map(|i| i * 9).collect();
    let mut out = base.clone();
    let err = blender
        .apply(&op, info, tile, &mut out, tile, &[7; 64], 1)
        .expect_err("region reaching 2^14");
    assert!(
        matches!(
            err,
            BlendError::Refused {
                limit: "coordinate",
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(out, base, "a refused stroke leaves `out` untouched");
}

#[test]
fn blend_refuses_oversized_region() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let blender = blender(shared);
    let limit = shared.limits().max_storage_buffer_binding_size;

    // One more sample a pixel than a binding holds over a 512 x 512 region.
    let pixels = 512u64 * 512;
    let spp = (limit / (pixels * 4) + 1) as usize;
    let region = rect(0, 0, 512, 512);
    let info = ZMapInfo::new(512, 512, 8).unwrap();
    let op = stroke(vec![pt(256, 256)], 400.0, 0.5);
    let len = pixels as usize * spp;
    let base: Vec<u16> = (0..len).map(|i| (i % 65_536) as u16).collect();
    let mut out = base.clone();
    let err = blender
        .apply(&op, info, region, &mut out, region, &vec![9; len], spp)
        .expect_err("a region past the binding limit");
    match err {
        BlendError::Refused {
            limit: "buffer", ..
        } => {}
        other => panic!("expected a buffer refusal, got {other}"),
    }
    assert_eq!(out, base, "a refused region is not truncated or blended");
}

fn styled(path: Vec<Point>, radius: f32, softness: f32, mode: BrushMode, opacity: f32) -> Op {
    Op::BrushStroke {
        source: StrokeSource::Frame(SRC_FRAME as u16),
        path,
        radius,
        softness,
        mode,
        opacity,
    }
}

/// Every blend mode at the opacity and softness extremes, over every place
/// and path, with `source` giving the samples read from. Returns the number of
/// cases, all bit-exact.
fn per_mode_cases(
    stack: &TiffStack,
    blender: &Blender,
    source: impl Fn(&TiffStack, Rect, usize) -> Vec<u16>,
) -> usize {
    // (opacity, softness): three opacities at softness 0.5, then the two
    // softness extremes at full opacity.
    let settings = [
        (1.0f32, 0.5f32),
        (0.5, 0.5),
        (0.01, 0.5),
        (1.0, 0.0),
        (1.0, 1.0),
    ];
    let mut cases = 0;
    for mode in MODES {
        let mut changed = [0usize; 5];
        let mut untouched = 0;
        for (place, out_rect, region, paths) in places() {
            for spp in [3, 1] {
                for (n, (opacity, softness)) in settings.into_iter().enumerate() {
                    for radius in [1.5f32, 12.0, 40.0] {
                        for (shape, path) in &paths {
                            let op = styled(path.clone(), radius, softness, mode, opacity);
                            let label = format!(
                                "{mode:?} opacity {opacity} {place} spp {spp} soft {softness} radius {radius} {shape}"
                            );
                            let src = source(stack, region, spp);
                            let case = parity_case(
                                stack, blender, &label, &op, out_rect, region, &src, spp,
                            );
                            assert_eq!(case.worst, 0, "{label}: expected bit-exact agreement");
                            changed[n] += case.changed;
                            untouched += case.untouched;
                            cases += 1;
                        }
                    }
                }
            }
        }
        println!(
            "{mode:?}: changed samples per setting {changed:?}, {untouched} pixels left untouched"
        );
        assert!(
            changed.iter().all(|&c| c > 0),
            "{mode:?} changes samples at every setting"
        );
        if matches!(mode, BrushMode::Lighten | BrushMode::Darken) {
            assert!(
                untouched > 0,
                "{mode:?} leaves a pixel with alpha untouched"
            );
        }
    }
    cases
}

#[test]
fn blend_parity_per_mode_matches_cpu() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let blender = blender(shared);
    let stack = common::open_stack();

    let mut cases = per_mode_cases(&stack, &blender, source_frame);

    // The largest f32 below 1.0 is Q16 full: the kernel takes it, as the CPU blend does.
    let region = rect(0, 0, 128, 96);
    let op = styled(
        vec![pt(64, 48)],
        12.0,
        0.5,
        BrushMode::Normal,
        1.0 - f32::EPSILON / 2.0,
    );
    let src = source_frame(&stack, region, 3);
    let case = parity_case(
        &stack,
        &blender,
        "Normal at Q16 full",
        &op,
        region,
        region,
        &src,
        3,
    );
    assert_eq!(case.worst, 0, "an opacity that rounds to Q16 full is exact");
    cases += 1;
    println!("blend parity per mode: {cases} cases, all exact");
    assert_eq!(cases, 961);
}

#[test]
fn blend_parity_from_a_checkpoint_source() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let blender = blender(shared);
    let stack = common::open_stack();

    let cases = per_mode_cases(&stack, &blender, checkpoint_samples);
    println!("blend parity from a checkpoint source: {cases} cases, all exact");
    assert_eq!(cases, 960);
}

#[test]
fn blend_refuses_a_detail_margin_past_the_coordinate_range() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let blender = blender(shared);
    let info = ZMapInfo::new(16_400, 64, 8).unwrap();
    let tile = rect(16_370, 0, 30, 8);
    let base: Vec<u16> = (0..30 * 8).map(|i| i * 9).collect();
    let src = vec![7u16; 30 * 8];

    // The footprint ends below 2^14, so Normal blends there.
    let normal = styled(vec![pt(16_372, 4)], 6.0, 0.5, BrushMode::Normal, 1.0);
    let mut out = base.clone();
    blender
        .apply(&normal, info, tile, &mut out, tile, &src, 1)
        .expect("Normal blends below the coordinate range");
    assert_ne!(out, base, "the Normal stroke changed samples");

    let detail = styled(vec![pt(16_372, 4)], 6.0, 0.5, BrushMode::Detail, 1.0);
    let mut out = base.clone();
    let err = blender
        .apply(&detail, info, tile, &mut out, tile, &src, 1)
        .expect_err("a read margin reaching 2^14");
    assert!(
        matches!(
            err,
            BlendError::Refused {
                limit: "coordinate",
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(out, base, "a refused stroke leaves `out` untouched");
}

/// A one-point stroke of `mode` at `at`.
fn point_stroke(mode: BrushMode, at: (i32, i32), radius: f32) -> Op {
    styled(vec![pt(at.0, at.1)], radius, 0.5, mode, 1.0)
}

/// A segment at a size the blender has already seen creates no buffer or
/// pipeline and makes one submission.
fn assert_retained(label: &str, work: Work) {
    assert_eq!(work.pipeline_creations, 0, "{label}: no pipeline is built");
    assert_eq!(work.buffer_creations, 0, "{label}: no buffer is created");
    assert_eq!(
        work.submissions, 1,
        "{label}: the passes and the readback copy are one submission"
    );
}

/// `region` blended at `spp` by `blender`, exact against the CPU twin.
fn exact_segment(
    stack: &TiffStack,
    blender: &Blender,
    label: &str,
    op: &Op,
    region: Rect,
    spp: usize,
) -> Work {
    let src = source_frame(stack, region, spp);
    let case = parity_case(stack, blender, label, op, region, region, &src, spp);
    assert_eq!(case.worst, 0, "{label}: expected bit-exact agreement");
    case.work
}

#[test]
fn blend_detail_segment_submits_once_into_retained_buffers() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let stack = common::open_stack();

    for mode in MODES {
        // The second segment at a size, and the first through a clone.
        let retained = blender(shared);
        let region = rect(0, 0, 128, 96);
        let op = point_stroke(mode, (64, 48), 20.0);
        let first = exact_segment(
            &stack,
            &retained,
            &format!("{mode:?} first"),
            &op,
            region,
            3,
        );
        assert_ne!(
            first.buffer_creations, 0,
            "{mode:?}: the first segment allocates"
        );
        let repeat = exact_segment(
            &stack,
            &retained,
            &format!("{mode:?} repeat"),
            &op,
            region,
            3,
        );
        assert_retained(&format!("{mode:?} repeat"), repeat);
        let clone = retained.clone();
        let through = exact_segment(&stack, &clone, &format!("{mode:?} clone"), &op, region, 3);
        assert_retained(&format!("{mode:?} clone"), through);

        // Rows of an odd number of samples end the packed stream in a padded
        // half word; a one-pixel rect has a single sample a channel.
        for (label, region, at, spp) in [
            ("odd width, spp 1", rect(0, 0, 127, 95), (60, 40), 1),
            ("odd width, spp 3", rect(0, 0, 127, 95), (60, 40), 3),
            ("one pixel, spp 1", rect(100, 100, 1, 1), (100, 100), 1),
            ("one pixel, spp 3", rect(100, 100, 1, 1), (100, 100), 3),
        ] {
            let blender = blender(shared);
            let op = point_stroke(mode, at, 300.0);
            let label = format!("{mode:?} {label}");
            exact_segment(&stack, &blender, &label, &op, region, spp);
            let repeat = exact_segment(&stack, &blender, &label, &op, region, spp);
            assert_retained(&label, repeat);
        }

        // Squares of these sides through one blender: a size inside the
        // retained band re-creates nothing, one past four times in either
        // direction re-creates, and every segment is one submission.
        let blender = blender(shared);
        for (side, in_band) in [
            (64, None),
            (48, Some(true)),
            (24, Some(false)),
            (100, Some(false)),
            (90, Some(true)),
        ] {
            let label = format!("{mode:?} {side} x {side}");
            let region = rect(0, 0, side, side);
            let centre = side as i32 / 2;
            let op = point_stroke(mode, (centre, centre), 300.0);
            let work = exact_segment(&stack, &blender, &label, &op, region, 1);
            assert_eq!(work.pipeline_creations, 0, "{label}");
            assert_eq!(work.submissions, 1, "{label}");
            match in_band {
                Some(true) => assert_eq!(work.buffer_creations, 0, "{label}: inside the band"),
                Some(false) => assert_ne!(work.buffer_creations, 0, "{label}: outside the band"),
                None => {}
            }
        }
    }
}

/// Bytes of a segment's uniforms by mode: the widen and narrow parameters
/// (16 each; the output's are written once), the box passes (32 each), the
/// Detail target and the blend (48 each).
fn uniform_bytes(mode: BrushMode) -> u64 {
    match mode {
        BrushMode::Detail => 3 * 16 + 4 * 32 + 2 * 48,
        _ => 2 * 16 + 48,
    }
}

/// A path of one point is one segment of 16 bytes.
const SEGMENT_BYTES: u64 = 16;

#[test]
fn blend_moves_two_bytes_per_sample() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let stack = common::open_stack();
    let info = ZMapInfo::new(512, 512, 8).unwrap();
    let samples = |rect: Rect, spp: usize| rect.width as usize * rect.height as usize * spp;

    let (mut even, mut odd) = (false, false);
    // Whole regions, one with an even and one with an odd sample count, and a
    // small stroke whose Detail read rects reach past its active rect.
    for (region, at, radius, spp) in [
        (rect(0, 0, 128, 96), (64, 48), 300.0, 1),
        (rect(0, 0, 127, 95), (60, 40), 300.0, 3),
        (rect(20, 15, 200, 150), (100, 70), 12.0, 3),
    ] {
        for mode in MODES {
            let blender = blender(shared);
            let op = point_stroke(mode, at, radius);
            let label = format!("{mode:?} {region:?} spp {spp}");
            let src = source_frame(&stack, region, spp);
            let case = parity_case(&stack, &blender, &label, &op, region, region, &src, spp);
            assert_eq!(case.worst, 0, "{label}: expected bit-exact agreement");

            let footprint = blend::footprint(&op, info)
                .expect("a valid stroke")
                .expect("a footprint");
            let active = region.intersect(footprint).expect("the stroke is in view");
            let margin = blend::read_margin(&op, info).expect("a valid stroke");
            let read = blend::grow(active, margin, info)
                .intersect(region)
                .expect("inside the region");
            let n = samples(active, spp);
            even |= n % 2 == 0;
            odd |= n % 2 == 1;
            let images = if mode == BrushMode::Detail {
                packed_len(n) + 2 * packed_len(samples(read, spp))
            } else {
                2 * packed_len(n)
            };
            let work = case.work;
            assert_eq!(
                work.upload_bytes,
                images as u64 + SEGMENT_BYTES + uniform_bytes(mode),
                "{label}: uploaded bytes"
            );
            assert_eq!(
                work.readback_bytes,
                packed_len(n) as u64,
                "{label}: read back bytes"
            );
        }
    }
    assert!(even && odd, "an even and an odd sample count are covered");
}
