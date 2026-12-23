// SPDX-License-Identifier: GPL-3.0-only

//! The display kernel against its rayon twin, over
//! `fixtures/mantis-512/golden`. Expected worst |delta| is exactly 0 --
//! integer throughout on both sides -- so a non-zero delta is a
//! finding to investigate, not tolerance to spend.

use focusforge_core::display::{overlay_cpu, tonemap_cpu, zmap_index_scale};
use focusforge_core::io::TiffStack;
use focusforge_core::project::{Op, Point};
use focusforge_core::retouch::{ModeConditions, overlay_colors};
use focusforge_core::tile::Rect;
use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};
use focusforge_core::zmap::{NO_SOURCE, ZMapReader, overlay_table};
use focusforge_gpu::device::shared_device_or_skip;
use focusforge_gpu::display::{DisplayRenderer, DisplayTexture, read_display_texture};

use crate::common::{self, worst_delta};

fn golden_dir() -> std::path::PathBuf {
    common::mantis_512_dir().join("golden")
}

#[test]
fn tonemap_matches_cpu() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };

    let dir = golden_dir();

    // The composite path: `fixtures/mantis-512/golden/laplacian.tif`,
    // 512x512x3.
    let composite =
        TiffStack::open_files(&[dir.join("laplacian.tif")]).expect("open golden composite");
    let (width, height) = composite.dimensions();
    let rect = Rect::new(0, 0, width, height);
    let spp = composite.header(0).samples_per_pixel;
    let mut composite_samples = vec![0u16; (width * height * spp) as usize];
    composite
        .read_tile_into(0, rect, &mut composite_samples)
        .expect("read golden composite");

    let mut renderer = DisplayRenderer::new(shared.device());
    let target = DisplayTexture::new(shared.device(), width, height);
    renderer
        .render(
            shared.device(),
            shared.queue(),
            &target,
            &composite_samples,
            spp,
            0,
        )
        .expect("the draw succeeds");
    let gpu_bytes =
        read_display_texture(shared.device(), shared.queue(), &target).expect("display readback");

    let mut cpu_bytes = vec![0u8; (width * height * 4) as usize];
    tonemap_cpu(&composite_samples, width, height, spp, 0, &mut cpu_bytes);

    let (worst, worst_index) = worst_delta(&gpu_bytes, &cpu_bytes);
    println!("tonemap composite parity: worst |delta|={worst} at byte index {worst_index}");
    assert_eq!(
        worst, 0,
        "expected bit-exact agreement -- integer-only on both sides"
    );

    // The Z-Map path: `fixtures/mantis-512/golden/laplacian-zmap.tif`,
    // 512x512x1, frames=8 -> index_scale=9362.
    let zmap = ZMapReader::open(&dir.join("laplacian-zmap.tif")).expect("open golden zmap");
    let (zwidth, zheight) = zmap.dimensions();
    let zrect = Rect::new(0, 0, zwidth, zheight);
    let mut indices = vec![0u16; (zwidth * zheight) as usize];
    zmap.read_tile_into(zrect, &mut indices)
        .expect("read golden zmap");
    let index_scale = zmap_index_scale(zmap.frame_count());
    assert_eq!(index_scale, 9362, "frames=8 -> 65535 / 7");

    let ztarget = DisplayTexture::new(shared.device(), zwidth, zheight);
    renderer
        .render(
            shared.device(),
            shared.queue(),
            &ztarget,
            &indices,
            1,
            index_scale,
        )
        .expect("the draw succeeds");
    let zgpu_bytes =
        read_display_texture(shared.device(), shared.queue(), &ztarget).expect("display readback");

    let mut zcpu_bytes = vec![0u8; (zwidth * zheight * 4) as usize];
    tonemap_cpu(&indices, zwidth, zheight, 1, index_scale, &mut zcpu_bytes);

    let (zworst, zworst_index) = worst_delta(&zgpu_bytes, &zcpu_bytes);
    println!("tonemap zmap parity: worst |delta|={zworst} at byte index {zworst_index}");
    assert_eq!(
        zworst, 0,
        "expected bit-exact agreement -- integer-only on both sides"
    );
}

