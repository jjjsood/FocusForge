// SPDX-License-Identifier: GPL-3.0-only

//! Staged composite and Z-Map planes of any size, for the seal and append tests that need a plane
//! longer than one band. Every test binary that declares `mod common;` compiles this module, and
//! not every binary uses every helper.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use focusforge_core::io::{Rect, TiffSpec, TiffWriter};
use focusforge_core::tile::SampleFormat;
use focusforge_core::zmap::{ZMapInfo, ZMapWriter};

/// A staged composite and Z-Map, with the little-endian bytes of the samples written into each.
pub struct StagedPlanes {
    pub composite: PathBuf,
    pub zmap: PathBuf,
    pub composite_le: Vec<u8>,
    pub zmap_le: Vec<u8>,
}

/// Writes `composite.tif` (`f32` samples when `float`) and `zmap.tif` into `dir`. `seed` makes the
/// samples differ between two sets of planes of one size.
pub fn stage_sized_planes(
    dir: &Path,
    width: u32,
    height: u32,
    samples_per_pixel: u32,
    float: bool,
    seed: u32,
) -> StagedPlanes {
    std::fs::create_dir_all(dir).unwrap();
    let full = Rect::new(0, 0, width, height);
    let spec = || TiffSpec {
        width,
        height,
        samples_per_pixel,
        description: Some("staged composite".to_string()),
    };
    let count = width as usize * height as usize * samples_per_pixel as usize;
    let composite = dir.join("composite.tif");
    let composite_le: Vec<u8> = if float {
        let samples: Vec<f32> = (0..count)
            .map(|i| match (i as u32).wrapping_add(seed) % 11 {
                7 => -250.5 - i as f32,
                3 => i as f32 * 100.25,
                _ => 90_000.0 + (i % 13) as f32 * 1.5 + seed as f32,
            })
            .collect();
        let mut writer = TiffWriter::create_as(&composite, spec(), SampleFormat::F32).unwrap();
        writer.write_tile(full, &samples).unwrap();
        writer.finish().unwrap();
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    } else {
        let samples: Vec<u16> = (0..count)
            .map(|i| ((i as u32).wrapping_mul(2_654_435_761).wrapping_add(seed) >> 16) as u16)
            .collect();
        let mut writer = TiffWriter::create(&composite, spec()).unwrap();
        writer.write_tile(full, &samples).unwrap();
        writer.finish().unwrap();
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    };

    let zmap = dir.join("zmap.tif");
    let plane: Vec<u16> = (0..width as usize * height as usize)
        .map(|i| ((i / (width as usize * 4)) as u32 + seed) as u16 % 8)
        .collect();
    let mut map = ZMapWriter::create(&zmap, ZMapInfo::new(width, height, 8).unwrap()).unwrap();
    map.write_tile(full, &plane).unwrap();
    map.finish().unwrap();
    let zmap_le = plane.iter().flat_map(|s| s.to_le_bytes()).collect();

    StagedPlanes {
        composite,
        zmap,
        composite_le,
        zmap_le,
    }
}

/// A directory held at `0o555` until the guard drops, so the next run can clear it.
#[cfg(unix)]
pub struct ReadOnlyDir(PathBuf);

#[cfg(unix)]
impl ReadOnlyDir {
    /// Makes `dir` read-only. A process that can still create a file there, as root can, fails
    /// the test: the permission premise does not hold.
    pub fn new(dir: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let guard = ReadOnlyDir(dir.to_path_buf());
        assert!(
            std::fs::File::create(dir.join("probe")).is_err(),
            "the permission premise does not hold: a read-only directory accepted a file (running as root?)"
        );
        guard
    }
}

#[cfg(unix)]
impl Drop for ReadOnlyDir {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// The names in `dir`, sorted.
pub fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}
