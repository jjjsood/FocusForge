// SPDX-License-Identifier: GPL-3.0-only
//
// The display kernel: a 16-to-8-bit reduction with ordered dither and no
// tone curve, one invocation per output pixel. Reproduces
// `crates/core/src/display/mod.rs` operator for operator -- integer
// throughout, no `f32` in the reduction path itself -- so the expected
// GPU/CPU delta is exactly 0.
//
// One kernel serves both panes: `samples_per_pixel == 1` is the Z-Map path
// (`NO_SOURCE` -> black, otherwise `min(65535, index * index_scale)`
// reduced and replicated to R/G/B); `samples_per_pixel == 3` is the
// composite path (`index_scale` ignored, each channel reduced
// independently). Alpha is always opaque.

struct Params {
    width: u32,
    height: u32,
    samples_per_pixel: u32,
    index_scale: u32,
    // Only read by `overlay`; `main` leaves it at 0.
    alpha: u32,
    // The texel of `dst` that invocation `(0, 0)` writes: `width` and `height`
    // are the rect's, `src` and `overlay_colors` hold the rect's rows only,
    // and the dither follows the texture position.
    origin_x: u32,
    origin_y: u32,
}

@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<uniform> params: Params;
@group(0) @binding(2) var dst: texture_storage_2d<rgba8unorm, write>;
// Only bound for `overlay`: the host-composed overlay colour of each pixel,
// one `u32` per pixel, `0xWWBBGGRR`, `WW` the pixel's weight on `params.alpha`.
@group(0) @binding(3) var<storage, read> overlay_colors: array<u32>;

// `focusforge_core::zmap::NO_SOURCE`'s WGSL twin: the reserved "no single
// source" index.
const NO_SOURCE: u32 = 65535u;

// One packed-`u32` word holds two `u16` samples, low half first
// (`crates/gpu/src/pack.rs`'s convention).
fn sample_at(index: u32) -> u32 {
    let word = src[index / 2u];
    if (index % 2u == 0u) {
        return word & 0xffffu;
    }
    return word >> 16u;
}

// Dispatched 2-D, one invocation per `(x, y)`, so the workgroup-count ceiling
// applies per axis rather than to the pixel count.
@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let x = global_id.x;
    let y = global_id.y;
    if (x >= params.width || y >= params.height) {
        return;
    }
    let i = y * params.width + x;
    let tx = x + params.origin_x;
    let ty = y + params.origin_y;

    var r: u32;
    var g: u32;
    var b: u32;

    if (params.samples_per_pixel == 1u) {
        let index = sample_at(i);
        if (index == NO_SOURCE) {
            r = 0u;
            g = 0u;
            b = 0u;
        } else {
            let level = min(index * params.index_scale, 65535u);
            let v = reduce16to8(level, tx, ty);
            r = v;
            g = v;
            b = v;
        }
    } else {
        let base = i * 3u;
        r = reduce16to8(sample_at(base), tx, ty);
        g = reduce16to8(sample_at(base + 1u), tx, ty);
        b = reduce16to8(sample_at(base + 2u), tx, ty);
    }

    let color = vec4<f32>(f32(r) / 255.0, f32(g) / 255.0, f32(b) / 255.0, 1.0);
    textureStore(dst, vec2<i32>(i32(tx), i32(ty)), color);
}

// The overlay entry point: `overlay_colors`' colour for each pixel, blended
// over `src`'s composite at `params.alpha` times the pixel's weight, reusing the same
// reduction and packed-sample addressing as `main`. `focusforge_core`'s
// `overlay_cpu` is this kernel's twin, operator for operator.
@compute @workgroup_size(8, 8)
fn overlay(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let x = global_id.x;
    let y = global_id.y;
    if (x >= params.width || y >= params.height) {
        return;
    }
    let i = y * params.width + x;
    let tx = x + params.origin_x;
    let ty = y + params.origin_y;

    let base_r = reduce16to8(sample_at(i * 3u), tx, ty);
    let base_g = reduce16to8(sample_at(i * 3u + 1u), tx, ty);
    let base_b = reduce16to8(sample_at(i * 3u + 2u), tx, ty);

    let color_word = overlay_colors[i];
    let over_r = color_word & 0xffu;
    let over_g = (color_word >> 8u) & 0xffu;
    let over_b = (color_word >> 16u) & 0xffu;

    let alpha = (params.alpha * (color_word >> 24u) + 127u) / 255u;
    let r = (base_r * (255u - alpha) + over_r * alpha + 127u) / 255u;
    let g = (base_g * (255u - alpha) + over_g * alpha + 127u) / 255u;
    let b = (base_b * (255u - alpha) + over_b * alpha + 127u) / 255u;

    let color = vec4<f32>(f32(r) / 255.0, f32(g) / 255.0, f32(b) / 255.0, 1.0);
    textureStore(dst, vec2<i32>(i32(tx), i32(ty)), color);
}