/// A draw above 65,535 workgroups of 64 invocations (4,194,240 texels), with
/// sides that are not multiples of the 8 x 8 workgroup, so the kernel's
/// bounds guard runs on both axes. The golden 512 x 512 planes are tiled to
/// size, sampled at `(x % 512, y % 512)`.
#[test]
fn tonemap_matches_cpu_above_the_one_dimensional_dispatch_ceiling() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let (width, height) = (2563u32, 2565u32);
    assert!(width * height > 65_535 * 64);

    let dir = golden_dir();
    let composite =
        TiffStack::open_files(&[dir.join("laplacian.tif")]).expect("open golden composite");
    let tile = composite
        .read_tile(0, Rect::new(0, 0, 512, 512))
        .expect("read golden composite");
    let zmap = ZMapReader::open(&dir.join("laplacian-zmap.tif")).expect("open golden zmap");
    let mut zmap_tile = vec![0u16; 512 * 512];
    zmap.read_tile_into(Rect::new(0, 0, 512, 512), &mut zmap_tile)
        .expect("read golden zmap");
    let index_scale = zmap_index_scale(zmap.frame_count());

    let tiled_pixel = |x: u32, y: u32| ((y % 512) * 512 + (x % 512)) as usize;
    let mut samples = Vec::with_capacity((width * height * 3) as usize);
    let mut indices = Vec::with_capacity((width * height) as usize);
    for y in 0..height {
        for x in 0..width {
            let p = tiled_pixel(x, y);
            samples.extend_from_slice(&tile.samples[p * 3..p * 3 + 3]);
            indices.push(zmap_tile[p]);
        }
    }

    let mut renderer = DisplayRenderer::new(shared.device());
    for (label, src, spp, scale) in [
        ("composite", &samples, 3u32, 0u32),
        ("zmap", &indices, 1, index_scale),
    ] {
        let target = DisplayTexture::new(shared.device(), width, height);
        renderer
            .render(shared.device(), shared.queue(), &target, src, spp, scale)
            .expect("the draw succeeds");
        let gpu_bytes = read_display_texture(shared.device(), shared.queue(), &target)
            .expect("display readback");
        let mut cpu_bytes = vec![0u8; (width * height * 4) as usize];
        tonemap_cpu(src, width, height, spp, scale, &mut cpu_bytes);

        let (worst, worst_index) = worst_delta(&gpu_bytes, &cpu_bytes);
        println!(
            "tonemap {label} {width}x{height} parity: worst |delta|={worst} at byte index \
             {worst_index}"
        );
        assert_eq!(
            worst, 0,
            "expected bit-exact agreement -- integer-only on both sides"
        );
    }
}

#[test]
fn tonemap_matches_cpu_at_the_extremes() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };

    // Full black, full white, and every 0xNN00/0xNNFF pair straddling an
    // 8-bit step.
    let mut values: Vec<u16> = vec![0, 65535];
    for hi in 0u16..=255 {
        values.push(hi * 256);
        values.push(hi * 256 + 255);
    }

    // A viewport width that is not a multiple of 64 px, so the readback's
    // row padding is exercised.
    let width = 77u32;
    let pixel_count = values.len();
    let height = (pixel_count as u32).div_ceil(width);
    let total_pixels = (width * height) as usize;

    let mut samples = vec![0u16; total_pixels * 3];
    for (i, chunk) in samples.chunks_exact_mut(3).enumerate() {
        let v = values[i % values.len()];
        chunk[0] = v;
        chunk[1] = v;
        chunk[2] = v;
    }

    let mut renderer = DisplayRenderer::new(shared.device());
    let target = DisplayTexture::new(shared.device(), width, height);
    renderer
        .render(shared.device(), shared.queue(), &target, &samples, 3, 0)
        .expect("the draw succeeds");
    let gpu_bytes =
        read_display_texture(shared.device(), shared.queue(), &target).expect("display readback");

    let mut cpu_bytes = vec![0u8; total_pixels * 4];
    tonemap_cpu(&samples, width, height, 3, 0, &mut cpu_bytes);

    let (worst, worst_index) = worst_delta(&gpu_bytes, &cpu_bytes);
    println!("tonemap extremes parity: worst |delta|={worst} at byte index {worst_index}");
    assert_eq!(
        worst, 0,
        "expected bit-exact agreement at the extremes -- integer-only on both sides"
    );

    assert_eq!(cpu_bytes[0], 0, "0 must reduce to 0 (full black)");
    let white_pixel_byte = 4; // values[1] == 65535, the second pixel
    assert_eq!(
        cpu_bytes[white_pixel_byte], 255,
        "65535 must reduce to 255 (full white)"
    );
}

