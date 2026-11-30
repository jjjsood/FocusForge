// SPDX-License-Identifier: GPL-3.0-or-later

//! Fixture- and reference-stack-backed reader tests. Unit-level, in-memory
//! header parsing lives in `crates/core/src/io/tiff/header.rs`'s own
//! `mod tests` instead -- see that file for the refusal and structural-error
//! coverage.

mod common;

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use focusforge_core::algorithm::TileReader;
use focusforge_core::io::test_frames::{ByteOrderSpec, FrameMetadata, write_frame_with_metadata};
use focusforge_core::io::{
    ByteOrder, Rect, Refusal, TiffError, TiffHeader, TiffSpec, TiffStack, TiffWriter,
};

fn mantis_512_dir() -> PathBuf {
    common::fixtures_dir().join("mantis-512")
}

fn mantis_64_dir() -> PathBuf {
    common::fixtures_dir().join("mantis-64")
}

fn mantis_64_frame(name: &str) -> PathBuf {
    mantis_64_dir().join(name)
}

/// Copy `source` (a little-endian, classic-TIFF fixture frame) to `dest`,
/// patching its `Compression` tag (259) from 1 to 5 in place. Built under
/// `env!("CARGO_TARGET_TMPDIR")` at each call site -- never under
/// `fixtures/`.
fn write_compressed_copy(source: &Path, dest: &Path) {
    let mut bytes = std::fs::read(source).expect("read fixture frame");
    assert_eq!(
        &bytes[0..2],
        b"II",
        "fixture frame must be little-endian for this byte-level patch"
    );
    let ifd_offset = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    let n_entries =
        u16::from_le_bytes(bytes[ifd_offset..ifd_offset + 2].try_into().unwrap()) as usize;
    let mut patched = false;
    for i in 0..n_entries {
        let entry_off = ifd_offset + 2 + i * 12;
        let tag = u16::from_le_bytes(bytes[entry_off..entry_off + 2].try_into().unwrap());
        if tag == 259 {
            // Compression: SHORT, count 1 -- always inline at entry+8..+10.
            bytes[entry_off + 8..entry_off + 10].copy_from_slice(&5u16.to_le_bytes());
            patched = true;
            break;
        }
    }
    assert!(
        patched,
        "Compression tag (259) not found in {}",
        source.display()
    );
    std::fs::write(dest, bytes).expect("write compressed copy");
}

/// Shell out to `tools/lib/rawtiff.py`, an independent Python reader, for
/// `rect` on `image_path`, returning the samples it read as `u16`. `None` --
/// a skip, not a failure -- when `python3` is not available.
fn golden_rect(image_path: &std::path::Path, rect: Rect, tag: &str) -> Option<Vec<u16>> {
    let script = common::workspace_root()
        .join("tools")
        .join("lib")
        .join("rawtiff.py");
    let out_path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("golden-{tag}.bin"));
    let spec = format!("{},{},{},{}", rect.x, rect.y, rect.width, rect.height);

    let output = match std::process::Command::new("python3")
        .arg(&script)
        .arg("--rect")
        .arg(&spec)
        .arg("--out")
        .arg(&out_path)
        .arg(image_path)
        .output()
    {
        Ok(output) => output,
        Err(_) => {
            eprintln!("skip: python3 not on PATH, skipping golden comparison");
            return None;
        }
    };
    assert!(
        output.status.success(),
        "rawtiff.py --rect failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let bytes = std::fs::read(&out_path).expect("golden output file must be readable");
    Some(
        bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect(),
    )
}

#[test]
fn opens_fixture_stack() {
    let stack = TiffStack::open(mantis_512_dir()).expect("mantis-512 must open");
    assert_eq!(stack.len(), 8);
    assert_eq!(stack.dimensions(), (512, 512));
}

