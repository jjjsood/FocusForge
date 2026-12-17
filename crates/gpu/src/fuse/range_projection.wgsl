// SPDX-License-Identifier: GPL-3.0-only

// The GPU twin of `focusforge_core::fuse::range_projection`: fold, violation,
// opening (erosion then dilation), 3 x 3 vote, and the per-frame gather and
// feathered blend. One invocation per pixel, over stacks of 1 to 4 samples per
// pixel, the count `spp` in a uniform word of every entry point. The luma of a
// pixel of 1 or 2 samples is its first sample; of 3 or 4, the Rec.601 sum of its
// first three, its three products added left to right, never `dot()` or `fma`,
// but a driver may still contract them, which moves a bound by about an ulp.
// The mask opens only above RANGE_VIOLATION_THRESHOLD, which clears that
// error. Each entry point declares its own bindings, at most four storage
// buffers.

struct Params {
    n: u32,
    w: u32,
    h: u32,
    a: u32,
    b: u32,
    c: u32,
    d: u32,
    e: u32,
}

// A lowest and highest luma with the frame holding each, stored as `frame + 1`
// so an all-zero entry is a pixel no frame has covered yet.
struct Range {
    lo: f32,
    hi: f32,
    ilo: u32,
    ihi: u32,
}

// The violation and the frame holding the violated bound.
struct State {
    v: f32,
    own: u32,
}

const NONE: u32 = 0xffffffffu;
const VOTED: u32 = 0x80000000u;
const FEATHER: f32 = 257.0;
const RANGE_VIOLATION_THRESHOLD: f32 = 0.03125;

