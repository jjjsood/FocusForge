// SPDX-License-Identifier: GPL-3.0-only

//! The parity sample a device-choice measurement takes
//! (`focusforge_gpu::device_choice::parity_sample`): the real adapter's tile
//! agrees with the host twin's for every default method, aligned or not, in
//! both sample types, and a corrupted device tile does not.

use focusforge_core::algorithm::TileReader;
use focusforge_core::gpu::{DeviceQuery, FuseMethod};
use focusforge_core::params::{StackContext, resolve, resolved_values};
use focusforge_core::registry::find_stack;
use focusforge_core::tile::{Rect, SampleFormat};
use focusforge_gpu::device_choice::{ParitySample, fused_pair, parity_sample};
use focusforge_gpu::harness::gpu_backend;

use crate::common::{MantisF32, open_stack};

/// The measurement's own sample tile at the frame's corner, and a 128 px one
/// inside the frame.
fn sample_rects(min_side: u32) -> [Rect; 2] {
    [
        Rect::new(0, 0, min_side, min_side),
        Rect::new(192, 192, 128, 128),
    ]
}

fn share(sample: &ParitySample) -> f64 {
    100.0 * sample.off as f64 / sample.samples as f64
}

#[test]
fn the_calibration_sample_passes_on_the_adapter_and_fails_on_a_corrupted_device_tile() {
    let gpu = gpu_backend().expect("a usable GPU adapter");
    let u16_stack = open_stack();
    let f32_stack = MantisF32::open(0.0);
    let (width, height) = u16_stack.dimensions();
    let spp = u16_stack.header(0).samples_per_pixel;
    let context = StackContext::new(u16_stack.len(), width, height, spp);
    let readers: [(&dyn TileReader, SampleFormat, &str); 2] = [
        (&u16_stack, SampleFormat::U16, "u16"),
        (&f32_stack, SampleFormat::F32, "f32"),
    ];
    for id in ["laplacian", "weighted-average", "depth-map"] {
        let algorithm = find_stack(id).expect("a registered stacking algorithm");
        let values = resolved_values(
            &resolve(algorithm.params(), &Default::default(), &context).expect("default values"),
        );
        let method: FuseMethod = algorithm
            .device_method(&values)
            .expect("the algorithm has a device method");
        let min_side = algorithm.tile_support(&values).min_tile_size();
        for (reader, format, source) in readers {
            for aligned in [false, true] {
                let query = DeviceQuery {
                    algorithm,
                    values: &values,
                    method,
                    frame: (width, height),
                    samples_per_pixel: spp,
                    sample_format: format,
                    aligned,
                    device_tile_size: 128,
                    host_tile_size: 128,
                    threads: 1,
                    reader,
                    frames: u16_stack.len(),
                };
                for rect in sample_rects(min_side) {
                    let label = format!("{id} {source} aligned {aligned} {}px", rect.width);
                    let (host, device) =
                        fused_pair(gpu, &query, rect).expect("both sides fuse the tile");
                    let sample = parity_sample(&host, &device);
                    println!(
                        "{label}: off {} of {} ({:.4} %), worst {:.2}",
                        sample.off,
                        sample.samples,
                        share(&sample),
                        sample.worst
                    );
                    assert!(sample.passes(), "{label}: {sample:?}");

                    let mut tainted = device.clone();
                    if format == SampleFormat::F32 {
                        tainted[device.len() / 2] = f32::NAN;
                        let caught = parity_sample(&host, &tainted);
                        assert!(!caught.passes() && caught.non_finite, "{label}: {caught:?}");
                    } else {
                        tainted.iter_mut().step_by(64).for_each(|v| *v += 2.0);
                        let caught = parity_sample(&host, &tainted);
                        assert!(!caught.passes(), "{label}: 1.6 % moved: {caught:?}");
                    }

                    let mut one_off = device;
                    one_off[0] += 30000.0;
                    let single = parity_sample(&host, &one_off);
                    assert!(single.passes(), "{label}: one far-off sample: {single:?}");
                }
            }
        }
    }
}
