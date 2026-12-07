// SPDX-License-Identifier: GPL-3.0-only

//! Its own test binary: a counting `#[global_allocator]` is process-wide, so it
//! must not share a binary with other tests. The size tracked is the largest
//! single allocation per thread, so the test runner's own threads cannot
//! inflate it. Tracking allocations requires the `unsafe` `GlobalAlloc` trait
//! in `common/counting_alloc.rs`.
#![allow(unsafe_code)]

use std::cell::Cell;
use std::path::Path;

use focusforge_core::algorithm::TileOutput;
use focusforge_core::fuse::{FusionConsumer, FusionGeometry};
use focusforge_core::io::{TiffSpec, TiffWriter};
use focusforge_core::params::ParamValues;
use focusforge_core::registry;
use focusforge_core::tile::{PlannedTile, Rect, Sample, Tile, TileJob, TilePlan};
use focusforge_core::zmap::{ZMapInfo, ZMapWriter};

#[path = "common/counting_alloc.rs"]
mod counting_alloc;
use counting_alloc::LARGEST;

#[global_allocator]
static ALLOCATOR: counting_alloc::PerThread = counting_alloc::PerThread;

const FRAME: (u32, u32) = (100, 70);
const SPP: u32 = 3;
const FRAME_COUNT: u32 = 4;
const CROP: Rect = Rect::new(7, 5, 70, 50);
/// An allocation this large is a tile-sized buffer; the coverage tracker's
/// per-row interval vectors stay far below it.
const TILE_BUFFER: usize = 1024;

/// The sample at frame coordinate `(x, y)`, channel `c`: a function of
/// position alone, so overlapping tiles agree.
fn sample_at(x: u32, y: u32, c: u32) -> f32 {
    (x * 7 + y * 131 + c * 1009) as f32 + 0.25
}

fn zmap_at(x: u32, y: u32) -> u16 {
    ((x + y) % FRAME_COUNT) as u16
}

fn output_for<S>(read: Rect, make: impl Fn(f32) -> S) -> TileOutput<S> {
    let mut samples = Vec::new();
    let mut zmap = Vec::new();
    for y in read.y..read.y + read.height {
        for x in read.x..read.x + read.width {
            samples.extend((0..SPP).map(|c| make(sample_at(x, y, c))));
            zmap.push(zmap_at(x, y));
        }
    }
    TileOutput {
        tile: Tile {
            rect: read,
            samples_per_pixel: SPP,
            samples,
        },
        zmap,
        sharpness: None,
    }
}

/// The tiles to drive: the one frame-wide tile first, then tiles with a
/// margin around a narrower interior, then small tiles without one; the
/// interiors straddle the crop edges.
fn plan_tiles() -> Vec<PlannedTile> {
    [(128, 1), (80, 1), (24, 0)]
        .into_iter()
        .flat_map(|(tile_size, levels)| {
            TilePlan::new(FRAME.0, FRAME.1, tile_size, levels)
                .expect("plan")
                .tiles()
                .to_vec()
        })
        .collect()
}

fn geometry() -> FusionGeometry {
    FusionGeometry {
        width: FRAME.0,
        height: FRAME.1,
        samples_per_pixel: SPP,
        frame_count: FRAME_COUNT,
        crop: Some(CROP),
        description: None,
    }
}

/// Writes the reference plane files: `Tile::crop_into` into a fresh buffer,
/// then `write_tile` at the crop-translated rect.
fn write_reference<S: Sample + Default>(
    dir: &Path,
    tiles: &[PlannedTile],
    make: impl Fn(f32) -> S,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let spec = TiffSpec {
        width: CROP.width,
        height: CROP.height,
        samples_per_pixel: SPP,
        description: None,
    };
    let composite_path = dir.join("reference-composite.tif");
    let zmap_path = dir.join("reference-zmap.tif");
    let mut composite =
        TiffWriter::create_as(&composite_path, spec, S::FORMAT).expect("reference composite");
    let mut zmap = ZMapWriter::create(
        &zmap_path,
        ZMapInfo::new(CROP.width, CROP.height, FRAME_COUNT).unwrap(),
    )
    .expect("reference zmap");
    for tile in tiles {
        let Some(target) = tile.interior().intersect(CROP) else {
            continue;
        };
        let output = output_for(tile.read(), &make);
        let mut cropped = vec![S::default(); (target.width * target.height * SPP) as usize];
        output.tile.crop_into(target, &mut cropped).unwrap();
        let written = Rect {
            x: target.x - CROP.x,
            y: target.y - CROP.y,
            ..target
        };
        composite.write_tile(written, &cropped).unwrap();
        let read = tile.read();
        let mut indices = Vec::new();
        for y in target.y..target.y + target.height {
            let row = ((y - read.y) * read.width + (target.x - read.x)) as usize;
            indices.extend_from_slice(&output.zmap[row..row + target.width as usize]);
        }
        zmap.write_tile(written, &indices).unwrap();
    }
    composite.finish().unwrap();
    zmap.finish().unwrap();
    (composite_path, zmap_path)
}

fn check_format<S: Sample + Default>(make: impl Fn(f32) -> S + Copy) {
    let format = S::FORMAT;
    let dir = tempfile::tempdir().unwrap();
    let composite_path = dir.path().join("composite.tif");
    let zmap_path = dir.path().join("zmap.tif");
    let algorithm = registry::find_stack("laplacian").expect("laplacian is registered");
    let consumer = FusionConsumer::create_as(
        algorithm,
        ParamValues::new(),
        &composite_path,
        Some(&zmap_path),
        geometry(),
        format,
    )
    .expect("consumer");

    let tiles = plan_tiles();
    let outputs: Vec<TileOutput<S>> = tiles.iter().map(|t| output_for(t.read(), make)).collect();
    let mut largest_after_first = 0;
    for (index, (tile, output)) in tiles.iter().zip(&outputs).enumerate() {
        let job = TileJob::without_frame_tiles(tile, dir.path());
        LARGEST.with(|largest| largest.set(0));
        consumer.write_output(&job, output).unwrap();
        if index > 0 {
            largest_after_first = largest_after_first.max(LARGEST.with(Cell::get));
        }
    }
    assert!(
        largest_after_first < TILE_BUFFER,
        "{format:?}: a call after the first allocated {largest_after_first} bytes in one piece"
    );
    consumer.finish().expect("full coverage of the crop");

    let (reference_composite, reference_zmap) = write_reference(dir.path(), &tiles, make);
    assert_eq!(
        std::fs::read(&composite_path).unwrap(),
        std::fs::read(reference_composite).unwrap(),
        "{format:?}: composite bytes"
    );
    assert_eq!(
        std::fs::read(&zmap_path).unwrap(),
        std::fs::read(reference_zmap).unwrap(),
        "{format:?}: Z-Map bytes"
    );
}

#[test]
fn fuse_consumer_writes_without_per_tile_crop_buffer() {
    check_format(|value| value as u16);
    check_format::<f32>(|value| value);
}
