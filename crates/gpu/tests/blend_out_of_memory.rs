// SPDX-License-Identifier: GPL-3.0-only

//! What a refused upload or allocation does in `Blender::apply`: the stroke
//! is applied unrefused, then a stroke of another source under a refusal,
//! compared with the host blend of the same stroke. Its own binary because it
//! arms process-wide refusals.

#![cfg(feature = "gpu-tests")]

use std::panic::{AssertUnwindSafe, catch_unwind};

use focusforge_core::project::{BrushMode, Op, Point, StrokeSource};
use focusforge_core::retouch::blend::apply as host_apply;
use focusforge_core::tile::Rect;
use focusforge_core::zmap::ZMapInfo;
use focusforge_gpu::blend::Blender;
use focusforge_gpu::device::shared_device_or_skip;
use focusforge_gpu::harness::{refuse_allocations, refuse_uploads};

const SIDE: u32 = 48;

fn stroke(mode: BrushMode) -> Op {
    Op::BrushStroke {
        source: StrokeSource::Frame(1),
        path: vec![Point { x: 24, y: 24 }],
        radius: 10.0,
        softness: 0.5,
        mode,
        opacity: 1.0,
    }
}

fn samples(seed: u32, spp: usize) -> Vec<u16> {
    (0..SIDE * SIDE * spp as u32)
        .map(|i| ((i * 97 + seed * 12_345) % 50_000) as u16 + 5_000)
        .collect()
}

/// Applies the stroke with `src` 0 unrefused, arms a refusal through `arm`,
/// applies it again with `src` 1 on a copy of the base, and names the outcome.
/// A refusal on a fresh blender (`fresh`) skips the unrefused first stroke.
fn outcome(mode: BrushMode, spp: usize, fresh: bool, arm: fn(Option<usize>)) -> String {
    let shared = shared_device_or_skip().expect("a device was checked first");
    let region = Rect::new(0, 0, SIDE, SIDE);
    let info = ZMapInfo::new(SIDE, SIDE, 2).expect("a valid map");
    let (op, base) = (stroke(mode), samples(7, spp));
    let (first, second) = (samples(0, spp), samples(1, spp));
    let blender = Blender::new(shared.device(), shared.queue());
    if !fresh {
        let mut out = base.clone();
        blender
            .apply(&op, info, region, &mut out, region, &first, spp)
            .expect("an unrefused blend succeeds");
    }
    let mut expected = base.clone();
    host_apply(&op, info, region, &mut expected, region, &second, spp).expect("the host blends");
    assert_ne!(expected, base, "the stroke changes the base");

    let mut out = base.clone();
    arm(Some(0));
    let result = catch_unwind(AssertUnwindSafe(|| {
        blender.apply(&op, info, region, &mut out, region, &second, spp)
    }));
    arm(None);
    let class = match result {
        Err(_) => "panic",
        Ok(Err(_)) if out == base => "err-out-unchanged",
        Ok(Err(_)) => "err-out-changed",
        Ok(Ok(())) if out == expected => "ok-equal",
        Ok(Ok(())) => "ok-differs",
    };
    let mut out = base.clone();
    let recovers = blender
        .apply(&op, info, region, &mut out, region, &second, spp)
        .is_ok()
        && out == expected;
    format!("{class} recovers={recovers}")
}

fn pin(site: &str, observed: String, expected: &str) {
    println!("outcome: {site} {observed}");
    assert_eq!(observed, expected, "{site}");
}

#[test]
fn normal_upload() {
    if shared_device_or_skip().is_none() {
        return;
    }
    let observed = outcome(BrushMode::Normal, 1, false, refuse_uploads);
    pin(
        "blend-normal-upload",
        observed,
        "err-out-unchanged recovers=true",
    );
}

#[test]
fn detail_upload() {
    if shared_device_or_skip().is_none() {
        return;
    }
    let observed = outcome(BrushMode::Detail, 3, false, refuse_uploads);
    pin(
        "blend-detail-upload",
        observed,
        "err-out-unchanged recovers=true",
    );
}

#[test]
fn normal_allocation() {
    if shared_device_or_skip().is_none() {
        return;
    }
    let observed = outcome(BrushMode::Normal, 1, true, refuse_allocations);
    pin(
        "blend-normal-allocation",
        observed,
        "err-out-unchanged recovers=true",
    );
}
