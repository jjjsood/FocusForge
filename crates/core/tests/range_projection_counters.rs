// SPDX-License-Identifier: GPL-3.0-only

//! Its own test binary: the second-pass counters are process-wide and the test
//! asserts exact deltas, so no other test may fuse with range projection in
//! its process.

use focusforge_core::algorithm::{StackAlgorithm, TileCtx};
use focusforge_core::fuse::laplacian::Laplacian;
use focusforge_core::params::{ParamValue, ParamValues};
use focusforge_core::test_algorithms::MemStack;
use focusforge_core::tile::Rect;
use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};

/// A bright disc on dark ground, sharp in the first of four gray frames and
/// box-blurred by growing radii in the others, so the collapse overshoots the
/// frames' luma range around the disc.
fn disc_frames(size: i64, blurs: [i64; 4]) -> MemStack<u16> {
    let sharp: Vec<f32> = (0..size * size)
        .map(|p| {
            let (dx, dy) = (p % size - size / 2, p / size - size / 2);
            if dx * dx + dy * dy <= 100 {
                60000.0
            } else {
                20000.0
            }
        })
        .collect();
    let blur = |plane: &[f32], radius: i64, horizontal: bool| -> Vec<f32> {
        (0..size * size)
            .map(|p| {
                let (x, y) = (p % size, p / size);
                let sum: f32 = (-radius..=radius)
                    .map(|d| {
                        let (sx, sy) = if horizontal { (x + d, y) } else { (x, y + d) };
                        plane[(sy.clamp(0, size - 1) * size + sx.clamp(0, size - 1)) as usize]
                    })
                    .sum();
                sum / (2 * radius + 1) as f32
            })
            .collect()
    };
    let frames = blurs
        .iter()
        .map(|&r| {
            let plane = blur(&blur(&sharp, r, true), r, false);
            plane.iter().flat_map(|&v| [v.round() as u16; 3]).collect()
        })
        .collect();
    MemStack::new(size as u32, size as u32, 3, frames)
}

fn laplacian_cfg(range_projection: bool) -> ParamValues {
    let mut cfg = ParamValues::new();
    cfg.insert("levels".to_string(), ParamValue::Int(3));
    cfg.insert(
        "range-projection".to_string(),
        ParamValue::Bool(range_projection),
    );
    cfg
}

/// The second-pass frame-tiles and nanoseconds one fuse of `stack` recorded.
fn second_pass(stack: &MemStack<u16>, range_projection: bool, f32_output: bool) -> (u64, u64) {
    let rect = Rect::new(0, 0, stack.width, stack.height);
    let ctx = TileCtx::on_demand(rect, stack.frames.len(), 3, stack);
    let cfg = laplacian_cfg(range_projection);
    enable_trace_accounting();
    let before = timing_snapshot().expect("enabled accounting");
    if f32_output {
        Laplacian.fuse_f32(&ctx, &cfg).expect("fuse");
    } else {
        Laplacian.fuse(&ctx, &cfg).expect("fuse");
    }
    let after = timing_snapshot().expect("enabled accounting");
    (
        after.range_second_pass_frame_tiles - before.range_second_pass_frame_tiles,
        after.range_second_pass_ns - before.range_second_pass_ns,
    )
}

#[test]
fn range_projection_second_pass_counters() {
    let ring = disc_frames(96, [0, 5, 10, 14]);
    let flat = MemStack::new(
        96,
        96,
        3,
        (0..4).map(|f| vec![30000u16 + f; 96 * 96 * 3]).collect(),
    );
    for f32_output in [false, true] {
        let label = if f32_output { "f32" } else { "u16" };
        let (frame_tiles, ns) = second_pass(&ring, true, f32_output);
        // The overshoot sits below frame 0's luma, the lowest around the disc,
        // so frame 0 alone is read again, not all four.
        assert_eq!(
            frame_tiles, 1,
            "{label}: only the voted frame is read again"
        );
        assert!(ns > 0, "{label}: the second pass takes time");
        assert_eq!(
            second_pass(&ring, false, f32_output),
            (0, 0),
            "{label}: parameter off"
        );
        assert_eq!(
            second_pass(&flat, true, f32_output),
            (0, 0),
            "{label}: nothing opens"
        );
    }
}