/// One [`DisplayRenderer`] reused across a large RGB draw, a small mono draw
/// with an odd sample count, and back to a mid-size RGB draw -- a
/// source-buffer shrink and grow plus a channel-count switch, all through
/// the one retained state. Every draw stays bit-exact against `tonemap_cpu`.
#[test]
fn a_reused_renderer_matches_cpu_after_shrinking_and_switching_channels() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let mut renderer = DisplayRenderer::new(shared.device());

    // (width, height, samples_per_pixel, index_scale) -- 77x13 = 1001
    // samples, odd.
    let draws: [(u32, u32, u32, u32); 3] =
        [(2563, 2565, 3, 0), (77, 13, 1, 9362), (512, 512, 3, 0)];

    for (width, height, spp, scale) in draws {
        let total = (width * height * spp) as usize;
        let samples: Vec<u16> = (0..total).map(|i| (i % 65536) as u16).collect();

        let target = DisplayTexture::new(shared.device(), width, height);
        renderer
            .render(
                shared.device(),
                shared.queue(),
                &target,
                &samples,
                spp,
                scale,
            )
            .expect("the draw succeeds");
        let gpu_bytes = read_display_texture(shared.device(), shared.queue(), &target)
            .expect("display readback");

        let mut cpu_bytes = vec![0u8; (width * height * 4) as usize];
        tonemap_cpu(&samples, width, height, spp, scale, &mut cpu_bytes);

        let (worst, worst_index) = worst_delta(&gpu_bytes, &cpu_bytes);
        println!(
            "reused renderer {width}x{height} spp={spp}: worst |delta|={worst} at byte index \
             {worst_index}"
        );
        assert_eq!(
            worst, 0,
            "expected bit-exact agreement -- integer-only on both sides"
        );
    }
}

/// The overlay entry point against `overlay_cpu` through one retained
/// [`DisplayRenderer`], on two crops, at every blend opacity, solo off and on,
/// without texel weights and with weights spanning 0 to 255.
/// A render at a size already drawn builds no pipeline and creates no buffer;
/// the first at the smaller second size re-creates the two source buffers.
#[test]
fn overlay_parity_matches_cpu() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    enable_trace_accounting();

    let dir = golden_dir();
    let composite =
        TiffStack::open_files(&[dir.join("laplacian.tif")]).expect("open golden composite");
    let zmap = ZMapReader::open(&dir.join("laplacian-zmap.tif")).expect("open golden zmap");

    let sources = zmap.frame_count();
    let stroke = Op::frame_stroke(
        2,
        vec![Point { x: 0, y: 12 }, Point { x: 30, y: 20 }],
        9.0,
        0.6,
    );
    let mut renderer = DisplayRenderer::new(shared.device());
    for (width, height) in [(37, 23), (9, 5)] {
        let crop = Rect::new(3, 5, width, height);
        assert!(!crop.width.is_multiple_of(8) && !crop.height.is_multiple_of(8));

        let mut composite_samples = vec![0u16; (crop.width * crop.height * 3) as usize];
        composite
            .read_tile_into(0, crop, &mut composite_samples)
            .expect("read golden composite crop");
        let mut indices = vec![0u16; (crop.width * crop.height) as usize];
        zmap.read_tile_into(crop, &mut indices)
            .expect("read golden zmap crop");
        // Force a couple of pixels to NO_SOURCE, which the golden map does
        // not itself contain.
        indices[0] = NO_SOURCE;
        indices[5] = NO_SOURCE;

        let varied: Vec<u8> = (0..indices.len()).map(|i| (i * 85 % 256) as u8).collect();
        assert!(varied.contains(&0) && varied.contains(&255));

        let mut first_at_size = true;
        for alpha in [0u8, 166, 255] {
            for solo in [None, Some(3u16)] {
                let table = overlay_table(sources, solo);
                let mut colors = vec![[0u8; 3]; indices.len()];
                overlay_colors(
                    std::slice::from_ref(&stroke),
                    zmap.info(),
                    crop,
                    std::num::NonZeroU32::MIN,
                    &ModeConditions::default(),
                    &table,
                    &|_| None,
                    &indices,
                    &mut colors,
                );

                for weights in [&[][..], &varied] {
                    let weighted = !weights.is_empty();
                    let target = DisplayTexture::new(shared.device(), crop.width, crop.height);
                    let before = timing_snapshot().expect("accounting is enabled");
                    renderer
                        .render_overlay(
                            shared.device(),
                            shared.queue(),
                            &target,
                            &composite_samples,
                            &colors,
                            weights,
                            alpha,
                        )
                        .expect("the draw succeeds");
                    let after = timing_snapshot().expect("accounting is enabled");
                    assert_eq!(
                        after.pipeline_creations - before.pipeline_creations,
                        0,
                        "{width}x{height} alpha={alpha} solo={solo:?}: the overlay pipeline is retained"
                    );
                    assert_eq!(
                        after.buffer_creations - before.buffer_creations,
                        if first_at_size { 2 } else { 0 },
                        "{width}x{height} alpha={alpha} solo={solo:?}: the composite and colour \
                     buffers are created once per size"
                    );
                    first_at_size = false;
                    let gpu_bytes = read_display_texture(shared.device(), shared.queue(), &target)
                        .expect("display readback");

                    let mut cpu_bytes = vec![0u8; (crop.width * crop.height * 4) as usize];
                    overlay_cpu(
                        &composite_samples,
                        &colors,
                        weights,
                        crop.width,
                        crop.height,
                        alpha,
                        &mut cpu_bytes,
                    );

                    let (worst, worst_index) = worst_delta(&gpu_bytes, &cpu_bytes);
                    println!(
                        "overlay parity {width}x{height} alpha={alpha} solo={solo:?} weighted={weighted}: worst \
                     |delta|={worst} at byte index {worst_index}"
                    );
                    assert_eq!(
                        worst, 0,
                        "expected bit-exact agreement -- integer-only on both sides"
                    );
                }
            }
        }
    }
}