fn luma(r: f32, g: f32, b: f32) -> f32 {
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

// fold: a = has coverage, b = frame + 1, c = spp. A bound is stored only where it
// moves, so an unchanged entry costs no write.
@group(0) @binding(0) var<storage, read> fold_plane: array<f32>;
@group(0) @binding(1) var<storage, read> fold_cover: array<u32>;
@group(0) @binding(2) var<storage, read_write> fold_range: array<Range>;
@group(0) @binding(3) var<uniform> fold_params: Params;

// Moves pixel `i`'s bounds to the luma `y` of frame `b - 1` where `y` is
// strictly beyond them, or where no frame has covered the pixel yet. A bound
// keeps its frame unless `y` is beyond it by more than RANGE_VIOLATION_THRESHOLD.
fn fold_pixel(i: u32, y: f32, b: u32) {
    let r = fold_range[i];
    if (r.ilo == 0u || y < r.lo) {
        if (r.ilo == 0u || y < r.lo - RANGE_VIOLATION_THRESHOLD) {
            fold_range[i].ilo = b;
        }
        fold_range[i].lo = y;
    }
    if (r.ihi == 0u || y > r.hi) {
        if (r.ihi == 0u || y > r.hi + RANGE_VIOLATION_THRESHOLD) {
            fold_range[i].ihi = b;
        }
        fold_range[i].hi = y;
    }
}

@compute @workgroup_size(64)
fn fold(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    if (i >= fold_params.n) {
        return;
    }
    if (fold_params.a != 0u && fold_cover[i] == 0u) {
        return;
    }
    let s = fold_params.c;
    var y = fold_plane[s * i];
    if (s >= 3u) {
        y = luma(y, fold_plane[s * i + 1u], fold_plane[s * i + 2u]);
    }
    fold_pixel(i, y, fold_params.b);
}

// fold_u16: fold over a frame still packed two `u16` samples to a word, low
// half first, c = spp. It writes the samples of every pixel, covered or not, to
// the plane as `f32` -- `plane_from_u16`'s result -- and folds the covered
// ones through the same bound update.
@group(0) @binding(0) var<storage, read> fold_u16_packed: array<u32>;
@group(0) @binding(3) var<storage, read_write> fold_u16_plane: array<f32>;
@group(0) @binding(4) var<uniform> fold_u16_params: Params;

fn unpack_sample(s: u32) -> f32 {
    return f32((fold_u16_packed[s / 2u] >> (16u * (s & 1u))) & 0xffffu);
}

@compute @workgroup_size(64)
fn fold_u16(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    if (i >= fold_u16_params.n) {
        return;
    }
    let s = fold_u16_params.c;
    for (var c = 0u; c < s; c++) {
        fold_u16_plane[s * i + c] = unpack_sample(s * i + c);
    }
    if (fold_u16_params.a != 0u && fold_cover[i] == 0u) {
        return;
    }
    var y = fold_u16_plane[s * i];
    if (s >= 3u) {
        y = luma(y, fold_u16_plane[s * i + 1u], fold_u16_plane[s * i + 2u]);
    }
    fold_pixel(i, y, fold_u16_params.b);
}

// violation: a = the composite is narrowed to u16 first, b = spp.
@group(0) @binding(0) var<storage, read> violation_composite: array<f32>;
@group(0) @binding(1) var<storage, read> violation_range: array<Range>;
@group(0) @binding(2) var<storage, read_write> violation_state: array<State>;
@group(0) @binding(3) var<storage, read_write> violation_flags: array<u32>;
@group(0) @binding(4) var<uniform> violation_params: Params;

@compute @workgroup_size(64)
fn violation(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    if (i >= violation_params.n) {
        return;
    }
    let r = violation_range[i];
    if (r.ilo == 0u) {
        violation_state[i] = State(0.0, 0u);
        violation_flags[i] = 0u;
        return;
    }
    let narrows = violation_params.a != 0u;
    let s = violation_params.b;
    var y = composite_sample(violation_composite[s * i], narrows);
    if (s >= 3u) {
        y = luma(
            y,
            composite_sample(violation_composite[s * i + 1u], narrows),
            composite_sample(violation_composite[s * i + 2u], narrows),
        );
    }
    let v = max(r.lo - y, 0.0) + max(y - r.hi, 0.0);
    var own = r.ihi - 1u;
    if (y < r.lo) {
        own = r.ilo - 1u;
    }
    violation_state[i] = State(v, own);
    violation_flags[i] = select(0u, 1u, v > RANGE_VIOLATION_THRESHOLD);
}

// ellipse: a = radius, b = the value to find, c = invert the answer.
// `dst = any in-image pixel of the ellipse around i equals b`, inverted when c
// is set; outside the image never matches. `ellipse_half` holds the 2a + 1 row
// half-widths.
@group(0) @binding(0) var<storage, read> ellipse_src: array<u32>;
@group(0) @binding(1) var<storage, read> ellipse_half: array<u32>;
@group(0) @binding(2) var<storage, read_write> ellipse_dst: array<u32>;
@group(0) @binding(3) var<uniform> ellipse_params: Params;

@compute @workgroup_size(64)
fn ellipse(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    let p = ellipse_params;
    if (i >= p.n) {
        return;
    }
    let x = i32(i % p.w);
    let y = i32(i / p.w);
    let w = i32(p.w);
    let h = i32(p.h);
    let r = i32(p.a);
    var hit = false;
    for (var k = 0; k <= 2 * r && !hit; k++) {
        let row = y + k - r;
        if (row < 0 || row >= h) {
            continue;
        }
        let reach = i32(ellipse_half[u32(k)]);
        let first = max(x - reach, 0);
        let last = min(x + reach, w - 1);
        for (var q = first; q <= last; q++) {
            if (ellipse_src[u32(row * w + q)] == p.b) {
                hit = true;
                break;
            }
        }
    }
    if (p.c != 0u) {
        hit = !hit;
    }
    ellipse_dst[i] = select(0u, 1u, hit);
}

// vote: the 3 x 3 vote over the opened neighbours' own frames. A tie with the
// leader keeps the pixel's own frame, else the lowest frame with the largest
// count wins. Every opened pixel sets the bits of its own and its chosen frame
// in `vote_needed`, one bit a frame.
struct Choice {
    chosen: u32,
    own: u32,
}

@group(0) @binding(0) var<storage, read> vote_opened: array<u32>;
@group(0) @binding(1) var<storage, read> vote_state: array<State>;
@group(0) @binding(2) var<storage, read_write> vote_choice: array<Choice>;
@group(0) @binding(3) var<storage, read_write> vote_needed: array<atomic<u32>>;
@group(0) @binding(4) var<uniform> vote_params: Params;

@compute @workgroup_size(64)
fn vote(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    let p = vote_params;
    if (i >= p.n) {
        return;
    }
    let own = vote_state[i].own;
    if (vote_opened[i] == 0u) {
        vote_choice[i] = Choice(NONE, own);
        return;
    }
    let x = i32(i % p.w);
    let y = i32(i / p.w);
    var seen: array<u32, 9>;
    var count = 0u;
    for (var ny = max(y - 1, 0); ny <= min(y + 1, i32(p.h) - 1); ny++) {
        for (var nx = max(x - 1, 0); nx <= min(x + 1, i32(p.w) - 1); nx++) {
            let q = u32(ny) * p.w + u32(nx);
            if (vote_opened[q] != 0u) {
                seen[count] = vote_state[q].own;
                count++;
            }
        }
    }
    var top = 0u;
    var own_count = 0u;
    for (var s = 0u; s < count; s++) {
        var c = 0u;
        for (var t = 0u; t < count; t++) {
            c += select(0u, 1u, seen[t] == seen[s]);
        }
        top = max(top, c);
        if (seen[s] == own) {
            own_count = c;
        }
    }
    var chosen = own;
    if (own_count != top) {
        chosen = NONE;
        for (var s = 0u; s < count; s++) {
            var c = 0u;
            for (var t = 0u; t < count; t++) {
                c += select(0u, 1u, seen[t] == seen[s]);
            }
            if (c == top) {
                chosen = min(chosen, seen[s]);
            }
        }
    }
    atomicOr(&vote_needed[own / 32u], 1u << (own % 32u));
    atomicOr(&vote_needed[chosen / 32u], 1u << (chosen % 32u));
    vote_choice[i] = Choice(chosen, own);
}

// gather, once per frame ascending: a = has coverage, b = the frame, c = spp.
// `picked` holds the samples; the top bit of the choice's `own` records that the
// voted frame supplied them. The voted frame's samples are taken where that
// frame covers the pixel; the pixel's own frame stands in until then.
@group(0) @binding(0) var<storage, read> gather_plane: array<f32>;
@group(0) @binding(1) var<storage, read> gather_cover: array<u32>;
@group(0) @binding(2) var<storage, read_write> gather_choice: array<Choice>;
@group(0) @binding(3) var<storage, read_write> gather_picked: array<vec4<f32>>;
@group(0) @binding(4) var<uniform> gather_params: Params;

@compute @workgroup_size(64)
fn gather(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    let p = gather_params;
    if (i >= p.n) {
        return;
    }
    let choice = gather_choice[i];
    if (choice.chosen == NONE) {
        return;
    }
    let own = choice.own & ~VOTED;
    let covered = p.a == 0u || gather_cover[i] != 0u;
    var take = false;
    if (p.b == choice.chosen && covered) {
        take = true;
        gather_choice[i].own = own | VOTED;
    } else if (p.b == own && (choice.own & VOTED) == 0u) {
        take = true;
    }
    if (take) {
        var picked = vec4<f32>(0.0);
        for (var c = 0u; c < p.c; c++) {
            picked[c] = gather_plane[p.c * i + c];
        }
        gather_picked[i] = picked;
    }
}

// blend: a = the composite is narrowed to u16 first, b = spp. The composite is
// rewritten in place at the opened pixels: `t * picked + (1 - t) * own` with
// `t = clamp(v / 257, 0, 1)`.
@group(0) @binding(0) var<storage, read> blend_state: array<State>;
@group(0) @binding(1) var<storage, read> blend_choice: array<Choice>;
@group(0) @binding(2) var<storage, read> blend_picked: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> blend_composite: array<f32>;
@group(0) @binding(4) var<uniform> blend_params: Params;

@compute @workgroup_size(64)
fn blend(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    if (i >= blend_params.n) {
        return;
    }
    if (blend_choice[i].chosen == NONE) {
        return;
    }
    let narrows = blend_params.a != 0u;
    let t = clamp(blend_state[i].v / FEATHER, 0.0, 1.0);
    let picked = blend_picked[i];
    let s = blend_params.b;
    for (var c = 0u; c < s; c++) {
        let own = composite_sample(blend_composite[s * i + c], narrows);
        blend_composite[s * i + c] = t * picked[c] + (1.0 - t) * own;
    }
}
