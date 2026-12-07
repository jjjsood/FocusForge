// SPDX-License-Identifier: GPL-3.0-only

//! Sample builders and a parameter lookup shared by the fusion unit tests.

use crate::params::{ParamDesc, ParamKind};
use crate::tile::{Rect, Tile};

/// A tile at the origin holding `samples`.
pub(crate) fn tile_of(width: u32, height: u32, spp: u32, samples: Vec<u16>) -> Tile {
    Tile {
        rect: Rect::new(0, 0, width, height),
        samples_per_pixel: spp,
        samples,
    }
}

/// A moderate-contrast checkerboard of 20000 and 40000.
pub(crate) fn checkerboard(width: u32, height: u32, spp: u32) -> Vec<u16> {
    checkerboard_amplitude(width, height, spp, 20000, 40000)
}

/// A checkerboard of `hi` on the pixels where `x + y` is even and `lo` on the
/// others, equal in every channel.
pub(crate) fn checkerboard_amplitude(
    width: u32,
    height: u32,
    spp: u32,
    lo: u16,
    hi: u16,
) -> Vec<u16> {
    let mut out = vec![0u16; width as usize * height as usize * spp as usize];
    for y in 0..height {
        for x in 0..width {
            let v = if (x + y) % 2 == 0 { hi } else { lo };
            for c in 0..spp {
                out[((y * width + x) * spp + c) as usize] = v;
            }
        }
    }
    out
}

/// The declared maximum of the integer parameter `id` in `params`.
pub(crate) fn declared_int_max(params: &[ParamDesc], id: &str) -> i64 {
    params
        .iter()
        .find(|parameter| parameter.id == id)
        .and_then(|parameter| match &parameter.kind {
            ParamKind::Int { max, .. } => Some(*max),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{id} must be declared as an integer parameter"))
}