/// The `rect` rows of a row-major `full` image of `width` pixels with
/// `per_pixel` samples each.
fn crop_rows<T: Copy>(full: &[T], width: u32, per_pixel: u32, rect: Rect) -> Vec<T> {
    let row = (width * per_pixel) as usize;
    let (x0, x1) = (
        (rect.x * per_pixel) as usize,
        ((rect.x + rect.width) * per_pixel) as usize,
    );
    (rect.y..rect.y + rect.height)
        .flat_map(|y| {
            full[y as usize * row + x0..y as usize * row + x1]
                .iter()
                .copied()
        })
        .collect()
}

/// `base` with the `rect` texels taken from `patch`, both `width` pixels wide
/// RGBA.
fn paste_rect(base: &[u8], patch: &[u8], width: u32, rect: Rect) -> Vec<u8> {
    let mut merged = base.to_vec();
    for y in rect.y..rect.y + rect.height {
        let at = ((y * width + rect.x) * 4) as usize;
        let len = (rect.width * 4) as usize;
        merged[at..at + len].copy_from_slice(&patch[at..at + len]);
    }
    merged
}

/// The tone-map and the overlay kernels over a sub-rect of a texture a prior
/// full render filled from another pattern: the rect equals the CPU twin's
/// whole-image output cropped, every texel outside it is what the prior render
/// left. The rects have an odd origin and touch the right and bottom edge.
#[test]
fn display_subrect_matches_cpu() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let composite = TiffStack::open_files(&[golden_dir().join("laplacian.tif")])
        .expect("open golden composite");
    let (width, height) = (37u32, 23u32);
    let read = |x, y| {
        let at = Rect::new(x, y, width, height);
        let mut samples = vec![0u16; (width * height * 3) as usize];
        composite
            .read_tile_into(0, at, &mut samples)
            .expect("read golden composite crop");
        samples
    };
    let (prior, fresh) = (read(3, 5), read(101, 77));
    let colors_of = |salt: u32| -> Vec<[u8; 3]> {
        (0..width * height)
            .map(|i| {
                let v = i.wrapping_mul(2654435761).wrapping_add(salt);
                [v as u8, (v >> 8) as u8, (v >> 16) as u8]
            })
            .collect()
    };
    let (prior_colors, fresh_colors) = (colors_of(1), colors_of(2));
    let alpha = 166u8;

    let mut renderer = DisplayRenderer::new(shared.device());
    let tonemap = |samples: &[u16]| {
        let mut bytes = vec![0u8; (width * height * 4) as usize];
        tonemap_cpu(samples, width, height, 3, 0, &mut bytes);
        bytes
    };
    let overlaid = |samples: &[u16], colors: &[[u8; 3]]| {
        let mut bytes = vec![0u8; (width * height * 4) as usize];
        overlay_cpu(samples, colors, &[], width, height, alpha, &mut bytes);
        bytes
    };
    for (label, rect) in [
        ("odd origin", Rect::new(5, 3, 11, 9)),
        (
            "right and bottom edge",
            Rect::new(width - 9, height - 6, 9, 6),
        ),
    ] {
        let target = DisplayTexture::new(shared.device(), width, height);
        renderer
            .render(shared.device(), shared.queue(), &target, &prior, 3, 0)
            .expect("the draw succeeds");
        renderer
            .render_rect(
                shared.device(),
                shared.queue(),
                &target,
                rect,
                &crop_rows(&fresh, width, 3, rect),
                3,
                0,
            )
            .expect("the draw succeeds");
        let gpu = read_display_texture(shared.device(), shared.queue(), &target)
            .expect("display readback");
        let expected = paste_rect(&tonemap(&prior), &tonemap(&fresh), width, rect);
        assert_eq!(
            worst_delta(&gpu, &expected).0,
            0,
            "tone-map, {label}: the rect follows the twin, the rest keeps the prior render"
        );

        let target = DisplayTexture::new(shared.device(), width, height);
        renderer
            .render_overlay(
                shared.device(),
                shared.queue(),
                &target,
                &prior,
                &prior_colors,
                &[],
                alpha,
            )
            .expect("the draw succeeds");
        renderer
            .render_overlay_rect(
                shared.device(),
                shared.queue(),
                &target,
                rect,
                &crop_rows(&fresh, width, 3, rect),
                &crop_rows(&fresh_colors, width, 1, rect),
                &[],
                alpha,
            )
            .expect("the draw succeeds");
        let gpu = read_display_texture(shared.device(), shared.queue(), &target)
            .expect("display readback");
        let expected = paste_rect(
            &overlaid(&prior, &prior_colors),
            &overlaid(&fresh, &fresh_colors),
            width,
            rect,
        );
        assert_eq!(
            worst_delta(&gpu, &expected).0,
            0,
            "overlay, {label}: the rect follows the twin, the rest keeps the prior render"
        );
    }
}

