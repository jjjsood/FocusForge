// SPDX-License-Identifier: GPL-3.0-only
//
// The GPU twin of `reduce`, split into its two pinned separable passes:
// `horizontal` filters and decimates along x, `vertical` then along y. One
// invocation per output sample, tap order ascending `k` into one `f32`
// accumulator, clamp-to-edge on the signed source index -- the same order
// and border rule as the CPU twin. `params.height` is the height the data
// this pass reads actually has: the plane's unchanged height for both passes.
//
// No float multiply reaches the accumulator, so a driver cannot fuse a
// product into the running sum: each `KERNEL[k] * v` of the CPU twin is
// rounded on its own by `tap`.

struct Params {
    width: u32,
    height: u32,
    spp: u32,
    out_width: u32,
    out_height: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

@group(0) @binding(0) var<storage, read> src: array<f32>;
@group(0) @binding(1) var<storage, read_write> dst: array<f32>;
@group(0) @binding(2) var<uniform> params: Params;

// `[1, 4, 6, 4, 1] / 16 * v`: 6/16 is `three_quarters(v) / 2`, the others are
// exact power-of-two scalings.
fn tap(k: u32, v: f32) -> f32 {
    if (k == 2u) {
        return exp2_scaled(three_quarters(v), 1u);
    }
    if (k == 1u || k == 3u) {
        return exp2_scaled(v, 2u);
    }
    return exp2_scaled(v, 4u);
}

// Filter-and-decimate along x: `width x height` -> `out_width x height`.
@compute @workgroup_size(64)
fn horizontal(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    let total = params.height * params.out_width * params.spp;
    if (i >= total) {
        return;
    }
    let c = i % params.spp;
    let x = (i / params.spp) % params.out_width;
    let y = i / (params.spp * params.out_width);

    var acc: f32 = 0.0;
    for (var k: u32 = 0u; k < 5u; k = k + 1u) {
        let offset = i32(k) - 2;
        let src_x = clamp_index(i32(2u * x) + offset, params.width);
        let idx = (y * params.width + src_x) * params.spp + c;
        acc = acc + tap(k, src[idx]);
    }
    let out_idx = (y * params.out_width + x) * params.spp + c;
    dst[out_idx] = acc;
}

// Filter-and-decimate along y: `width x height` -> `width x out_height`.
// `width` here is the caller's *already-halved* width (the horizontal
// pass's own `out_width`, passed in this pass's `params.width`); `height`
// is the pre-decimation height horizontal left untouched.
@compute @workgroup_size(64)
fn vertical(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    let total = params.out_height * params.width * params.spp;
    if (i >= total) {
        return;
    }
    let c = i % params.spp;
    let x = (i / params.spp) % params.width;
    let y = i / (params.spp * params.width);

    var acc: f32 = 0.0;
    for (var k: u32 = 0u; k < 5u; k = k + 1u) {
        let offset = i32(k) - 2;
        let src_y = clamp_index(i32(2u * y) + offset, params.height);
        let idx = (src_y * params.width + x) * params.spp + c;
        acc = acc + tap(k, src[idx]);
    }
    let out_idx = (y * params.width + x) * params.spp + c;
    dst[out_idx] = acc;
}
