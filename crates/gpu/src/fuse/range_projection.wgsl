// SPDX-License-Identifier: GPL-3.0-only

// The GPU twin of `focusforge_core::fuse::range_projection::SmoothedRange`, one
// invocation per pixel over 1 to 4 samples per pixel. Frames and composite run
// the same two smoothing kernels, so a driver that fuses their multiply-adds
// moves both alike. Each entry point declares its own bindings, at most four
// storage buffers.

struct Params {
    n: u32,
    w: u32,
    a: u32,
    b: u32,
}

// The `(lo, hi)` of a pixel no frame covers: any covered luma replaces both.
const EMPTY: vec2<f32> = vec2<f32>(3.4e38, -3.4e38);

fn rec601(r: f32, g: f32, b: f32) -> f32 {
    return r * 0.299 + g * 0.587 + b * 0.114;
}

// The composite sample as the CPU sees it: narrowed to `u16` when the output
// is `u16`.
fn composite_sample(v: f32, narrows: bool) -> f32 {
    if (narrows) {
        return f32(to_u16(v));
    }
    return v;
}

// luma: a = has coverage, b = spp. An uncovered pixel's samples are not read.
@group(0) @binding(0) var<storage, read> luma_plane: array<f32>;
@group(0) @binding(1) var<storage, read> luma_cover: array<u32>;
@group(0) @binding(2) var<storage, read_write> luma_pair: array<vec2<f32>>;
@group(0) @binding(3) var<uniform> luma_params: Params;

@compute @workgroup_size(64)
fn luma(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    if (i >= luma_params.n) {
        return;
    }
    if (luma_params.a != 0u && luma_cover[i] == 0u) {
        luma_pair[i] = vec2<f32>(0.0);
        return;
    }
    let s = luma_params.b;
    var y = luma_plane[s * i];
    if (s >= 3u) {
        y = rec601(y, luma_plane[s * i + 1u], luma_plane[s * i + 2u]);
    }
    luma_pair[i] = vec2<f32>(y, 1.0);
}

// luma_u16: luma over a frame still packed two `u16` samples to a word, low
// half first. It writes the samples of every pixel, covered or not, to the
// plane as `f32`, which is `plane_from_u16`'s result.
@group(0) @binding(0) var<storage, read> luma_u16_packed: array<u32>;
@group(0) @binding(2) var<storage, read_write> luma_u16_plane: array<f32>;
@group(0) @binding(3) var<storage, read_write> luma_u16_pair: array<vec2<f32>>;
@group(0) @binding(4) var<uniform> luma_u16_params: Params;

fn unpack_sample(s: u32) -> f32 {
    return f32((luma_u16_packed[s / 2u] >> (16u * (s & 1u))) & 0xffffu);
}

@compute @workgroup_size(64)
fn luma_u16(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    if (i >= luma_u16_params.n) {
        return;
    }
    let s = luma_u16_params.b;
    for (var c = 0u; c < s; c++) {
        luma_u16_plane[s * i + c] = unpack_sample(s * i + c);
    }
    if (luma_u16_params.a != 0u && luma_cover[i] == 0u) {
        luma_u16_pair[i] = vec2<f32>(0.0);
        return;
    }
    var y = luma_u16_plane[s * i];
    if (s >= 3u) {
        y = rec601(y, luma_u16_plane[s * i + 1u], luma_u16_plane[s * i + 2u]);
    }
    luma_u16_pair[i] = vec2<f32>(y, 1.0);
}

// composite_luma: a = the composite is narrowed to u16 first, b = spp.
@group(0) @binding(0) var<storage, read> composite_src: array<f32>;
@group(0) @binding(1) var<storage, read> composite_range: array<vec2<f32>>;
@group(0) @binding(2) var<storage, read_write> composite_pair: array<vec2<f32>>;
@group(0) @binding(3) var<uniform> composite_params: Params;

@compute @workgroup_size(64)
fn composite_luma(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    if (i >= composite_params.n) {
        return;
    }
    let r = composite_range[i];
    if (r.x > r.y) {
        composite_pair[i] = vec2<f32>(0.0);
        return;
    }
    let narrows = composite_params.a != 0u;
    let s = composite_params.b;
    var y = composite_sample(composite_src[s * i], narrows);
    if (s >= 3u) {
        y = rec601(
            y,
            composite_sample(composite_src[s * i + 1u], narrows),
            composite_sample(composite_src[s * i + 2u], narrows),
        );
    }
    composite_pair[i] = vec2<f32>(y, 1.0);
}