/// `texels` (`width` x `height` RGBA) with every texel moved by `(dx, dy)`:
/// the overlap of the old and new positions is rewritten, the rest keeps its
/// value.
fn shift_rows(texels: &[u8], width: u32, height: u32, (dx, dy): (i32, i32)) -> Vec<u8> {
    let mut shifted = texels.to_vec();
    for y in 0..height as i32 {
        for x in 0..width as i32 {
            let (to_x, to_y) = (x + dx, y + dy);
            if (0..width as i32).contains(&to_x) && (0..height as i32).contains(&to_y) {
                let from = ((y as u32 * width + x as u32) * 4) as usize;
                let to = ((to_y as u32 * width + to_x as u32) * 4) as usize;
                shifted[to..to + 4].copy_from_slice(&texels[from..from + 4]);
            }
        }
    }
    shifted
}

/// The texture shift moves every texel of the overlap exactly like a CPU row
/// shift and leaves the texels outside it as they were. The texture is odd
/// sized and each shift moves it on both axes; a shift of a whole extent or
/// more changes nothing.
#[test]
fn display_shift_moves_texels_like_a_row_shift() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let composite = TiffStack::open_files(&[golden_dir().join("laplacian.tif")])
        .expect("open golden composite");
    let (width, height) = (37u32, 23u32);
    let mut samples = vec![0u16; (width * height * 3) as usize];
    composite
        .read_tile_into(0, Rect::new(3, 5, width, height), &mut samples)
        .expect("read golden composite crop");
    let mut rendered = vec![0u8; (width * height * 4) as usize];
    tonemap_cpu(&samples, width, height, 3, 0, &mut rendered);

    let mut renderer = DisplayRenderer::new(shared.device());
    for shift in [
        (5, -3),
        (-1, 7),
        (0, 0),
        (width as i32, 2),
        (3, -(height as i32)),
    ] {
        let target = DisplayTexture::new(shared.device(), width, height);
        renderer
            .render(shared.device(), shared.queue(), &target, &samples, 3, 0)
            .expect("the draw succeeds");
        renderer.shift(shared.device(), shared.queue(), &target, shift);
        let gpu = read_display_texture(shared.device(), shared.queue(), &target)
            .expect("display readback");
        assert_eq!(
            worst_delta(&gpu, &shift_rows(&rendered, width, height, shift)).0,
            0,
            "shift {shift:?}: the overlap moves like a row shift, the rest keeps its texels"
        );
    }
}