#[test]
fn skips_non_tiff_and_refuses_empty_dir() {
    let tmp =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("skips_non_tiff_and_refuses_empty_dir");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    std::fs::copy(
        mantis_64_dir().join("frames").join("00.tif"),
        tmp.join("00.tif"),
    )
    .unwrap();
    std::fs::copy(
        mantis_64_dir().join("frames").join("01.tif"),
        tmp.join("01.tif"),
    )
    .unwrap();
    std::fs::write(tmp.join("README.md"), b"not a frame").unwrap();

    let stack = TiffStack::open(&tmp).expect("directory with 2 tiffs and a README must open");
    assert_eq!(stack.len(), 2, "README.md must not become a frame");

    let empty = tmp.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    match TiffStack::open(&empty) {
        Err(TiffError::NoFrames { .. }) => {}
        other => panic!("expected NoFrames for an empty directory, got {other:?}"),
    }
}

#[test]
fn tile_matches_rawtiff_rect() {
    let stack = TiffStack::open(mantis_512_dir()).expect("mantis-512 must open");
    let rect = Rect {
        x: 100,
        y: 150,
        width: 48,
        height: 48,
    };
    let tile = stack.read_tile(0, rect).expect("tile read must succeed");

    let frame_path = mantis_512_dir().join("frames").join("00.tif");
    let Some(golden) = golden_rect(&frame_path, rect, "tile_matches_rawtiff_rect") else {
        return;
    };
    assert_eq!(tile.samples, golden);
}

#[test]
fn mm_and_ii_references_agree() {
    let paths = vec![
        mantis_64_frame("reference.tif"),
        mantis_64_frame("reference-MM-rps8.tif"),
    ];
    let stack = TiffStack::open_files(&paths).expect("mixed II/MM references must open together");

    let rect = Rect {
        x: 5,
        y: 3,
        width: 48,
        height: 48,
    };
    let ii_tile = stack.read_tile(0, rect).expect("II reference tile");
    let mm_tile = stack.read_tile(1, rect).expect("MM reference tile");
    assert_eq!(
        ii_tile.samples, mm_tile.samples,
        "reference.tif and reference-MM-rps8.tif must be the same pixels"
    );
}

#[test]
fn tile_across_strip_boundary() {
    // reference-MM-rps8.tif is 64x64, RowsPerStrip=8: a 48px tile starting
    // at y=4 spans strips 0 through 6 (rows 4..52 over 8-row strips).
    let paths = vec![
        mantis_64_frame("reference.tif"),
        mantis_64_frame("reference-MM-rps8.tif"),
    ];
    let stack = TiffStack::open_files(&paths).expect("mixed II/MM references must open together");

    let rect = Rect {
        x: 0,
        y: 4,
        width: 48,
        height: 48,
    };
    let ii_tile = stack.read_tile(0, rect).expect("II reference tile");
    let mm_tile = stack
        .read_tile(1, rect)
        .expect("MM reference tile spanning strip boundaries");
    assert_eq!(ii_tile.samples, mm_tile.samples);
}

#[test]
fn tile_at_frame_edge() {
    let stack = TiffStack::open(mantis_512_dir()).expect("mantis-512 must open");
    let rect = Rect {
        x: 464,
        y: 464,
        width: 48,
        height: 48,
    };
    let tile = stack
        .read_tile(0, rect)
        .expect("edge tile must succeed, not be clipped away");
    assert_eq!(tile.width(), 48);
    assert_eq!(tile.height(), 48);
    assert_eq!(tile.samples.len(), 48 * 48 * 3);

    let frame_path = mantis_512_dir().join("frames").join("00.tif");
    let Some(golden) = golden_rect(&frame_path, rect, "tile_at_frame_edge") else {
        return;
    };
    assert_eq!(tile.samples, golden);
}

