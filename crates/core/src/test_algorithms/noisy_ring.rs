// SPDX-License-Identifier: GPL-3.0-only

//! Six defocused frames of a bright textured disc on dark textured ground,
//! each with its own noise.

use super::MemStack;

/// Width and height of the scene in pixels.
pub const SIZE: usize = 200;
const DISC: f32 = 36.0;
/// Box-blur radii of the frames; 0 is the sharp one.
const BLURS: [usize; 6] = [0, 6, 12, 18, 24, 30];

fn xorshift(state: &mut u32) -> u32 {
    *state ^= *state << 13;
    *state ^= *state >> 17;
    *state ^= *state << 5;
    *state
}

/// Distance of pixel `p` from the disc's edge; negative inside it.
pub fn disc_distance(p: usize) -> f32 {
    let centre = (SIZE / 2) as f32;
    let (x, y) = ((p % SIZE) as f32, (p / SIZE) as f32);
    (x - centre).hypot(y - centre) - DISC
}

/// The all-sharp scene, sRGB-encoded in units of full scale, both disc and
/// ground textured with bilinear value noise on a 4 px grid.
pub fn scene() -> Vec<f32> {
    const CELL: usize = 4;
    let side = SIZE / CELL + 2;
    let mut seed = 0x0D15_C0DE;
    let grid: Vec<f32> = (0..side * side)
        .map(|_| (xorshift(&mut seed) >> 16) as f32 / 32768.0 - 1.0)
        .collect();
    (0..SIZE * SIZE)
        .map(|p| {
            let (x, y) = (p % SIZE, p / SIZE);
            let (gx, gy) = (x / CELL, y / CELL);
            let (fx, fy) = (
                (x % CELL) as f32 / CELL as f32,
                (y % CELL) as f32 / CELL as f32,
            );
            let row = |g: usize| grid[g * side + gx] * (1.0 - fx) + grid[g * side + gx + 1] * fx;
            let texture = row(gy) * (1.0 - fy) + row(gy + 1) * fy;
            if disc_distance(p) <= 0.0 {
                0.92 + 0.02 * texture
            } else {
                0.29 + 0.01 * texture
            }
        })
        .collect()
}

/// An edge-clamped separable box blur of `radius` over the scene.
fn box_blurred(plane: &[f32], radius: usize) -> Vec<f32> {
    let n = SIZE as isize;
    let pass = |plane: &[f32], step: (isize, isize)| -> Vec<f32> {
        (0..n * n)
            .map(|p| {
                let r = radius as isize;
                let sum: f32 = (-r..=r)
                    .map(|d| {
                        let x = (p % n + d * step.0).clamp(0, n - 1);
                        let y = (p / n + d * step.1).clamp(0, n - 1);
                        plane[(y * n + x) as usize]
                    })
                    .sum();
                sum / (2 * r + 1) as f32
            })
            .collect()
    };
    pass(&pass(plane, (1, 0)), (0, 1))
}

/// An sRGB-encoded value in linear light.
fn linear(v: f32) -> f32 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// A linear value, clamped to full scale, as an sRGB-encoded `u16` sample.
fn encoded(v: f64) -> u16 {
    let v = v.clamp(0.0, 1.0);
    let s = if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (s * 65535.0).round() as u16
}

/// The scene as six RGB `u16` frames, defocused in linear light by box blurs
/// of 0 to 30 px, each sample with its own seeded Gaussian noise of `sigma` of
/// full scale, then sRGB-encoded.
pub fn stack(sigma: f32) -> MemStack<u16> {
    let scene: Vec<f32> = scene().iter().map(|&v| linear(v)).collect();
    let mut seed = 0x5EED_0087;
    let mut uniform = move || (f64::from(xorshift(&mut seed)) + 0.5) / 4_294_967_296.0;
    let frames = BLURS
        .iter()
        .map(|&radius| {
            box_blurred(&scene, radius)
                .iter()
                .flat_map(|&v| [v; 3])
                .map(|v| {
                    // Box-Muller.
                    let (u1, u2) = (uniform(), uniform());
                    let normal = (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos();
                    encoded(f64::from(v) + f64::from(sigma) * normal)
                })
                .collect()
        })
        .collect();
    MemStack::new(SIZE as u32, SIZE as u32, 3, frames)
}