/// Copies `rect`'s rows out of a `width`-wide RGBA8 texture readback.
fn texture_region(bytes: &[u8], width: u32, rect: Rect) -> Vec<u8> {
    let mut out = Vec::with_capacity((rect.width * rect.height * 4) as usize);
    for row in rect.y..rect.y + rect.height {
        let start = ((row * width + rect.x) * 4) as usize;
        out.extend_from_slice(&bytes[start..start + (rect.width * 4) as usize]);
    }
    out
}

/// A publish writes its samples to the device without a host repack on a
/// little-endian host, and its overlay colours as exactly one 4-byte word
/// each, for an odd-sample rect inside a larger target.
#[cfg(target_endian = "little")]
#[test]
fn display_publish_repacks_no_samples() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    enable_trace_accounting();
    let (device, queue) = (shared.device(), shared.queue());
    let (target_width, target_height) = (20u32, 12u32);
    let rect = Rect::new(3, 2, 7, 5);
    let pixels = (rect.width * rect.height) as usize;
    let full_pixels = (target_width * target_height) as usize;
    let mut renderer = DisplayRenderer::new(device);

    // The dither follows the texel's place in the target, so the twin tones the
    // whole frame and the rect is cut from it.
    for spp in [1u32, 3] {
        let full: Vec<u16> = (0..full_pixels * spp as usize)
            .map(|i| (i as u16).wrapping_mul(1861).wrapping_add(300))
            .collect();
        let samples = crop_rows(&full, target_width, spp, rect);
        assert_eq!(samples.len() % 2, 1, "spp {spp}: an odd sample count");
        let target = DisplayTexture::new(device, target_width, target_height);
        let before = timing_snapshot().expect("accounting is enabled");
        renderer
            .render_rect(device, queue, &target, rect, &samples, spp, 0)
            .expect("the draw succeeds");
        let after = timing_snapshot().expect("accounting is enabled");
        assert_eq!(
            after.packed_bytes - before.packed_bytes,
            0,
            "spp {spp}: a publish repacks no samples"
        );
        let gpu = read_display_texture(device, queue, &target).expect("display readback");
        let mut cpu = vec![0u8; full_pixels * 4];
        tonemap_cpu(&full, target_width, target_height, spp, 0, &mut cpu);
        assert_eq!(
            texture_region(&gpu, target_width, rect),
            texture_region(&cpu, target_width, rect),
            "spp {spp}: the texture equals the CPU tonemap"
        );
    }

    let full_composite: Vec<u16> = (0..full_pixels * 3)
        .map(|i| (i as u16).wrapping_mul(977).wrapping_add(41))
        .collect();
    let full_colors: Vec<[u8; 3]> = (0..full_pixels)
        .map(|i| [(i as u8).wrapping_mul(7), 255 - i as u8, 90])
        .collect();
    let composite = crop_rows(&full_composite, target_width, 3, rect);
    let colors = crop_rows(&full_colors, target_width, 1, rect);
    let target = DisplayTexture::new(device, target_width, target_height);
    let before = timing_snapshot().expect("accounting is enabled");
    renderer
        .render_overlay_rect(device, queue, &target, rect, &composite, &colors, &[], 166)
        .expect("the draw succeeds");
    let after = timing_snapshot().expect("accounting is enabled");
    assert_eq!(
        after.packed_bytes - before.packed_bytes,
        4 * pixels as u64,
        "an overlay publish packs 4 bytes per colour and nothing else"
    );
    let gpu = read_display_texture(device, queue, &target).expect("display readback");
    let mut cpu = vec![0u8; full_pixels * 4];
    overlay_cpu(
        &full_composite,
        &full_colors,
        &[],
        target_width,
        target_height,
        166,
        &mut cpu,
    );
    assert_eq!(
        texture_region(&gpu, target_width, rect),
        texture_region(&cpu, target_width, rect),
        "the overlay texture equals the CPU overlay"
    );
}