#[test]
fn tile_out_of_bounds_is_an_error() {
    let stack = TiffStack::open(mantis_512_dir()).expect("mantis-512 must open");

    let past_right = Rect {
        x: 500,
        y: 0,
        width: 48,
        height: 48,
    };
    match stack.read_tile(0, past_right) {
        Err(TiffError::OutOfBounds { .. }) => {}
        other => panic!("expected OutOfBounds past the right edge, got {other:?}"),
    }

    let zero_sized = Rect {
        x: 0,
        y: 0,
        width: 0,
        height: 10,
    };
    match stack.read_tile(0, zero_sized) {
        Err(TiffError::OutOfBounds { .. }) => {}
        other => panic!("expected OutOfBounds for a zero-sized rect, got {other:?}"),
    }
}

#[test]
fn read_tile_into_checks_buffer_size() {
    let stack = TiffStack::open(mantis_512_dir()).expect("mantis-512 must open");
    let rect = Rect {
        x: 0,
        y: 0,
        width: 48,
        height: 48,
    };
    let mut too_small = vec![0u16; 10];
    match stack.read_tile_into(0, rect, &mut too_small) {
        Err(TiffError::BufferSize { expected, got }) => {
            assert_eq!(expected, 48 * 48 * 3);
            assert_eq!(got, 10);
        }
        other => panic!("expected BufferSize, got {other:?}"),
    }
}

#[test]
fn reads_big_endian() {
    let stack = TiffStack::open_files(&[mantis_64_frame("reference-MM-rps8.tif")])
        .expect("MM reference must open");
    let rect = Rect {
        x: 0,
        y: 0,
        width: 64,
        height: 64,
    };
    let tile = stack
        .read_tile(0, rect)
        .expect("full-frame MM tile must read");
    assert_eq!(tile.samples.len(), 64 * 64 * 3);
}

#[test]
fn reads_any_rows_per_strip() {
    // rps=1 (the real stack's frames' own layout).
    let stack_rps1 = TiffStack::open_files(&[mantis_64_frame("reference.tif")]).unwrap();
    assert_eq!(stack_rps1.header(0).rows_per_strip, 1);
    let rect = Rect {
        x: 0,
        y: 0,
        width: 64,
        height: 64,
    };
    let tile_rps1 = stack_rps1.read_tile(0, rect).unwrap();

    // rps=8 (Mantis_Stacked.tif's own layout).
    let stack_rps8 = TiffStack::open_files(&[mantis_64_frame("reference-MM-rps8.tif")]).unwrap();
    assert_eq!(stack_rps8.header(0).rows_per_strip, 8);
    let tile_rps8 = stack_rps8.read_tile(0, rect).unwrap();

    assert_eq!(tile_rps1.samples, tile_rps8.samples);
}

/// Rows and columns `0, step, 2*step, …` of a step-1 read of `rect`.
fn subsample(full: &[u16], rect: Rect, spp: usize, step: u32) -> Vec<u16> {
    let mut out = Vec::new();
    for row in (0..rect.height).step_by(step as usize) {
        for col in (0..rect.width).step_by(step as usize) {
            let at = (row as usize * rect.width as usize + col as usize) * spp;
            out.extend_from_slice(&full[at..at + spp]);
        }
    }
    out
}

fn stepped_len(rect: Rect, spp: usize, step: u32) -> usize {
    rect.width.div_ceil(step) as usize * rect.height.div_ceil(step) as usize * spp
}

fn assert_stepped_matches_subsampled(stack: &TiffStack, frame: usize, rect: Rect) {
    let spp = stack.header(frame).samples_per_pixel as usize;
    let full = stack.read_tile(frame, rect).expect("step-1 read").samples;
    for step in [2u32, 3, 7] {
        let mut out = vec![0u16; stepped_len(rect, spp, step)];
        stack
            .read_tile_step_into(frame, rect, NonZeroU32::new(step).unwrap(), &mut out)
            .unwrap_or_else(|e| panic!("step {step} read of {rect:?}: {e}"));
        assert_eq!(
            out,
            subsample(&full, rect, spp, step),
            "step {step} over {rect:?} of frame {frame}"
        );
    }
}

