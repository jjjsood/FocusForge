// SPDX-License-Identifier: GPL-3.0-only
//
// The windowed sharpness score of the weighted average, summed in integers so
// a window's bits do not depend on where the tile starts. Each `|v|` is capped
// at 2^17 and rounded to a multiple of `2^-fraction_bits`; the host picks
// `fraction_bits` so a row window sum fits a `u32`.

const SEGMENT: u32 = 64u;
const MAX_RADIUS: u32 = 16u;
const HALO: u32 = 64u + 2u * MAX_RADIUS;
const MAGNITUDE_CAP: f32 = 131072.0;
// From this magnitude on, a product is an integer in `f32` and takes no
// half-unit before truncation.
const WHOLE_UNITS: f32 = 8388608.0;

struct Params {
    width: u32,
    height: u32,
    spp: u32,
    radius: u32,
    fraction_bits: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

@group(0) @binding(0) var<storage, read> detail: array<f32>;
@group(0) @binding(1) var<storage, read_write> row_sums: array<u32>;
@group(0) @binding(2) var<uniform> rows_params: Params;

var<workgroup> halo: array<u32, HALO>;

fn quantize(v: f32, bits: u32) -> u32 {
    let scaled = min(abs(v), MAGNITUDE_CAP) * f32(1u << bits);
    return u32(select(scaled + 0.5, scaled, scaled >= WHOLE_UNITS));
}

fn pixel_magnitude(y: u32, x: u32) -> u32 {
    var sum = 0u;
    for (var c = 0u; c < rows_params.spp; c = c + 1u) {
        let idx = (y * rows_params.width + x) * rows_params.spp + c;
        sum = sum + quantize(detail[idx], rows_params.fraction_bits);
    }
    return sum;
}

// One workgroup covers 64 pixels of a row: it loads the quantised magnitudes
// plus a clamp-to-edge `radius` halo into workgroup memory and each invocation
// sums its window from there. Dispatched over `height * ceil(width / 64) * 64`
// invocations, folded into rows of 65535 workgroups, so a trailing workgroup
// can lie below the last pixel row: it loads a clamped row, reaches the
// barrier with the others, and writes nothing.
@compute @workgroup_size(64)
fn rows(
    @builtin(global_invocation_id) global_id: vec3<u32>,
    @builtin(local_invocation_index) slot: u32,
) {
    let i = linear_index(global_id);
    let per_row = (rows_params.width + 63u) / 64u;
    let group = i / 64u;
    let y = group / per_row;
    let x0 = (group % per_row) * 64u;
    let r = rows_params.radius;
    let load_y = min(y, rows_params.height - 1u);
    for (var k = slot; k < 64u + 2u * r; k = k + 64u) {
        halo[k] = pixel_magnitude(load_y, clamp_index(i32(x0 + k) - i32(r), rows_params.width));
    }
    workgroupBarrier();
    let x = x0 + slot;
    if (x >= rows_params.width || y >= rows_params.height) {
        return;
    }
    var sum = 0u;
    for (var k = 0u; k <= 2u * r; k = k + 1u) {
        sum = sum + halo[slot + k];
    }
    row_sums[y * rows_params.width + x] = sum;
}

@group(0) @binding(0) var<storage, read> column_src: array<u32>;
@group(0) @binding(1) var<storage, read_write> scores: array<f32>;
@group(0) @binding(2) var<uniform> cols_params: Params;

fn add_wide(lo: ptr<function, u32>, hi: ptr<function, u32>, v: u32) {
    let n = *lo + v;
    *hi = *hi + select(0u, 1u, n < *lo);
    *lo = n;
}

fn sub_wide(lo: ptr<function, u32>, hi: ptr<function, u32>, v: u32) {
    let n = *lo - v;
    *hi = *hi - select(0u, 1u, n > *lo);
    *lo = n;
}

// One invocation covers a 64-row segment of a column: it sums the first window,
// slides it a row at a time in a `u32` lo/hi pair standing in for 64 bits, and
// converts each sum to `f32` once. Dispatched over `width * ceil(height / 64)`
// invocations.
@compute @workgroup_size(64)
fn cols(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let i = linear_index(global_id);
    let width = cols_params.width;
    let segments = (cols_params.height + SEGMENT - 1u) / SEGMENT;
    if (i >= width * segments) {
        return;
    }
    let x = i % width;
    let y0 = (i / width) * SEGMENT;
    let y1 = min(y0 + SEGMENT, cols_params.height);
    let r = i32(cols_params.radius);
    let unit = 1.0 / f32(1u << cols_params.fraction_bits);
    let high_unit = 4294967296.0 * unit;

    var lo = 0u;
    var hi = 0u;
    for (var dy = -r; dy <= r; dy = dy + 1) {
        add_wide(&lo, &hi, column_src[clamp_index(i32(y0) + dy, cols_params.height) * width + x]);
    }
    scores[y0 * width + x] = f32(hi) * high_unit + f32(lo) * unit;
    for (var y = y0 + 1u; y < y1; y = y + 1u) {
        add_wide(&lo, &hi, column_src[clamp_index(i32(y) + r, cols_params.height) * width + x]);
        sub_wide(&lo, &hi, column_src[clamp_index(i32(y) - r - 1, cols_params.height) * width + x]);
        scores[y * width + x] = f32(hi) * high_unit + f32(lo) * unit;
    }
}
