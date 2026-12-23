// SPDX-License-Identifier: GPL-3.0-only

//! What a refused allocation or upload does in the display renderer and the
//! brush preview: each test renders one pattern, refuses the next render of
//! another, and pins what the call and the read-back pane then show. Its own
//! binary because it arms process-wide refusals and fills the device.

#![cfg(feature = "gpu-tests")]

#[allow(dead_code)]
mod common;

use std::any::Any;
use std::num::NonZeroU32;
use std::panic::{AssertUnwindSafe, catch_unwind};

use focusforge_core::project::{BrushMode, Point};
use focusforge_core::retouch::preview::{
    BRUSH_PREVIEW_STRENGTH_Q16, BrushPreviewGrid, BrushPreviewSpec,
};
use focusforge_core::tile::Rect;
use focusforge_gpu::device::{GpuError, SharedDevice, shared_device_or_skip};
use focusforge_gpu::display::preview::{BrushPreviewRenderer, plan};
use focusforge_gpu::display::{DisplayRenderer, DisplayTexture, read_display_texture};
use focusforge_gpu::errors::take_out_of_memory_notice;
use focusforge_gpu::harness::{gpu_backend, refuse_allocations, refuse_uploads};

type Pixels = Result<Vec<u8>, String>;
type Draw = Result<(), GpuError>;

/// Disarms a refusal when dropped.
struct Armed(fn(Option<usize>));

impl Drop for Armed {
    fn drop(&mut self) {
        (self.0)(None);
    }
}

fn arm(refusal: fn(Option<usize>), after: usize) -> Option<Box<dyn Any>> {
    refusal(Some(after));
    Some(Box::new(Armed(refusal)))
}

fn samples(pattern: usize, count: usize) -> Vec<u16> {
    (0..count)
        .map(|i| ((i * 37 + pattern * 20_011) % 60_000) as u16 + 1_000)
        .collect()
}

fn colours(pattern: usize, count: usize) -> Vec<[u8; 3]> {
    (0..count)
        .map(|i| {
            let at = i + pattern * 91;
            [(at * 5) as u8, (at * 11) as u8, (at * 17) as u8]
        })
        .collect()
}

fn read(shared: &SharedDevice, target: &DisplayTexture) -> Pixels {
    read_display_texture(shared.device(), shared.queue(), target).map_err(|e| e.to_string())
}

fn classify(pixels: &Pixels, stale: &[u8], correct: &[u8]) -> &'static str {
    match pixels {
        Err(_) => "readback-error",
        Ok(p) if p == correct => "correct",
        Ok(p) if p == stale => "stale",
        Ok(p) if p.iter().all(|&b| b == 0) => "empty",
        Ok(_) => "mixed",
    }
}

/// Renders pattern 1 and then pattern 0 with `draw`, refuses a render of
/// pattern 1, and pins the outcome. The state of the refused render is the one
/// that holds pattern 0's retained buffers (`reuse_state`) or a fresh one.
/// `arm` returns `None` when no refusal could be produced. Returns what
/// [`take_out_of_memory_notice`] held right after the refused render.
#[allow(clippy::too_many_arguments)]
fn observe<S>(
    site: &str,
    shared: &SharedDevice,
    size: (u32, u32),
    reuse_state: bool,
    fresh: impl Fn() -> S,
    draw: impl Fn(&mut S, &DisplayTexture, usize) -> Draw,
    arm: impl FnOnce() -> Option<Box<dyn Any>>,
    expected: &str,
) -> bool {
    let target = DisplayTexture::new(shared.device(), size.0, size.1);
    let mut state = fresh();
    draw(&mut state, &target, 1).expect("an unrefused render succeeds");
    let correct = read(shared, &target).expect("an unrefused render reads back");
    draw(&mut state, &target, 0).expect("an unrefused render succeeds");
    let stale = read(shared, &target).expect("an unrefused render reads back");
    assert_ne!(stale, correct, "{site}: the two patterns differ");

    let mut refused_state = if reuse_state { None } else { Some(fresh()) };
    let _ = take_out_of_memory_notice();
    let Some(guard) = arm() else {
        println!("SKIP: {site}: no refusal arrived");
        return false;
    };
    let refused = catch_unwind(AssertUnwindSafe(|| {
        draw(refused_state.as_mut().unwrap_or(&mut state), &target, 1)
    }));
    let notice = take_out_of_memory_notice();
    drop(guard);
    let panicked = refused.is_err();
    let reported = matches!(refused, Ok(Err(_)));
    let class = classify(&read(shared, &target), &stale, &correct);

    let mut next = refused_state.unwrap_or(state);
    let recovers = catch_unwind(AssertUnwindSafe(|| {
        draw(&mut next, &target, 1).is_ok() && read(shared, &target).is_ok_and(|p| p == correct)
    }))
    .unwrap_or(false);
    let line = format!(
        "panic={} err={} pixels={class} recovers={}",
        yes(panicked),
        yes(reported),
        yes(recovers)
    );
    println!("outcome: {site} {line} notice={}", yes(notice));
    assert_eq!(line, expected, "{site}");
    notice
}