#[test]
fn stepped_read_equals_subsampled_step1_read_on_mantis_512() {
    let stack = TiffStack::open(mantis_512_dir()).expect("mantis-512 must open");
    for frame in [0, stack.len() - 1] {
        // Sides not multiples of 2, 3 or 7.
        let rect = Rect {
            x: 17,
            y: 29,
            width: 101,
            height: 83,
        };
        assert_stepped_matches_subsampled(&stack, frame, rect);
        // Flush against the right and bottom edge.
        let edge = Rect {
            x: 512 - 95,
            y: 512 - 61,
            width: 95,
            height: 61,
        };
        assert_stepped_matches_subsampled(&stack, frame, edge);
    }
}

#[test]
fn stepped_read_covers_both_byte_orders_and_rows_per_strip() {
    for name in ["reference.tif", "reference-MM-rps8.tif"] {
        let stack = TiffStack::open_files(&[mantis_64_frame(name)]).unwrap();
        let whole = Rect {
            x: 0,
            y: 0,
            width: 64,
            height: 64,
        };
        assert_stepped_matches_subsampled(&stack, 0, whole);
        let odd = Rect {
            x: 5,
            y: 3,
            width: 59,
            height: 61,
        };
        assert_stepped_matches_subsampled(&stack, 0, odd);
    }
}

#[test]
fn stepped_read_refuses_an_undecimated_buffer() {
    let stack = TiffStack::open(mantis_512_dir()).expect("mantis-512 must open");
    let rect = Rect {
        x: 0,
        y: 0,
        width: 50,
        height: 49,
    };
    let mut undecimated = vec![0u16; 50 * 49 * 3];
    match stack.read_tile_step_into(0, rect, NonZeroU32::new(3).unwrap(), &mut undecimated) {
        Err(TiffError::BufferSize { expected, got }) => {
            assert_eq!(expected, 17 * 17 * 3);
            assert_eq!(got, 50 * 49 * 3);
        }
        other => panic!("expected BufferSize, got {other:?}"),
    }
}

#[test]
fn stepped_read_keeps_the_out_of_bounds_refusal() {
    let stack = TiffStack::open(mantis_512_dir()).expect("mantis-512 must open");
    let past_bottom = Rect {
        x: 0,
        y: 500,
        width: 10,
        height: 13,
    };
    let mut out = vec![0u16; stepped_len(past_bottom, 3, 4)];
    match stack.read_tile_step_into(0, past_bottom, NonZeroU32::new(4).unwrap(), &mut out) {
        Err(TiffError::OutOfBounds { .. }) => {}
        other => panic!("expected OutOfBounds, got {other:?}"),
    }
}

#[test]
fn refuses_mismatched_frames() {
    let paths = vec![
        mantis_512_dir().join("frames").join("00.tif"),
        mantis_64_dir().join("frames").join("00.tif"),
    ];
    match TiffStack::open_files(&paths) {
        Err(TiffError::FrameMismatch { path, .. }) => {
            assert_eq!(path, mantis_64_dir().join("frames").join("00.tif"));
        }
        other => panic!("expected FrameMismatch, got {other:?}"),
    }
}

#[test]
fn accepts_mixed_byte_order_and_rps() {
    let paths = vec![
        mantis_64_frame("reference.tif"),
        mantis_64_frame("reference-MM-rps8.tif"),
    ];
    let stack = TiffStack::open_files(&paths).expect("byte order and rps must not be compared");
    assert_eq!(stack.len(), 2);
}

#[test]
fn open_files_refuses_a_compressed_frame() {
    let dest = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("open_files_refuses_a_compressed_frame.tif");
    write_compressed_copy(&mantis_64_dir().join("frames").join("00.tif"), &dest);

    match TiffStack::open_files(std::slice::from_ref(&dest)) {
        Err(TiffError::Unsupported {
            path,
            refusal: Refusal::Compressed(5),
        }) => {
            assert_eq!(path, dest);
        }
        other => panic!("expected Unsupported(Compressed(5)) naming {dest:?}, got {other:?}"),
    }
}

