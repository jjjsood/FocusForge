// SPDX-License-Identifier: GPL-3.0-only

//! Times the CPU bicubic warp alone: one covered tile read through
//! [`WarpingReader`] over frames held in memory. Prints the best of
//! [`RUNS`] reads in nanoseconds per output pixel.

use std::hint::black_box;
use std::time::Instant;

use focusforge_core::algorithm::{ReadReq, TileReader};
use focusforge_core::align::{Transform, WarpingReader};
use focusforge_core::test_algorithms::MemStack;
use focusforge_core::tile::{Rect, Sample};

const FRAME: (u32, u32) = (2048, 1536);
const SIDE: u32 = 512;
const RUNS: usize = 30;

fn noise(len: usize) -> impl Iterator<Item = u16> {
    let mut state = 0x9e37_79b9_u32;
    std::iter::repeat_with(move || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (state >> 16) as u16
    })
    .take(len)
}

fn time<S: Sample>(reader: &dyn TileReader, spp: u32, t: Transform) -> f64 {
    let view = WarpingReader::new(reader, FRAME, spp, vec![t]);
    let rect = Rect::new(768, 512, SIDE, SIDE);
    let mut out = vec![S::default(); (SIDE * SIDE * spp) as usize];
    let best = (0..RUNS)
        .map(|_| {
            let start = Instant::now();
            let mask = view
                .read(
                    ReadReq::plain(0, black_box(rect)).covered(),
                    S::buf(&mut out),
                )
                .expect("the rect warps inside the frame");
            black_box((&out, mask));
            start.elapsed()
        })
        .min()
        .expect("at least one run");
    best.as_nanos() as f64 / f64::from(SIDE * SIDE)
}

fn main() {
    let shapes = [
        ("translation", Transform::translation(3.37, -2.61)),
        (
            "similarity",
            Transform::similarity(1.001, 0.01, 3.37, -2.61),
        ),
        (
            "projective",
            Transform::projective([
                [1.001, 0.002, 1.5],
                [-0.0015, 0.999, -2.0],
                [0.000_001, 0.000_001, 1.0],
            ]),
        ),
    ];
    println!(
        "{:<12} {:>3} {:>6} {:>10}",
        "transform", "spp", "type", "ns/pixel"
    );
    for spp in [1, 3] {
        let len = (FRAME.0 * FRAME.1 * spp) as usize;
        let narrow = MemStack::new(FRAME.0, FRAME.1, spp, vec![noise(len).collect()]);
        let wide = MemStack::new(
            FRAME.0,
            FRAME.1,
            spp,
            vec![noise(len).map(f32::from).collect()],
        );
        for (name, t) in shapes {
            let ns = time::<u16>(&narrow, spp, t);
            println!("{name:<12} {spp:>3} {:>6} {ns:>10.2}", "u16");
            let ns = time::<f32>(&wide, spp, t);
            println!("{name:<12} {spp:>3} {:>6} {ns:>10.2}", "f32");
        }
    }
}