fn yes(flag: bool) -> &'static str {
    if flag { "yes" } else { "no" }
}

const DISPLAY: (u32, u32) = (64, 48);

fn draw_display(renderer: &mut DisplayRenderer, target: &DisplayTexture, pattern: usize) -> Draw {
    let shared = shared_device_or_skip().expect("a device was checked first");
    let src = samples(pattern, (target.width() * target.height() * 3) as usize);
    renderer.render(shared.device(), shared.queue(), target, &src, 3, 0)
}

fn draw_overlay(renderer: &mut DisplayRenderer, target: &DisplayTexture, pattern: usize) -> Draw {
    let shared = shared_device_or_skip().expect("a device was checked first");
    let texels = (target.width() * target.height()) as usize;
    renderer.render_overlay(
        shared.device(),
        shared.queue(),
        target,
        &samples(pattern, texels * 3),
        &colours(pattern, texels),
        &[],
        128,
    )
}

#[test]
fn display_source_upload() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let notice = observe(
        "display-source-upload",
        shared,
        DISPLAY,
        true,
        || DisplayRenderer::new(shared.device()),
        draw_display,
        || arm(refuse_uploads, 0),
        "panic=no err=yes pixels=stale recovers=yes",
    );
    assert!(notice, "a refused upload is an out-of-memory refusal");
    assert!(!take_out_of_memory_notice(), "one notice per refusal");
}

#[test]
fn display_overlay_colour_upload() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    // The composite upload passes, the colour upload is refused.
    observe(
        "display-overlay-colour-upload",
        shared,
        DISPLAY,
        true,
        || DisplayRenderer::new(shared.device()),
        draw_overlay,
        || arm(refuse_uploads, 1),
        "panic=no err=yes pixels=stale recovers=yes",
    );
}

#[test]
fn display_source_allocation() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    observe(
        "display-source-allocation",
        shared,
        DISPLAY,
        false,
        || DisplayRenderer::new(shared.device()),
        draw_display,
        || arm(refuse_allocations, 0),
        "panic=no err=yes pixels=stale recovers=yes",
    );
}

#[test]
fn display_texture_allocation() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let mut renderer = DisplayRenderer::new(shared.device());
    let good = DisplayTexture::new(shared.device(), DISPLAY.0, DISPLAY.1);
    draw_display(&mut renderer, &good, 1).expect("an unrefused render succeeds");
    let correct = read(shared, &good).expect("an unrefused render reads back");

    refuse_allocations(Some(0));
    let refused = DisplayTexture::new(shared.device(), DISPLAY.0, DISPLAY.1);
    refuse_allocations(None);
    let keeps_size = (refused.width(), refused.height()) == DISPLAY;
    let drawn = catch_unwind(AssertUnwindSafe(|| {
        draw_display(&mut renderer, &refused, 1)
    }));
    let panicked = drawn.is_err();
    let reported = matches!(drawn, Ok(Err(_)));
    let readback = catch_unwind(AssertUnwindSafe(|| read(shared, &refused)));
    let class = match &readback {
        Err(_) => "readback-panic",
        Ok(pixels) => classify(pixels, &[], &correct),
    };
    // A new texture on the same renderer draws again.
    let replacement = DisplayTexture::new(shared.device(), DISPLAY.0, DISPLAY.1);
    draw_display(&mut renderer, &replacement, 1).expect("a new texture draws");
    let recovers = read(shared, &replacement).is_ok_and(|p| p == correct);
    let line = format!(
        "panic={} err={} pixels={class} recovers={} size-kept={}",
        yes(panicked),
        yes(reported),
        yes(recovers),
        yes(keeps_size)
    );
    println!("outcome: display-texture-allocation {line}");
    assert_eq!(
        line,
        "panic=no err=yes pixels=readback-error recovers=yes size-kept=yes"
    );
}

const PREVIEW_SIZE: u32 = 64;

struct Preview {
    renderer: BrushPreviewRenderer,
    result: Vec<u16>,
}

fn grid(samples: &[u16]) -> BrushPreviewGrid<'_> {
    BrushPreviewGrid {
        rect: Rect::new(0, 0, PREVIEW_SIZE, PREVIEW_SIZE),
        step: NonZeroU32::MIN,
        samples_per_pixel: 3,
        samples,
    }
}

fn preview_plan(
    shared: &SharedDevice,
    pattern: usize,
) -> (focusforge_gpu::display::preview::BrushPreviewPlan, Vec<u16>) {
    let count = (PREVIEW_SIZE * PREVIEW_SIZE * 3) as usize;
    let source = samples(pattern, count);
    let result = vec![30_000u16; count];
    let brush = BrushPreviewSpec {
        centre: Point { x: 32, y: 32 },
        radius: 12.0,
        softness: 0.0,
        mode: BrushMode::Normal,
        opacity: 1.0,
    };
    let planned = plan(
        (PREVIEW_SIZE, PREVIEW_SIZE),
        &grid(&result),
        &grid(&source),
        &brush,
        BRUSH_PREVIEW_STRENGTH_Q16,
        shared.device().limits().max_storage_buffer_binding_size,
    )
    .expect("the brush plans")
    .expect("the brush covers texels");
    (planned, source)
}