#[test]
fn open_dir_refuses_a_compressed_frame() {
    let tmp =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("open_dir_refuses_a_compressed_frame");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let dest = tmp.join("00.tif");
    write_compressed_copy(&mantis_64_dir().join("frames").join("00.tif"), &dest);

    match TiffStack::open(&tmp) {
        Err(TiffError::Unsupported {
            path,
            refusal: Refusal::Compressed(5),
        }) => {
            assert_eq!(path, dest);
        }
        other => panic!("expected Unsupported(Compressed(5)) naming {dest:?}, got {other:?}"),
    }
}

#[test]
fn header_probe_reports_refusal_without_error() {
    let dest = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("header_probe_reports_refusal_without_error.tif");
    write_compressed_copy(&mantis_64_dir().join("frames").join("00.tif"), &dest);

    let header = TiffHeader::open(&dest).expect("a compressed file must still probe Ok");
    assert_eq!(header.refusal, Some(Refusal::Compressed(5)));
    assert_eq!(header.width, 64);
    assert_eq!(header.height, 64);
}

#[test]
fn tiff_stack_is_a_tile_reader() {
    let stack = TiffStack::open(mantis_512_dir()).expect("mantis-512 must open");
    let rect = Rect {
        x: 100,
        y: 150,
        width: 48,
        height: 48,
    };

    let inherent = stack
        .read_tile(0, rect)
        .expect("inherent read must succeed");

    let mut via_trait = vec![0u16; inherent.samples.len()];
    TileReader::read_tile_into(&stack, 0, rect, &mut via_trait).expect("trait read must succeed");

    assert_eq!(
        inherent.samples, via_trait,
        "&dyn TileReader must read the same bytes as the inherent method"
    );
}

#[test]
#[ignore = "reads the 16 GB reference stack"]
fn reads_the_reference_stack() {
    let Some(stack_dir) = common::reference_stack_dir() else {
        return;
    };

    let mut frame_paths: Vec<PathBuf> = std::fs::read_dir(&stack_dir)
        .expect("the reference stack must be readable")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with("20260829-IMG_") && n.to_ascii_lowercase().ends_with(".tif")
            })
        })
        .collect();
    frame_paths.sort();
    assert_eq!(
        frame_paths.len(),
        61,
        "expected 61 source frames in the reference stack"
    );

    let reference_path = stack_dir.join("Mantis_Stacked.tif");

    let start = std::time::Instant::now();
    let stack = TiffStack::open_files(&frame_paths).expect("all 61 source frames must open");
    assert_eq!(stack.len(), 61);
    assert_eq!(stack.dimensions(), (8192, 5464));

    let rect = Rect {
        x: 0,
        y: 0,
        width: 256,
        height: 256,
    };
    for i in 0..stack.len() {
        let header = stack.header(i);
        assert_eq!(header.samples_per_pixel, 3);
        assert_eq!(header.bits_per_sample.first().copied(), Some(16));
        assert_eq!(header.compression, 1);
        assert_eq!(header.planar_config, 1);
        assert_eq!(header.photometric, 2);
        assert_eq!(header.rows_per_strip, 1);
        assert_eq!(header.strip_count(), 5464);
        assert_eq!(header.row_bytes(), 49152);

        let tile = stack
            .read_tile(i, rect)
            .expect("one 256px tile per frame must read");
        assert_eq!(tile.samples.len(), 256 * 256 * 3);
    }

    let reference_stack =
        TiffStack::open_files(&[reference_path]).expect("Mantis_Stacked.tif must open");
    let reference_header = reference_stack.header(0);
    assert_eq!(reference_stack.dimensions(), (8192, 5464));
    assert_eq!(reference_header.rows_per_strip, 8);
    assert_eq!(reference_header.strip_count(), 683);
    let reference_tile = reference_stack
        .read_tile(0, rect)
        .expect("reference tile must read");
    assert_eq!(reference_tile.samples.len(), 256 * 256 * 3);

    eprintln!(
        "reads_the_reference_stack: opened 61 frames + reference, read 62 tiles in {:?}",
        start.elapsed()
    );
}

