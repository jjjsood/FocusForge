// SPDX-License-Identifier: GPL-3.0-only
//
// Helpers shared by the kernels that prepend this file to their source.

// The four Catmull-Rom (a = -0.5) weights for fractional offset `t`, in tap
// order [-1, 0, 1, 2] -- transcribed term for term from the CPU twin's
// weight computation, not rearranged.
fn catmull_rom_weights(t: f32) -> array<f32, 4> {
    return array<f32, 4>(
        t * (t * (-0.5 * t + 1.0) - 0.5),
        t * t * (1.5 * t - 2.5) + 1.0,
        t * (t * (-1.5 * t + 2.0) + 0.5),
        t * t * (0.5 * t - 0.5),
    );
}

// The flat invocation index of a 64-wide 1-D kernel dispatched through
// `linear_groups`: rows of 65535 workgroups, 64 invocations each.
fn linear_index(id: vec3<u32>) -> u32 {
    return id.x + id.y * 65535u * 64u;
}

fn clamp_index(v: i32, dim: u32) -> u32 {
    return u32(clamp(v, 0, i32(dim) - 1));
}

// `(v.clamp(0, 65535) + 0.5).floor()`, never WGSL's ties-to-even `round()`:
// Rust's `f32::round` (the CPU twin) is ties-away-from-zero, a 1-LSB parity
// failure by construction if spelled "round".
fn to_u16(v: f32) -> u32 {
    return u32(floor(clamp(v, 0.0, 65535.0) + 0.5));
}

// `0.75 * m`, correctly rounded, computed on the integer bits: a float product
// next to an add may be fused by the driver (one rounding) or not (two), and the
// two differ by an ulp. The result is a plain value, so a caller summing it with
// exact power-of-two scalings has no product left for contraction to fuse.
// Zero, subnormal, infinite, NaN and exponent-1 inputs keep the float product.
fn three_quarters(m: f32) -> f32 {
    let bits = bitcast<u32>(m);
    let e = (bits >> 23u) & 0xffu;
    if (e < 2u || e == 255u) {
        return 0.75 * m;
    }
    // 3 * significand: 25 or 26 bits, so one or two low bits are dropped.
    let p = 3u * ((bits & 0x7fffffu) | 0x800000u);
    let wide = p >= 0x2000000u;
    let shift = select(1u, 2u, wide);
    var r = p >> shift;
    let dropped = p & ((1u << shift) - 1u);
    let half = 1u << (shift - 1u);
    if (dropped > half || (dropped == half && (r & 1u) == 1u)) {
        r += 1u;
    }
    var exponent = select(e - 1u, e, wide);
    if (r == 0x1000000u) {
        r = r >> 1u;
        exponent += 1u;
    }
    return bitcast<f32>((bits & 0x80000000u) | (exponent << 23u) | (r & 0x7fffffu));
}

// `m * 2^-n`, exact while the result is normal, by lowering the exponent
// field; smaller results take the float division.
fn exp2_scaled(m: f32, n: u32) -> f32 {
    let bits = bitcast<u32>(m);
    let e = (bits >> 23u) & 0xffu;
    if (e <= n || e == 255u) {
        return m / f32(1u << n);
    }
    return bitcast<f32>(bits - (n << 23u));
}