fn preview_size(shared: &SharedDevice) -> (u32, u32) {
    let (planned, _) = preview_plan(shared, 0);
    (planned.layout.width, planned.layout.height)
}

fn draw_preview(preview: &mut Preview, target: &DisplayTexture, pattern: usize) -> Draw {
    let shared = shared_device_or_skip().expect("a device was checked first");
    let (planned, source) = preview_plan(shared, pattern);
    preview.renderer.render(
        shared.device(),
        shared.queue(),
        target,
        &planned,
        &grid(&preview.result),
        &grid(&source),
    )
}

fn fresh_preview(shared: &SharedDevice) -> Preview {
    Preview {
        renderer: BrushPreviewRenderer::new(shared.device()),
        result: vec![30_000u16; (PREVIEW_SIZE * PREVIEW_SIZE * 3) as usize],
    }
}

#[test]
fn preview_upload() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let notice = observe(
        "preview-upload",
        shared,
        preview_size(shared),
        true,
        || fresh_preview(shared),
        draw_preview,
        || arm(refuse_uploads, 0),
        "panic=no err=yes pixels=stale recovers=yes",
    );
    assert!(notice, "a refused upload is an out-of-memory refusal");
}

#[test]
fn preview_allocation() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    observe(
        "preview-allocation",
        shared,
        preview_size(shared),
        false,
        || fresh_preview(shared),
        draw_preview,
        || arm(refuse_allocations, 0),
        "panic=no err=yes pixels=stale recovers=yes",
    );
}

/// A refusal by the driver: ballast fills the device, then a fresh renderer
/// draws a 256 x 256 frame whose source buffer no longer fits.
#[test]
fn real_refusal() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let budget = gpu_backend()
        .expect("the shared device probes a backend")
        .device_budget()
        .bytes();
    observe(
        "real-refusal",
        shared,
        (256, 256),
        false,
        || DisplayRenderer::new(shared.device()),
        draw_display,
        || {
            let ballast = common::fill_until_refused(shared.device(), 2 * budget);
            if ballast.is_none() {
                println!("SKIP: no allocation was refused within twice the device budget");
            }
            ballast.map(|held| {
                println!(
                    "ballast held: {} MiB",
                    held.iter().map(wgpu::Buffer::size).sum::<u64>() >> 20
                );
                Box::new(held) as Box<dyn Any>
            })
        },
        "panic=no err=yes pixels=stale recovers=yes",
    );
}

/// A renderer built while every allocation is refused holds invalid params
/// buffers: its first draw reports the refusal, and the next draw on the same
/// renderer succeeds. A refused allocation is a validation error, so it raises
/// no out-of-memory notice.
#[test]
fn refused_construction_recovers() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let device = shared.device();
    let target = DisplayTexture::new(device, DISPLAY.0, DISPLAY.1);
    let mut reference = DisplayRenderer::new(device);
    draw_display(&mut reference, &target, 1).expect("an unrefused render succeeds");
    let correct = read(shared, &target).expect("an unrefused render reads back");

    let _ = take_out_of_memory_notice();
    refuse_allocations(Some(0));
    let mut renderer = DisplayRenderer::new(device);
    refuse_allocations(None);
    let target = DisplayTexture::new(device, DISPLAY.0, DISPLAY.1);
    assert!(
        draw_display(&mut renderer, &target, 1).is_err(),
        "the first draw reports the refused construction"
    );
    assert!(
        !take_out_of_memory_notice(),
        "a validation error is no notice"
    );
    draw_display(&mut renderer, &target, 1).expect("the next draw succeeds");
    assert_eq!(read(shared, &target).ok().as_ref(), Some(&correct));
    assert!(!take_out_of_memory_notice());

    let size = preview_size(shared);
    let target = DisplayTexture::new(device, size.0, size.1);
    let mut reference = fresh_preview(shared);
    draw_preview(&mut reference, &target, 1).expect("an unrefused render succeeds");
    let correct = read(shared, &target).expect("an unrefused render reads back");
    refuse_allocations(Some(0));
    let mut preview = fresh_preview(shared);
    refuse_allocations(None);
    let target = DisplayTexture::new(device, size.0, size.1);
    assert!(
        draw_preview(&mut preview, &target, 1).is_err(),
        "the first preview draw reports the refused construction"
    );
    assert!(!take_out_of_memory_notice());
    draw_preview(&mut preview, &target, 1).expect("the next preview draw succeeds");
    assert_eq!(read(shared, &target).ok().as_ref(), Some(&correct));
}