// --- capture time -----------------------------------------------------------
//
// `DateTimeOriginal` (36867) is what grouping reads. No committed fixture
// frame carries it and `TiffWriter` cannot write one, so these three cases
// build their own frames through `io::test_frames` (behind the
// `test-algorithms` feature, enabled for this crate's tests by its own
// dev-dependency on itself).

fn capture_time_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir must be creatable");
    dir
}

#[test]
fn date_time_original_is_read_from_ifd0() {
    let dir = capture_time_dir("date_time_original_ifd0");
    let path = dir.join("frame.tif");
    focusforge_core::io::test_frames::write_frame_with_capture_time(
        &path,
        8,
        4,
        Some("2026:08:29 18:42:41"),
    )
    .expect("test frame must write");

    let header = TiffHeader::open(&path).expect("test frame must parse");
    assert_eq!(
        header.date_time_original.as_deref(),
        Some("2026:08:29 18:42:41")
    );
    // Still a genuinely valid frame, not just a parseable header.
    let stack = TiffStack::open_files(&[path]).expect("test frame must open as a stack");
    assert_eq!(stack.dimensions(), (8, 4));
}

#[test]
fn date_time_original_falls_back_to_the_exif_sub_ifd() {
    let dir = capture_time_dir("date_time_original_sub_ifd");
    let path = dir.join("frame.tif");
    focusforge_core::io::test_frames::write_frame_with_exif_capture_time(
        &path,
        8,
        4,
        "2026:08:29 18:42:43",
    )
    .expect("test frame must write");

    let header = TiffHeader::open(&path).expect("test frame must parse");
    assert_eq!(
        header.date_time_original.as_deref(),
        Some("2026:08:29 18:42:43"),
        "36867 behind the 34665 pointer must be found when IFD0 has none"
    );
}

#[test]
fn date_time_original_survives_a_junk_exif_pointer() {
    let dir = capture_time_dir("date_time_original_junk_pointer");
    let path = dir.join("frame.tif");
    focusforge_core::io::test_frames::write_frame_with_junk_exif_pointer(&path, 8, 4)
        .expect("test frame must write");

    let header = TiffHeader::open(&path)
        .expect("a junk EXIF pointer must not make an otherwise good frame unreadable");
    assert_eq!(header.date_time_original, None);
    let stack = TiffStack::open_files(&[path]).expect("the frame must still open as a stack");
    assert_eq!(stack.dimensions(), (8, 4));
}

/// Every sample of one frame, decoded one at a time from the file's own bytes
/// at the header's strip offsets: `read` turns one sample's bytes into `T`.
fn reference_samples<T, const N: usize>(
    header: &TiffHeader,
    read: impl Fn(ByteOrder, [u8; N]) -> T,
) -> Vec<T> {
    let bytes = std::fs::read(&header.path).expect("the frame reads back");
    let row_bytes = header.width as usize * header.samples_per_pixel as usize * N;
    let mut samples = Vec::new();
    for (&offset, &count) in header.strip_offsets.iter().zip(&header.strip_byte_counts) {
        let strip = &bytes[offset as usize..(offset + count) as usize];
        assert_eq!(strip.len() % row_bytes, 0, "whole rows per strip");
        for sample in strip.chunks_exact(N) {
            samples.push(read(header.byte_order, sample.try_into().expect("N bytes")));
        }
    }
    samples
}

/// The `rect` window of a whole-frame sample vector, then every `step`-th row
/// and column of it.
fn window<T: Copy>(frame: &[T], header: &TiffHeader, rect: Rect, step: u32) -> Vec<T> {
    let spp = header.samples_per_pixel as usize;
    let mut out = Vec::new();
    for row in (rect.y..rect.y + rect.height).step_by(step as usize) {
        for col in (rect.x..rect.x + rect.width).step_by(step as usize) {
            let at = (row as usize * header.width as usize + col as usize) * spp;
            out.extend_from_slice(&frame[at..at + spp]);
        }
    }
    out
}

