// SPDX-License-Identifier: GPL-3.0-or-later

//! Its own test binary: a counting `#[global_allocator]` is process-wide. The
//! counters are per thread, so the test runner's own threads cannot disturb
//! them. Counting allocations requires the `unsafe` `GlobalAlloc` trait below.
#![allow(unsafe_code)]

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::Write;

use flate2::Compression;
use flate2::write::ZlibEncoder;
use focusforge_core::io::{ByteOrder, TiffSegmentDecoder};
use weezl::BitOrder;
use weezl::encode::Encoder;

/// Allocations at or above this many bytes are counted: above any codec's own
/// state, below every segment buffer the matrix makes.
const THRESHOLD: usize = 96 * 1024;
/// Heap a codec keeps besides the segment buffers.
const CODEC_STATE: isize = 64 * 1024;

thread_local! {
    static LARGE_ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

struct CountingAllocator;

fn grow(bytes: usize) {
    LIVE.with(|live| {
        live.set(live.get() + bytes as isize);
        PEAK.with(|peak| peak.set(peak.get().max(live.get())));
    });
}

fn count_large(bytes: usize) {
    if bytes >= THRESHOLD {
        LARGE_ALLOCATIONS.with(|n| n.set(n.get() + 1));
    }
}

// SAFETY: every operation is forwarded to `System`; the only addition is
// thread-local counter updates that allocate nothing.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_large(layout.size());
        grow(layout.size());
        // SAFETY: `layout` is what the caller of `GlobalAlloc::alloc` must
        // already guarantee; forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count_large(layout.size());
        grow(layout.size());
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.with(|live| live.set(live.get() - layout.size() as isize));
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.with(|live| {
            live.set(live.get() + new_size as isize - layout.size() as isize);
            PEAK.with(|peak| peak.set(peak.get().max(live.get())));
        });
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

const SPP: u32 = 3;
const TILE: (u32, u32) = (1024, 64);

/// Which segment of which image a case decodes.
#[derive(Clone, Copy, Debug)]
enum Shape {
    /// One full-width strip of 1024 x 64.
    Strip,
    /// Tile 0 of a 2048 x 192 image: nothing is cropped.
    InteriorTile,
    /// The bottom-right tile of a 1500 x 100 image: cropped to 476 x 36.
    EdgeTile,
}

/// The image a case decodes from, the index of its segment and the part of
/// that segment inside the image. Every segment is stored as 1024 x 64.
struct Geometry {
    image: (u32, u32),
    index: usize,
    valid: (u32, u32),
}

impl Shape {
    fn geometry(self) -> Geometry {
        let (image, index, valid) = match self {
            Self::Strip => ((1024, 64), 0, TILE),
            Self::InteriorTile => ((2048, 192), 0, TILE),
            Self::EdgeTile => ((1500, 100), 3, (476, 36)),
        };
        Geometry {
            image,
            index,
            valid,
        }
    }

    fn tiled(self) -> bool {
        !matches!(self, Self::Strip)
    }
}

/// A deterministic sample below `1 << bits`.
fn sample(i: usize, bits: u32) -> u16 {
    let mixed = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40;
    (mixed as u16) & ((1u32 << bits) - 1) as u16
}

fn compress(compression: u16, raw: &[u8]) -> Vec<u8> {
    match compression {
        1 => raw.to_vec(),
        5 => Encoder::with_tiff_size_switch(BitOrder::Msb, 8)
            .encode(raw)
            .expect("LZW encodes the segment"),
        8 => {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(raw).expect("deflate takes the segment");
            encoder.finish().expect("deflate finishes the segment")
        }
        other => panic!("compression {other} is not part of the matrix"),
    }
}

struct Observed {
    large_allocations: usize,
    /// Peak heap during the decode beyond what the returned segment keeps.
    scratch_peak: isize,
    samples: Vec<u16>,
    capacity: usize,
}

fn decode_case(
    layout: Shape,
    compression: u16,
    predictor: u16,
    bits: u32,
    order: ByteOrder,
) -> (Observed, Vec<u16>, u64) {
    let Geometry {
        image,
        index,
        valid: (valid_w, valid_h),
    } = layout.geometry();
    let (stored_w, stored_h) = TILE;
    let spp = SPP as usize;
    let mask = (1u32 << bits) - 1;
    let stored: Vec<u16> = (0..(stored_w * stored_h) as usize * spp)
        .map(|i| sample(i, bits))
        .collect();

    let mut differenced = stored.clone();
    if predictor == 2 {
        for row in differenced.chunks_exact_mut(stored_w as usize * spp) {
            for i in (spp..row.len()).rev() {
                row[i] = (u32::from(row[i]).wrapping_sub(u32::from(row[i - spp])) & mask) as u16;
            }
        }
    }
    let raw: Vec<u8> = if bits == 8 {
        differenced.iter().map(|&v| v as u8).collect()
    } else {
        differenced
            .iter()
            .flat_map(|&v| match order {
                ByteOrder::Little => v.to_le_bytes(),
                ByteOrder::Big => v.to_be_bytes(),
            })
            .collect()
    };
    let file = compress(compression, &raw);

    let mut header = common::test_header(image.0, image.1, SPP, predictor, order, vec![0]);
    header.compression = compression;
    header.bits_per_sample = vec![bits as u16; spp].into_boxed_slice();
    if layout.tiled() {
        let tiles = (image.0.div_ceil(TILE.0) * image.1.div_ceil(TILE.1)) as usize;
        header.tile_width = Some(TILE.0);
        header.tile_length = Some(TILE.1);
        header.tile_offsets = vec![0; tiles];
        header.tile_byte_counts = vec![0; tiles];
        header.tile_byte_counts[index] = file.len() as u64;
        header.strip_offsets.clear();
        header.strip_byte_counts.clear();
    } else {
        header.rows_per_strip = stored_h;
        header.strip_byte_counts = vec![file.len() as u64];
    }
    let decoder = TiffSegmentDecoder::new(&header, &file).expect("generated header is valid");

    let live_before = LIVE.with(Cell::get);
    PEAK.with(|peak| peak.set(live_before));
    LARGE_ALLOCATIONS.with(|n| n.set(0));
    let segment = decoder.decode(index).expect("generated segment decodes");
    let live_after = LIVE.with(Cell::get);
    let peak = PEAK.with(Cell::get);
    let large_allocations = LARGE_ALLOCATIONS.with(Cell::get);

    assert_eq!(
        (segment.valid_width, segment.valid_height),
        (valid_w, valid_h)
    );
    let expected: Vec<u16> = (0..valid_h as usize)
        .flat_map(|y| {
            let stored = &stored;
            (0..valid_w as usize * spp).map(move |x| stored[y * stored_w as usize * spp + x])
        })
        .map(|v| if bits == 8 { v * 257 } else { v })
        .collect();
    let codec = if compression != 1 {
        u64::from(stored_w * stored_h * SPP) * u64::from(bits / 8) + 1
    } else if bits == 8 && predictor == 2 {
        u64::from(stored_w * stored_h * SPP)
    } else {
        0
    };
    let accounted = codec + u64::from((stored_w * stored_h - valid_w * valid_h) * SPP) * 2;
    let observed = Observed {
        large_allocations,
        scratch_peak: (peak - live_before) - (live_after - live_before),
        capacity: segment.samples.capacity(),
        samples: segment.samples,
    };
    (observed, expected, accounted)
}

#[test]
fn a_segment_decodes_through_two_buffers_within_the_accounted_scratch() {
    for layout in [Shape::Strip, Shape::InteriorTile, Shape::EdgeTile] {
        for compression in [1u16, 5, 8] {
            for predictor in [1u16, 2] {
                for bits in [8u32, 16] {
                    for order in [ByteOrder::Little, ByteOrder::Big] {
                        let label = format!(
                            "{layout:?} compression {compression} predictor {predictor} \
                             {bits}-bit {order:?}"
                        );
                        let (observed, expected, accounted) =
                            decode_case(layout, compression, predictor, bits, order);
                        assert_eq!(observed.samples, expected, "{label}: samples");
                        assert_eq!(
                            observed.capacity,
                            expected.len(),
                            "{label}: excess capacity is given back"
                        );
                        assert!(
                            observed.large_allocations <= 2,
                            "{label}: {} segment-sized allocations",
                            observed.large_allocations
                        );
                        assert!(
                            observed.scratch_peak <= accounted as isize + CODEC_STATE,
                            "{label}: scratch peak {} above the accounted {accounted}",
                            observed.scratch_peak
                        );
                    }
                }
            }
        }
    }
}