// smooth_rows and smooth_cols: a = the window's reach, `weights` its 2a + 1
// weights. Positions outside the tile add nothing.
@group(0) @binding(0) var<storage, read> rows_pair: array<vec2<f32>>;
@group(0) @binding(1) var<storage, read> smooth_weights: array<f32>;
@group(0) @binding(2) var<storage, read_write> rows_sum: array<vec2<f32>>;
@group(0) @binding(3) var<uniform> smooth_params: Params;

// The vertical sum of both parts of the pair.
@compute @workgroup_size(64)
fn smooth_rows(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    let p = smooth_params;
    if (i >= p.n) {
        return;
    }
    let x = i % p.w;
    let y = i32(i / p.w);
    let h = i32(p.n / p.w);
    var sum = vec2<f32>(0.0);
    for (var k = 0u; k <= 2u * p.a; k++) {
        let row = y + i32(k) - i32(p.a);
        if (row >= 0 && row < h) {
            sum += smooth_weights[k] * rows_pair[u32(row) * p.w + x];
        }
    }
    rows_sum[i] = sum;
}

@group(0) @binding(0) var<storage, read> cols_sum: array<vec2<f32>>;
@group(0) @binding(2) var<storage, read_write> cols_pair: array<vec2<f32>>;

// The horizontal sum of both parts; `x` is left with the value sum over the
// coverage sum, 0 where no covered pixel is in reach.
@compute @workgroup_size(64)
fn smooth_cols(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    let p = smooth_params;
    if (i >= p.n) {
        return;
    }
    let x = i32(i % p.w);
    let row = i - i % p.w;
    var sum = vec2<f32>(0.0);
    for (var k = 0u; k <= 2u * p.a; k++) {
        let col = x + i32(k) - i32(p.a);
        if (col >= 0 && col < i32(p.w)) {
            sum += smooth_weights[k] * cols_sum[row + u32(col)];
        }
    }
    var smoothed = 0.0;
    if (sum.y > 0.0) {
        smoothed = sum.x / sum.y;
    }
    cols_pair[i] = vec2<f32>(smoothed, sum.y);
}

// fold: a = has coverage, b = 0 for the first frame, which writes every entry.
@group(0) @binding(0) var<storage, read> fold_pair: array<vec2<f32>>;
@group(0) @binding(1) var<storage, read> fold_cover: array<u32>;
@group(0) @binding(2) var<storage, read_write> fold_range: array<vec2<f32>>;
@group(0) @binding(3) var<uniform> fold_params: Params;

@compute @workgroup_size(64)
fn fold(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    if (i >= fold_params.n) {
        return;
    }
    var r = EMPTY;
    if (fold_params.b != 0u) {
        r = fold_range[i];
    }
    if (fold_params.a == 0u || fold_cover[i] != 0u) {
        let y = fold_pair[i].x;
        r = vec2<f32>(min(r.x, y), max(r.y, y));
    }
    fold_range[i] = r;
}

// apply: a = the composite is narrowed to u16 first, b = spp. The colour
// samples of a covered pixel take what the smoothed luma lacks to the range, or
// exceeds it by; a pixel inside the range and every alpha sample are not
// written.
@group(0) @binding(0) var<storage, read> apply_pair: array<vec2<f32>>;
@group(0) @binding(1) var<storage, read> apply_range: array<vec2<f32>>;
@group(0) @binding(2) var<storage, read_write> apply_composite: array<f32>;
@group(0) @binding(3) var<uniform> apply_params: Params;

@compute @workgroup_size(64)
fn apply(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    if (i >= apply_params.n) {
        return;
    }
    let r = apply_range[i];
    if (r.x > r.y) {
        return;
    }
    let y = apply_pair[i].x;
    let offset = max(r.x - y, 0.0) - max(y - r.y, 0.0);
    if (offset == 0.0) {
        return;
    }
    let narrows = apply_params.a != 0u;
    let s = apply_params.b;
    for (var c = 0u; c < select(1u, 3u, s >= 3u); c++) {
        apply_composite[s * i + c] = composite_sample(apply_composite[s * i + c], narrows) + offset;
    }
}