/// An interior rect with odd sides, and one flush with the right and bottom
/// edges.
fn conversion_rects(width: u32, height: u32) -> [Rect; 2] {
    [
        Rect {
            x: 3,
            y: 2,
            width: 21,
            height: 15,
        },
        Rect {
            x: width - 17,
            y: height - 9,
            width: 17,
            height: 9,
        },
    ]
}

fn assert_u16_reads_match_the_file(stack: &TiffStack, frame: usize) {
    let header = stack.header(frame);
    let spp = header.samples_per_pixel as usize;
    let whole = reference_samples(header, |order, b: [u8; 2]| match order {
        ByteOrder::Little => u16::from_le_bytes(b),
        ByteOrder::Big => u16::from_be_bytes(b),
    });
    for rect in conversion_rects(header.width, header.height) {
        let label = format!("frame {frame} ({}) {rect:?}", header.byte_order.tag());
        let mut got = vec![0u16; rect.width as usize * rect.height as usize * spp];
        stack.read_tile_into(frame, rect, &mut got).expect(&label);
        assert_eq!(got, window(&whole, header, rect, 1), "u16 read, {label}");

        let mut wide = vec![0f32; got.len()];
        stack
            .read_tile_f32_into(frame, rect, &mut wide)
            .expect(&label);
        let expected: Vec<f32> = window(&whole, header, rect, 1)
            .into_iter()
            .map(f32::from)
            .collect();
        assert_eq!(wide, expected, "f32 read, {label}");

        for step in [2u32, 3, 7] {
            let mut out = vec![0u16; stepped_len(rect, spp, step)];
            stack
                .read_tile_step_into(frame, rect, NonZeroU32::new(step).unwrap(), &mut out)
                .expect(&label);
            assert_eq!(
                out,
                window(&whole, header, rect, step),
                "step {step}, {label}"
            );
        }
    }
}

#[test]
fn bulk_conversion_matches_per_sample_decode() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("bulk_conversion");
    std::fs::create_dir_all(&dir).expect("scratch directory");
    let mut paths = Vec::new();
    for order in [ByteOrder::Little, ByteOrder::Big] {
        let path = dir.join(format!("{}.tif", order.tag()));
        let meta = FrameMetadata {
            byte_order: ByteOrderSpec(order),
            ..FrameMetadata::default()
        };
        write_frame_with_metadata(&path, 37, 23, &meta).expect("test frame must write");
        paths.push(path);
    }
    let stack = TiffStack::open_files(&paths).expect("a mixed-order stack opens");
    for frame in 0..stack.len() {
        assert_u16_reads_match_the_file(&stack, frame);
    }

    let mantis = TiffStack::open_files(&[
        mantis_64_frame("reference.tif"),
        mantis_64_frame("reference-MM-rps8.tif"),
    ])
    .expect("the II rps 1 and MM rps 8 references open as one stack");
    for frame in 0..mantis.len() {
        assert_u16_reads_match_the_file(&mantis, frame);
    }

    let staged = dir.join("float.tif");
    let spec = TiffSpec {
        width: 37,
        height: 23,
        samples_per_pixel: 3,
        description: None,
    };
    let mut writer = TiffWriter::create_f32(&staged, spec).expect("create_f32");
    let samples: Vec<f32> = (0..37 * 23 * 3)
        .map(|i| (i as f32).mul_add(0.37, -12.25) + 70_000.0 * (i % 3) as f32)
        .collect();
    let whole = Rect {
        x: 0,
        y: 0,
        width: 37,
        height: 23,
    };
    writer
        .write_tile_f32(whole, &samples)
        .expect("write_tile_f32");
    writer.finish().expect("finish");
    let staged_be = dir.join("float-be.tif");
    big_endian_copy(&staged, &staged_be);
    let bits = |v: &[f32]| v.iter().map(|s| s.to_bits()).collect::<Vec<_>>();
    for path in [&staged, &staged_be] {
        let float = TiffStack::open_staged(path).expect("open_staged");
        let header = float.header(0);
        let file = reference_samples(header, |order, b: [u8; 4]| match order {
            ByteOrder::Little => f32::from_le_bytes(b),
            ByteOrder::Big => f32::from_be_bytes(b),
        });
        let narrowed: Vec<u16> = file
            .iter()
            .map(|s| (s.clamp(0.0, 65_535.0) + 0.5).floor() as u16)
            .collect();
        assert!(narrowed.contains(&0) && narrowed.contains(&65_535));
        for rect in conversion_rects(37, 23) {
            let label = format!("float frame ({}) {rect:?}", header.byte_order.tag());
            let mut got = vec![0f32; rect.width as usize * rect.height as usize * 3];
            float.read_tile_f32_into(0, rect, &mut got).expect(&label);
            assert_eq!(
                bits(&got),
                bits(&window(&file, header, rect, 1)),
                "f32 read, {label}"
            );

            let mut narrow = vec![0u16; got.len()];
            float.read_tile_into(0, rect, &mut narrow).expect(&label);
            assert_eq!(
                narrow,
                window(&narrowed, header, rect, 1),
                "u16 read, {label}"
            );

            for step in [2u32, 3, 7] {
                let step_by = NonZeroU32::new(step).unwrap();
                let mut narrow = vec![0u16; stepped_len(rect, 3, step)];
                float
                    .read_tile_step_into(0, rect, step_by, &mut narrow)
                    .expect(&label);
                assert_eq!(
                    narrow,
                    window(&narrowed, header, rect, step),
                    "u16 step {step}, {label}"
                );

                let mut wide = vec![0f32; narrow.len()];
                float
                    .read_tile_step_f32_into(0, rect, step_by, &mut wide)
                    .expect(&label);
                assert_eq!(
                    bits(&wide),
                    bits(&window(&file, header, rect, step)),
                    "f32 step {step}, {label}"
                );
            }
        }
    }
}