/// Band and dirty-rect renders reuse the buffers a whole-view render made;
/// only a whole view that needs under a quarter of the held bytes re-creates
/// them smaller, and a band beyond the held bytes grows them. Every texture
/// equals the CPU twin. The target is odd sized.
#[test]
fn band_renders_reuse_the_whole_view_buffers() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    enable_trace_accounting();
    let (device, queue) = (shared.device(), shared.queue());
    let (big, small) = ((47u32, 39u32), (17u32, 9u32));
    let row_band = Rect::new(0, 10, big.0, 8);
    let column_band = Rect::new(20, 0, 1, big.1);
    let dirty = Rect::new(3, 2, 7, 5);
    // Each step: what it is, its target, its rect, and whether it creates the
    // buffers.
    let steps = [
        (
            "the first whole view",
            big,
            Rect::new(0, 0, big.0, big.1),
            true,
        ),
        ("a row band", big, row_band, false),
        (
            "a column band under a quarter of it",
            big,
            column_band,
            false,
        ),
        ("a dirty rect", big, dirty, false),
        (
            "the whole view again",
            big,
            Rect::new(0, 0, big.0, big.1),
            false,
        ),
        (
            "a whole view under a quarter",
            small,
            Rect::new(0, 0, small.0, small.1),
            true,
        ),
        ("a band above the held bytes", big, row_band, true),
    ];
    let textures = [
        DisplayTexture::new(device, big.0, big.1),
        DisplayTexture::new(device, small.0, small.1),
    ];
    // `spp` 0 is the overlay form, which holds two buffers.
    for (form, spp, buffers) in [("1 spp", 1u32, 1u64), ("3 spp", 3, 1), ("overlay", 0, 2)] {
        let per_pixel = if spp == 0 { 3 } else { spp };
        let images = [big, small].map(|(width, height)| {
            let texels = (width * height) as usize;
            let samples: Vec<u16> = (0..texels * per_pixel as usize)
                .map(|i| (i as u16).wrapping_mul(1861).wrapping_add(300))
                .collect();
            let colors: Vec<[u8; 3]> = (0..texels)
                .map(|i| [(i as u8).wrapping_mul(7), 255 - i as u8, 90])
                .collect();
            (samples, colors)
        });
        let twins = [big, small].map(|(width, height)| {
            let (samples, colors) = &images[usize::from((width, height) == small)];
            let mut cpu = vec![0u8; (width * height * 4) as usize];
            if spp == 0 {
                overlay_cpu(samples, colors, &[], width, height, 166, &mut cpu);
            } else {
                tonemap_cpu(samples, width, height, spp, 0, &mut cpu);
            }
            cpu
        });
        let mut renderer = DisplayRenderer::new(device);
        for (what, size, rect, recreates) in &steps {
            let at = usize::from(*size == small);
            let samples = crop_rows(&images[at].0, size.0, per_pixel, *rect);
            let before = timing_snapshot().expect("accounting is enabled");
            if spp == 0 {
                let colors = crop_rows(&images[at].1, size.0, 1, *rect);
                renderer
                    .render_overlay_rect(
                        device,
                        queue,
                        &textures[at],
                        *rect,
                        &samples,
                        &colors,
                        &[],
                        166,
                    )
                    .expect("the draw succeeds");
            } else {
                renderer
                    .render_rect(device, queue, &textures[at], *rect, &samples, spp, 0)
                    .expect("the draw succeeds");
            }
            let after = timing_snapshot().expect("accounting is enabled");
            let created = if *recreates { buffers } else { 0 };
            assert_eq!(
                after.allocation_operations - before.allocation_operations,
                created,
                "{form}, {what}: allocation operations"
            );
            assert_eq!(
                after.buffer_creations - before.buffer_creations,
                created,
                "{form}, {what}: buffer creations"
            );
            let gpu = read_display_texture(device, queue, &textures[at]).expect("display readback");
            assert_eq!(
                texture_region(&gpu, size.0, *rect),
                texture_region(&twins[at], size.0, *rect),
                "{form}, {what}: the texture equals the CPU twin"
            );
        }
    }
}
