// SPDX-License-Identifier: GPL-3.0-only
//
// The GPU twin of `warp_from_tile_into`'s bicubic Catmull-Rom resampler;
// `warp_coords` decides coverage and the tap-window precheck on the host.
// `main` packs two `u16` samples per word, `main_f32` writes one unclamped
// `f32` per word; `word_count` counts the invocations of either.

// `coords`, in source-rect coordinates: with `per_row != 0` (affine) one
// `warp_coords::map_rows` record of 6 words per destination row, otherwise one
// `warp_coords::map_coords` record of 3 words per destination pixel.

const UNCOVERED: u32 = 0xffffffffu;

// `k`, `f` and `f_low` (x | y << 16) are the per-column source step: whole
// pixels, the fraction in units of 2^-32 and the 15 bits below it.
struct Params {
    word_count: u32,
    sample_count: u32,
    dst_w: u32,
    src_w: u32,
    src_h: u32,
    spp: u32,
    per_row: u32,
    k_x: i32,
    k_y: i32,
    f_x: u32,
    f_y: u32,
    f_low: u32,
}

// A source coordinate as its floored position and fraction.
struct Position {
    i: i32,
    t: f32,
}

// `anchor + dx * step` with 47 fraction bits, exact in integers, so a pixel's
// position does not depend on its tile. `dx < 65536` and `*_low < 32768`, so
// every partial product fits a `u32`.
fn position(anchor: i32, anchor_frac: u32, anchor_low: u32, dx: u32, k: i32, f: u32, f_low: u32) -> Position {
    let low = dx * (f & 0xffffu);
    let high = dx * (f >> 16u);
    let product = (high << 16u) + low;
    let sum = product + anchor_frac;
    let below = dx * f_low + anchor_low;
    let frac = sum + (below >> 15u);
    let carry = u32(product < low) + u32(sum < product) + u32(frac < sum);
    let i = anchor + i32(dx) * k + i32((high >> 16u) + carry);
    // Folding the lower bits into the last one makes the `f32` conversion round
    // as it would from all 47.
    let odd = frac | u32((below & 0x7fffu) != 0u);
    return Position(i, f32(odd) * (1.0 / 4294967296.0));
}

@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<storage, read> coords: array<u32>;
@group(0) @binding(2) var<storage, read_write> dst: array<u32>;
@group(0) @binding(3) var<uniform> params: Params;

// Reads one sample of channel `c` at `(col, row)` inside the source rect.
// `packed` selects two `u16` samples per word against one `f32` bit pattern
// per word.
fn sample(col: u32, row: u32, c: u32, packed: bool) -> f32 {
    let idx = row * (params.src_w * params.spp) + col * params.spp + c;
    if (!packed) {
        return bitcast<f32>(src[idx]);
    }
    let word = src[idx / 2u];
    let v = select(word >> 16u, word & 0xffffu, (idx & 1u) == 0u);
    return f32(v);
}

// One sample `s` (`s = pixel * spp + c`) of the warped output: the CPU
// twin's uncovered-pixel zero, or its bicubic accumulation transcribed
// with the same pinned order -- horizontal taps ascending, then vertical
// rows ascending -- never `dot()`, never a loop accumulator, never a
// hand-written `fma`.
fn warp_sample(s: u32, packed: bool) -> f32 {
    let pixel = s / params.spp;
    let c = s % params.spp;
    var ix: i32;
    var iy: i32;
    var tx: f32;
    var ty: f32;
    if (params.per_row != 0u) {
        let dx = pixel % params.dst_w;
        let at = (pixel / params.dst_w) * 6u;
        let start = coords[at + 4u];
        let end = coords[at + 5u];
        if (dx < (start & 0x1ffffu) || dx >= (end & 0x1ffffu)) {
            return 0.0;
        }
        let x = position(bitcast<i32>(coords[at]), coords[at + 2u], start >> 17u, dx, params.k_x,
            params.f_x, params.f_low & 0xffffu);
        let y = position(bitcast<i32>(coords[at + 1u]), coords[at + 3u], end >> 17u, dx, params.k_y,
            params.f_y, params.f_low >> 16u);
        ix = x.i;
        iy = y.i;
        tx = x.t;
        ty = y.t;
    } else {
        let at = pixel * 3u;
        let offset = coords[at];
        if (offset == UNCOVERED) {
            return 0.0;
        }
        ix = i32(offset % params.src_w);
        iy = i32(offset / params.src_w);
        tx = bitcast<f32>(coords[at + 1u]);
        ty = bitcast<f32>(coords[at + 2u]);
    }

    let wx = catmull_rom_weights(tx);
    let wy = catmull_rom_weights(ty);

    // Clamping to the source rect is the CPU twin's frame-edge clamp wherever
    // the host precheck passed. A per-row floor can also land one pixel beside
    // the host's, at a fraction where that outermost tap weighs nothing.
    let cols = array<u32, 4>(
        clamp_index(ix - 1, params.src_w),
        clamp_index(ix, params.src_w),
        clamp_index(ix + 1, params.src_w),
        clamp_index(ix + 2, params.src_w),
    );
    let rows = array<u32, 4>(
        clamp_index(iy - 1, params.src_h),
        clamp_index(iy, params.src_h),
        clamp_index(iy + 1, params.src_h),
        clamp_index(iy + 2, params.src_h),
    );

    let row0 = wx[0] * sample(cols[0], rows[0], c, packed) + wx[1] * sample(cols[1], rows[0], c, packed)
        + wx[2] * sample(cols[2], rows[0], c, packed) + wx[3] * sample(cols[3], rows[0], c, packed);
    let row1 = wx[0] * sample(cols[0], rows[1], c, packed) + wx[1] * sample(cols[1], rows[1], c, packed)
        + wx[2] * sample(cols[2], rows[1], c, packed) + wx[3] * sample(cols[3], rows[1], c, packed);
    let row2 = wx[0] * sample(cols[0], rows[2], c, packed) + wx[1] * sample(cols[1], rows[2], c, packed)
        + wx[2] * sample(cols[2], rows[2], c, packed) + wx[3] * sample(cols[3], rows[2], c, packed);
    let row3 = wx[0] * sample(cols[0], rows[3], c, packed) + wx[1] * sample(cols[1], rows[3], c, packed)
        + wx[2] * sample(cols[2], rows[3], c, packed) + wx[3] * sample(cols[3], rows[3], c, packed);

    return wy[0] * row0 + wy[1] * row1 + wy[2] * row2 + wy[3] * row3;
}

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    if (i >= params.word_count) {
        return;
    }

    let lo = to_u16(warp_sample(2u * i, true));

    var hi: u32 = 0u;
    if (2u * i + 1u < params.sample_count) {
        hi = to_u16(warp_sample(2u * i + 1u, true));
    }

    dst[i] = lo | (hi << 16u);
}

@compute @workgroup_size(64)
fn main_f32(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    if (i >= params.word_count) {
        return;
    }
    dst[i] = bitcast<u32>(warp_sample(i, false));
}