/// `src` rewritten as a big-endian file: the header, the IFD and every tag
/// value swapped element by element, the strips swapped sample by sample.
fn big_endian_copy(src: &Path, dst: &Path) {
    let header = TiffHeader::open(src).expect("the staged frame parses");
    let mut bytes = std::fs::read(src).expect("the staged frame reads back");
    assert_eq!(&bytes[..2], b"II");
    let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
    let u32_at = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
    for (&offset, &count) in header.strip_offsets.iter().zip(&header.strip_byte_counts) {
        for sample in bytes[offset as usize..(offset + count) as usize].chunks_exact_mut(4) {
            sample.reverse();
        }
    }
    let ifd = u32_at(&bytes, 4) as usize;
    let entries = u16_at(&bytes, ifd) as usize;
    for entry in (0..entries).map(|i| ifd + 2 + i * 12) {
        let element = match u16_at(&bytes, entry + 2) {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 11 => 4,
            5 | 10 | 12 => 8,
            other => panic!("tag type {other} is not handled"),
        };
        let total = element * u32_at(&bytes, entry + 4) as usize;
        let value = if total <= 4 {
            entry + 8
        } else {
            u32_at(&bytes, entry + 8) as usize
        };
        let swap = if element == 8 { 4 } else { element };
        for chunk in bytes[value..value + total].chunks_exact_mut(swap) {
            chunk.reverse();
        }
        bytes[entry..entry + 2].reverse();
        bytes[entry + 2..entry + 4].reverse();
        bytes[entry + 4..entry + 8].reverse();
        if total > 4 {
            bytes[entry + 8..entry + 12].reverse();
        }
    }
    bytes[ifd..ifd + 2].reverse();
    let next = ifd + 2 + entries * 12;
    bytes[next..next + 4].reverse();
    bytes[..2].copy_from_slice(b"MM");
    bytes[2..4].reverse();
    bytes[4..8].reverse();
    std::fs::write(dst, bytes).expect("the big-endian copy writes");
}
