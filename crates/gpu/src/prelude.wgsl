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

fn clamp_index(v: i32, dim: u32) -> u32 {
    return u32(clamp(v, 0, i32(dim) - 1));
}

// `(v.clamp(0, 65535) + 0.5).floor()`, never WGSL's ties-to-even `round()`:
// Rust's `f32::round` (the CPU twin) is ties-away-from-zero, a 1-LSB parity
// failure by construction if spelled "round".
fn to_u16(v: f32) -> u32 {
    return u32(floor(clamp(v, 0.0, 65535.0) + 0.5));
}
