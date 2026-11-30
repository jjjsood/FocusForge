// SPDX-License-Identifier: GPL-3.0-or-later

//! JPEG frames: widening, tiling, the decoded-frame cache, refusals and EXIF
//! orientation. Frames are encoded in memory with standard Huffman tables.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use focusforge_core::algorithm::{AlgorithmError, TileReader};
use focusforge_core::io::test_frames::{
    ByteOrderSpec, FrameMetadata, ascii_entry, rational_bo, shorts_bo,
    write_frame_with_capture_time, write_frame_with_exif_capture_time,
    write_frame_with_junk_exif_pointer, write_frame_with_metadata,
};
use focusforge_core::io::{
    ByteOrder, DevelopStore, FrameError, FrameReader, GroupSignal, JpegError, JpegStack,
    ReaderKind, Rect, SourceKind, SourceMetadata, capture_time, open_frame_set, propose,
    read_source_metadata,
};
use focusforge_core::job::JobControl;
use focusforge_core::params::ParamValues;
use focusforge_core::pipeline::{
    FuseOutcome, FuseRequest, PipelineError, StageObserver, VolumeSpace,
};
use focusforge_core::sharp_areas::{count_sharp_areas, develop_for_count};
use focusforge_core::tile::{HostBudget, NoControl};

use crate::common::{CancelOnDevelop, LastStage, assert_scratch_empty, fuse_request, target_tmp};
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

const BIG: u64 = 1 << 30;

fn pixels(width: u32, height: u32, components: usize) -> Vec<u8> {
    (0..width as usize * height as usize * components)
        .map(|i| {
            let pixel = (i / components) as u32;
            let (x, y) = (pixel % width, pixel / width);
            ((x * 5 + y * 9 + (i % components) as u32 * 40 + x * y) % 251) as u8
        })
        .collect()
}

fn encode_with(
    width: u32,
    height: u32,
    color: ColorType,
    data: &[u8],
    sampling: SamplingFactor,
    exif: Option<&[u8]>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = Encoder::new(&mut out, 90);
    encoder.set_sampling_factor(sampling);
    if let Some(exif) = exif {
        encoder.add_exif_metadata(exif).expect("EXIF segment fits");
    }
    encoder
        .encode(data, width as u16, height as u16, color)
        .expect("frame encodes");
    out
}

fn encode(
    width: u32,
    height: u32,
    components: usize,
    sampling: SamplingFactor,
    exif: Option<&[u8]>,
) -> Vec<u8> {
    let color = if components == 1 {
        ColorType::Luma
    } else {
        ColorType::Rgb
    };
    let data = pixels(width, height, components);
    encode_with(width, height, color, &data, sampling, exif)
}

/// The decoder's own 8-bit output for `bytes`.
fn reference(bytes: &[u8], components: usize) -> Vec<u8> {
    let colorspace = if components == 1 {
        ColorSpace::Luma
    } else {
        ColorSpace::RGB
    };
    JpegDecoder::new_with_options(
        ZCursor::new(bytes),
        DecoderOptions::default().jpeg_set_out_colorspace(colorspace),
    )
    .decode()
    .expect("reference decode")
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).expect("frame file");
    path
}

fn full(reader: &dyn FrameReader, frame: usize) -> Vec<u16> {
    let (width, height) = reader.dimensions();
    let spp = reader.frame(frame).samples_per_pixel as usize;
    let mut out = vec![0; width as usize * height as usize * spp];
    reader
        .read_tile_into(
            frame,
            Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            &mut out,
        )
        .expect("whole frame reads");
    out
}

fn widened(samples: &[u8]) -> Vec<u16> {
    samples.iter().map(|&v| u16::from(v) * 257).collect()
}

fn tile_error(reader: &JpegStack, frame: usize) -> String {
    let mut out = [0; 3];
    reader
        .read_tile_into(
            frame,
            Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            &mut out[..reader.frame(frame).samples_per_pixel as usize],
        )
        .expect_err("frame is refused")
        .to_string()
}

#[test]
fn jpeg_samples_are_widened() {
    let dir = tempfile::tempdir().expect("temporary directory");
    for (components, sampling) in [
        (1, SamplingFactor::F_1_1),
        (3, SamplingFactor::F_1_1),
        (3, SamplingFactor::F_2_2),
    ] {
        let bytes = encode(37, 23, components, sampling, None);
        let path = write(
            dir.path(),
            &format!("c{components}-{sampling:?}.jpg"),
            &bytes,
        );
        let set = open_frame_set(&[path], HostBudget::explicit(BIG)).expect("JPEG set opens");
        assert_eq!(set.kind, ReaderKind::Jpeg);
        assert_eq!(set.reader.dimensions(), (37, 23));
        assert_eq!(set.reader.frame(0).samples_per_pixel, components as u32);
        assert_eq!(
            full(set.reader.as_ref(), 0),
            widened(&reference(&bytes, components)),
            "{components} components, {sampling:?}"
        );
    }
}

#[test]
fn jpeg_tiles_match_whole_frame() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let bytes = encode(37, 23, 3, SamplingFactor::F_2_2, None);
    let path = write(dir.path(), "00.jpg", &bytes);
    let reader =
        JpegStack::open_files_with_budget(std::slice::from_ref(&path), BIG).expect("opens");
    let whole = full(&reader, 0);
    for y in (0..23).step_by(11) {
        for x in (0..37).step_by(16) {
            let rect = Rect {
                x,
                y,
                width: 16.min(37 - x),
                height: 11.min(23 - y),
            };
            let mut tile = vec![0; (rect.width * rect.height * 3) as usize];
            reader
                .read_tile_into(0, rect, &mut tile)
                .expect("tile reads");
            let expected: Vec<u16> = (rect.y..rect.y + rect.height)
                .flat_map(|row| {
                    let start = ((row * 37 + rect.x) * 3) as usize;
                    whole[start..start + (rect.width * 3) as usize].to_vec()
                })
                .collect();
            assert_eq!(tile, expected, "tile at {x},{y}");
        }
    }
    let outside = Rect {
        x: 30,
        y: 0,
        width: 16,
        height: 1,
    };
    assert!(matches!(
        reader.read_tile_into(0, outside, &mut [0; 48]),
        Err(AlgorithmError::Frame(FrameError::Jpeg(JpegError::OutOfBounds { path: named, .. })))
            if named == path
    ));
    let inside = Rect {
        x: 0,
        y: 0,
        width: 2,
        height: 2,
    };
    assert!(matches!(
        reader.read_tile_into(0, inside, &mut [0; 11]),
        Err(AlgorithmError::Frame(FrameError::Jpeg(
            JpegError::BufferSize {
                expected: 12,
                got: 11,
                ..
            }
        )))
    ));
}

#[test]
fn jpeg_cache_stays_within_its_bound() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let first = write(
        dir.path(),
        "00.jpg",
        &encode(37, 23, 3, SamplingFactor::F_1_1, None),
    );
    let second = write(
        dir.path(),
        "01.jpg",
        &encode(37, 23, 3, SamplingFactor::F_1_1, None),
    );
    let reservation = |path: &Path| std::fs::metadata(path).expect("size").len() + 3 * 37 * 23 * 3;
    let one_frame = reservation(&first).max(reservation(&second));
    let reader = JpegStack::open_files_with_budget(&[first.clone(), second.clone()], one_frame)
        .expect("opens");
    let before = full(&reader, 0);
    full(&reader, 1);
    // Frame 0 was evicted, so reading it decodes the file again.
    let replacement = encode(37, 23, 3, SamplingFactor::F_1_1, None);
    let changed: Vec<u8> = pixels(37, 23, 3).iter().map(|v| 255 - v).collect();
    let replaced = encode_with(
        37,
        23,
        ColorType::Rgb,
        &changed,
        SamplingFactor::F_1_1,
        None,
    );
    assert_ne!(replacement, replaced);
    std::fs::write(&first, &replaced).expect("replace frame 0");
    let after = full(&reader, 0);
    assert_ne!(before, after);
    assert_eq!(after, widened(&reference(&replaced, 3)));
    // Frame 1 was evicted by the third decode, so it is read from disk again.
    std::fs::remove_file(&second).expect("remove frame 1");
    assert!(
        reader
            .read_tile_into(
                1,
                Rect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1
                },
                &mut [0; 3]
            )
            .is_err()
    );
}

#[test]
fn jpeg_stack_lists_its_resident_frames() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let paths: Vec<PathBuf> = (0..3)
        .map(|i| {
            write(
                dir.path(),
                &format!("{i:02}.jpg"),
                &encode(64, 48, 3, SamplingFactor::F_1_1, None),
            )
        })
        .collect();
    let reservation = std::fs::metadata(&paths[0]).expect("size").len() + 3 * 64 * 48 * 3;
    let reader = JpegStack::open_files_with_budget(&paths, 2 * reservation).expect("opens");
    assert_eq!(reader.resident_frames(), Vec::<usize>::new());
    full(&reader, 0);
    full(&reader, 2);
    full(&reader, 0);
    assert_eq!(reader.resident_frames(), vec![0, 2]);
    // Frame 2 is the least recently read, so frame 1 takes its place.
    full(&reader, 1);
    assert_eq!(reader.resident_frames(), vec![0, 1]);
}

#[test]
fn jpeg_cache_refusal_message_is_in_mb_with_tiff_advice() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let first = write(
        dir.path(),
        "00.jpg",
        &encode(37, 23, 3, SamplingFactor::F_1_1, None),
    );
    let required = std::fs::metadata(&first).expect("size").len() + 3 * 37 * 23 * 3;
    let small = JpegStack::open_files_with_budget(std::slice::from_ref(&first), required - 1)
        .expect("metadata fits without decode");
    let message = tile_error(&small, 0);
    assert_refusal_text(&message, &first, required);
    let tiny = JpegStack::open_files_with_budget(std::slice::from_ref(&first), 1)
        .expect("metadata fits without decode");
    let message = tile_error(&tiny, 0);
    assert_refusal_text(&message, &first, required);
    assert!(message.contains("allows 0 MB"), "{message}");
}

fn assert_refusal_text(message: &str, path: &Path, required: u64) {
    assert!(message.contains(&path.display().to_string()), "{message}");
    let need = format!("needs {} MB", required.div_ceil(1_000_000));
    assert!(message.contains(&need), "{message}");
    assert!(message.contains("memory limit"), "{message}");
    assert!(message.contains("convert the frames to TIFF"), "{message}");
    assert!(!message.contains("bytes"), "{message}");
    assert!(!message.contains(&required.to_string()), "{message}");
}

fn patch_sof(bytes: &mut [u8], marker: Option<u8>, precision: Option<u8>) {
    let mut at = 2;
    while bytes[at] == 0xff {
        if bytes[at + 1] == 0xc0 {
            if let Some(marker) = marker {
                bytes[at + 1] = marker;
            }
            if let Some(precision) = precision {
                bytes[at + 4] = precision;
            }
            return;
        }
        at += 2 + usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
    }
    panic!("no SOF0 segment");
}

#[test]
fn jpeg_refusals_name_the_value_found() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let cmyk = pixels(16, 16, 4);
    let rgb = encode(16, 16, 3, SamplingFactor::F_1_1, None);
    let mut twelve_bit = rgb.clone();
    patch_sof(&mut twelve_bit, None, Some(12));
    let mut lossless = rgb.clone();
    patch_sof(&mut lossless, Some(0xc3), None);
    let whole = encode(64, 64, 3, SamplingFactor::F_1_1, None);
    let truncated_scan = whole[..whole.len() * 3 / 5].to_vec();
    let cases: Vec<(&str, Vec<u8>, Option<&str>)> = vec![
        (
            "cmyk",
            encode_with(16, 16, ColorType::Cmyk, &cmyk, SamplingFactor::F_1_1, None),
            Some("components 4"),
        ),
        (
            "ycck",
            encode_with(16, 16, ColorType::Ycck, &cmyk, SamplingFactor::F_1_1, None),
            Some("components 4"),
        ),
        ("twelve", twelve_bit, Some("sample precision 12")),
        ("lossless", lossless, Some("coding process SOF3")),
        ("text", b"not a jpeg at all".to_vec(), None),
        ("truncated", truncated_scan, None),
    ];
    for (name, bytes, expected) in cases {
        let path = write(dir.path(), &format!("{name}.jpg"), &bytes);
        let message = match JpegStack::open_files_with_budget(std::slice::from_ref(&path), BIG) {
            Err(error) => error.to_string(),
            Ok(reader) => tile_error(&reader, 0),
        };
        assert!(
            message.contains(&path.display().to_string()),
            "{name}: {message}"
        );
        if let Some(expected) = expected {
            assert!(message.contains(expected), "{name}: {message}");
        }
    }
}

/// An EXIF TIFF blob whose IFD0 holds one SHORT entry, `tag` = `value`.
fn exif_blob(big_endian: bool, tag: u16, value: u16) -> Vec<u8> {
    let short = |v: u16| {
        if big_endian {
            v.to_be_bytes()
        } else {
            v.to_le_bytes()
        }
    };
    let long = |v: u32| {
        if big_endian {
            v.to_be_bytes()
        } else {
            v.to_le_bytes()
        }
    };
    let mut blob = Vec::from(if big_endian { *b"MM" } else { *b"II" });
    blob.extend(short(42));
    blob.extend(long(8));
    blob.extend(short(1));
    blob.extend(short(tag));
    blob.extend(short(3));
    blob.extend(long(1));
    blob.extend(short(value));
    blob.extend([0, 0]);
    blob.extend(long(0));
    blob
}

/// Stored pixel `(x, y)` of a `w` x `h` frame lands here when displayed.
fn upright_position(value: u16, x: u32, y: u32, w: u32, h: u32) -> (u32, u32) {
    match value {
        2 => (w - 1 - x, y),
        3 => (w - 1 - x, h - 1 - y),
        4 => (x, h - 1 - y),
        5 => (y, x),
        6 => (h - 1 - y, x),
        7 => (h - 1 - y, w - 1 - x),
        8 => (y, w - 1 - x),
        _ => (x, y),
    }
}

#[test]
fn jpeg_orientation_is_applied() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let (w, h) = (21_u32, 13_u32);
    let plain = encode(w, h, 3, SamplingFactor::F_1_1, None);
    let stored = widened(&reference(&plain, 3));
    // (EXIF payload, orientation the frame must read as)
    let mut cases: Vec<(Option<Vec<u8>>, u16)> = Vec::new();
    for big_endian in [false, true] {
        for value in 1..=8 {
            cases.push((Some(exif_blob(big_endian, 274, value)), value));
        }
        cases.push((Some(exif_blob(big_endian, 274, 0)), 1));
        cases.push((Some(exif_blob(big_endian, 274, 9)), 1));
        cases.push((Some(exif_blob(big_endian, 271, 6)), 1));
    }
    cases.push((None, 1));
    for (index, (exif, value)) in cases.into_iter().enumerate() {
        let bytes = encode(w, h, 3, SamplingFactor::F_1_1, exif.as_deref());
        let path = write(dir.path(), &format!("{index:02}.jpg"), &bytes);
        let set = open_frame_set(&[path], HostBudget::explicit(BIG)).expect("opens");
        let (uw, uh) = if value >= 5 { (h, w) } else { (w, h) };
        assert_eq!(
            set.reader.dimensions(),
            (uw, uh),
            "case {index}, value {value}"
        );
        assert_eq!(
            set.reader.frame(0).orientation,
            value,
            "case {index}, value {value}"
        );
        let mut expected = vec![0_u16; stored.len()];
        for y in 0..h {
            for x in 0..w {
                let (ux, uy) = upright_position(value, x, y, w, h);
                let to = ((uy * uw + ux) * 3) as usize;
                let from = ((y * w + x) * 3) as usize;
                expected[to..to + 3].copy_from_slice(&stored[from..from + 3]);
            }
        }
        assert_eq!(
            full(set.reader.as_ref(), 0),
            expected,
            "case {index}, value {value}"
        );
        for y in (0..uh).step_by(5) {
            for x in (0..uw).step_by(8) {
                let rect = Rect {
                    x,
                    y,
                    width: 8.min(uw - x),
                    height: 5.min(uh - y),
                };
                let mut tile = vec![0; (rect.width * rect.height * 3) as usize];
                set.reader
                    .read_tile_into(0, rect, &mut tile)
                    .expect("tile reads");
                let region: Vec<u16> = (rect.y..rect.y + rect.height)
                    .flat_map(|row| {
                        let start = ((row * uw + rect.x) * 3) as usize;
                        expected[start..start + (rect.width * 3) as usize].to_vec()
                    })
                    .collect();
                assert_eq!(tile, region, "case {index}, value {value}, tile {x},{y}");
            }
        }
        let outside = Rect {
            x: uw - 1,
            y: 0,
            width: 2,
            height: 1,
        };
        assert!(
            matches!(
                set.reader.read_tile_into(0, outside, &mut [0; 6]),
                Err(AlgorithmError::Frame(FrameError::Jpeg(
                    JpegError::OutOfBounds { .. }
                )))
            ),
            "case {index}, value {value}: outside the upright frame"
        );
        let inside = Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        };
        assert!(
            matches!(
                set.reader.read_tile_into(0, inside, &mut [0; 11]),
                Err(AlgorithmError::Frame(FrameError::Jpeg(
                    JpegError::BufferSize {
                        expected: 12,
                        got: 11,
                        ..
                    }
                )))
            ),
            "case {index}, value {value}: wrong output length"
        );
    }
}

#[test]
fn read_scratch_bytes_is_the_same_for_oriented_and_upright() {
    let dir = tempfile::tempdir().expect("temporary directory");
    for value in 1..=8 {
        let bytes = encode(
            21,
            13,
            3,
            SamplingFactor::F_1_1,
            Some(&exif_blob(false, 274, value)),
        );
        let path = write(dir.path(), &format!("{value}.jpg"), &bytes);
        let set = open_frame_set(&[path], HostBudget::explicit(BIG)).expect("opens");
        for (width, height) in [(1, 1), (8, 5), (5, 8), (21, 13)] {
            assert_eq!(
                set.reader.read_scratch_bytes(width, height),
                0,
                "value {value}, tile {width}x{height}"
            );
        }
    }
}

/// A JPEG at `dir/name` whose Exif payload is `blob`; `None` writes no APP1.
fn jpeg_with_exif(dir: &Path, name: &str, blob: Option<&[u8]>) -> PathBuf {
    let bytes = encode(8, 4, 3, SamplingFactor::F_1_1, blob);
    write(dir, name, &bytes)
}

/// A JPEG at `dir/name` whose Exif payload is the bytes of `tiff`.
fn jpeg_carrying(dir: &Path, name: &str, tiff: &Path) -> PathBuf {
    let blob = std::fs::read(tiff).expect("tiff bytes");
    jpeg_with_exif(dir, name, Some(&blob))
}

fn rich_metadata(order: ByteOrder) -> FrameMetadata {
    let shorts = |v: u16| shorts_bo(order, &[v]);
    let rational = |n, d| rational_bo(order, n, d);
    FrameMetadata {
        byte_order: ByteOrderSpec(order),
        ifd0: vec![
            (271, 2, ascii_entry("TestCam Manufacturing")),
            (272, 2, ascii_entry("Model One")),
            (274, 3, shorts(6)),
            (315, 2, ascii_entry("A. Photographer")),
            (33432, 2, ascii_entry("(c) Someone")),
        ],
        exif: vec![
            (33434, 5, rational(1, 250)),
            (33437, 5, rational(28, 10)),
            (34855, 3, shorts(400)),
            (36867, 2, ascii_entry("2024:03:17 08:00:00")),
            (42036, 2, ascii_entry("Lens 50mm")),
        ],
        gps: vec![(1, 2, ascii_entry("N"))],
        ..FrameMetadata::default()
    }
}

#[test]
fn jpeg_capture_time() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let ifd0 = dir.path().join("ifd0.tif");
    write_frame_with_capture_time(&ifd0, 8, 4, Some("2026:08:29 18:42:41")).expect("tiff");
    let sub_ifd = dir.path().join("sub.tif");
    write_frame_with_exif_capture_time(&sub_ifd, 8, 4, "2026:08:29 18:42:42").expect("tiff");
    let big_endian = dir.path().join("mm.tif");
    let mut meta = FrameMetadata {
        byte_order: ByteOrderSpec(ByteOrder::Big),
        ..FrameMetadata::default()
    };
    meta.ifd0
        .push((36867, 2, ascii_entry("2026:08:29 18:42:43")));
    write_frame_with_metadata(&big_endian, 8, 4, &meta).expect("tiff");
    for (index, tiff) in [ifd0, sub_ifd, big_endian].iter().enumerate() {
        let jpeg = jpeg_carrying(dir.path(), &format!("{index}.jpg"), tiff);
        let time = capture_time(&jpeg);
        assert!(time.is_some(), "case {index}: JPEG is timed");
        assert_eq!(time, capture_time(tiff), "case {index}");
    }
}

#[test]
fn jpeg_frames_group_by_capture_time() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let scratch = tempfile::tempdir().expect("temporary directory");
    let frames = [
        ("a.jpg", "2026:08:29 10:00:00", ByteOrder::Little),
        ("b.jpg", "2026:08:29 10:00:05", ByteOrder::Big),
        ("c.jpg", "2026:08:29 11:00:00", ByteOrder::Little),
        ("d.jpg", "2026:08:29 11:00:05", ByteOrder::Little),
    ];
    for (name, when, order) in frames {
        let tiff = scratch.path().join("t.tif");
        let mut meta = FrameMetadata {
            byte_order: ByteOrderSpec(order),
            ..FrameMetadata::default()
        };
        meta.ifd0.push((36867, 2, ascii_entry(when)));
        write_frame_with_metadata(&tiff, 8, 4, &meta).expect("tiff");
        jpeg_carrying(dir.path(), name, &tiff);
    }
    let proposal = propose(dir.path()).expect("JPEG frames propose");
    assert!(proposal.time_signal_available);
    let grouped: Vec<Vec<String>> = proposal
        .groups
        .iter()
        .map(|group| {
            group
                .frames
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        })
        .collect();
    assert_eq!(grouped, [["a.jpg", "b.jpg"], ["c.jpg", "d.jpg"]]);
    assert!(
        proposal
            .groups
            .iter()
            .all(|g| g.signal == GroupSignal::CaptureTime)
    );
}

#[test]
fn jpeg_without_exif_is_untimed_and_unwarned() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let bare = jpeg_with_exif(dir.path(), "bare.jpg", None);
    let mut foreign = Vec::new();
    {
        let mut encoder = Encoder::new(&mut foreign, 90);
        encoder
            .add_app_segment(1, b"http://ns.adobe.com/xap/1.0/\0<x/>".to_vec())
            .expect("APP1 fits");
        encoder
            .encode(&pixels(8, 4, 3), 8, 4, ColorType::Rgb)
            .expect("frame encodes");
    }
    let foreign = write(dir.path(), "foreign.jpg", &foreign);
    for path in [&bare, &foreign] {
        assert_eq!(capture_time(path), None, "{}", path.display());
        assert_eq!(read_source_metadata(path), SourceMetadata::default());
    }
    let proposal = propose(dir.path()).expect("untimed JPEG frames propose");
    assert!(!proposal.time_signal_available);
}

#[test]
fn jpeg_damaged_exif_is_untimed_and_warned() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let scratch = tempfile::tempdir().expect("temporary directory");
    let read = |name: &str| std::fs::read(scratch.path().join(name)).expect("tiff bytes");

    write_frame_with_capture_time(
        &scratch.path().join("dated.tif"),
        8,
        4,
        Some("2026:08:29 18:42:41"),
    )
    .expect("tiff");
    let cut_in_ifd0 = read("dated.tif")[..24].to_vec();

    write_frame_with_junk_exif_pointer(&scratch.path().join("junk.tif"), 8, 4).expect("tiff");
    let junk_pointer = read("junk.tif");

    let mut meta = FrameMetadata::default();
    meta.ifd0.push((271, 2, ascii_entry(&"M".repeat(40))));
    write_frame_with_metadata(&scratch.path().join("long.tif"), 8, 4, &meta).expect("tiff");
    let long = read("long.tif");
    let ifd0_offset = u32::from_le_bytes(long[4..8].try_into().unwrap()) as usize;
    let entries = 11 + 1;
    let value_past_end = long[..ifd0_offset + 2 + 12 * entries + 4].to_vec();

    let no_mark = b"XX\x2a\0\x08\0\0\0\0\0\0\0\0\0".to_vec();

    for (index, blob) in [cut_in_ifd0, junk_pointer, value_past_end, no_mark]
        .iter()
        .enumerate()
    {
        let jpeg = jpeg_with_exif(dir.path(), &format!("{index}.jpg"), Some(blob));
        assert_eq!(capture_time(&jpeg), None, "case {index}");
        let metadata = read_source_metadata(&jpeg);
        let shown = jpeg.display().to_string();
        assert!(
            metadata.warnings.iter().any(|w| w.contains(&shown)),
            "case {index}: warnings {:?}",
            metadata.warnings
        );
    }
    propose(dir.path()).expect("damaged EXIF never fails grouping");

    let bad_date = dir.path().join("bad-date");
    std::fs::create_dir(&bad_date).unwrap();
    let tiff = scratch.path().join("bad.tif");
    write_frame_with_capture_time(&tiff, 8, 4, Some("not-a-date")).expect("tiff");
    let jpeg = jpeg_carrying(&bad_date, "bad.jpg", &tiff);
    assert_eq!(capture_time(&jpeg), None);
    let metadata = read_source_metadata(&jpeg);
    assert!(metadata.warnings.is_empty(), "{:?}", metadata.warnings);
    assert!(metadata.exif.iter().any(|e| e.tag == 36867));
}

#[test]
fn jpeg_source_metadata_matches_tiff_reader() {
    let dir = tempfile::tempdir().expect("temporary directory");
    for (name, order) in [("ii", ByteOrder::Little), ("mm", ByteOrder::Big)] {
        let tiff = dir.path().join(format!("{name}.tif"));
        write_frame_with_metadata(&tiff, 8, 4, &rich_metadata(order)).expect("tiff");
        let jpeg = jpeg_carrying(dir.path(), &format!("{name}.jpg"), &tiff);
        let from_tiff = read_source_metadata(&tiff);
        let from_jpeg = read_source_metadata(&jpeg);
        assert!(
            !from_tiff.ifd0.is_empty() && !from_tiff.exif.is_empty() && !from_tiff.gps.is_empty()
        );
        assert_eq!(from_jpeg.ifd0, from_tiff.ifd0, "{name}");
        assert_eq!(from_jpeg.exif, from_tiff.exif, "{name}");
        assert_eq!(from_jpeg.gps, from_tiff.gps, "{name}");
        assert_eq!(from_jpeg.kind, SourceKind::Tiff);
        assert!(from_jpeg.icc.is_none() && from_jpeg.xmp.is_none() && from_jpeg.iptc.is_none());
        assert!(from_jpeg.warnings.is_empty(), "{:?}", from_jpeg.warnings);
    }
}

/// `count` distinct `width` x `height` frames of `components` samples under
/// `dir`, and the largest decode reservation among them: the file, the 8-bit
/// samples and the widened frame.
fn jpeg_frames(
    dir: &Path,
    count: usize,
    (width, height): (u32, u32),
    components: usize,
) -> (Vec<PathBuf>, u64) {
    let color = if components == 1 {
        ColorType::Luma
    } else {
        ColorType::Rgb
    };
    let base = pixels(width, height, components);
    let mut required = 0;
    let paths = (0..count)
        .map(|index| {
            let data: Vec<u8> = base
                .iter()
                .map(|&v| v.wrapping_add(index as u8 * 23))
                .collect();
            let bytes = encode_with(width, height, color, &data, SamplingFactor::F_1_1, None);
            let samples = u64::from(width) * u64::from(height) * components as u64;
            required = u64::max(required, 3 * samples + bytes.len() as u64);
            write(dir, &format!("{index:02}.jpg"), &bytes)
        })
        .collect();
    (paths, required)
}

struct NoopObserver;
impl StageObserver for NoopObserver {}

fn completed(request: &FuseRequest) -> focusforge_core::pipeline::FuseReport {
    let outcome = focusforge_core::pipeline::run(request, &NoopObserver, JobControl::new(), None)
        .expect("the JPEG run completes");
    let FuseOutcome::Completed(report) = outcome else {
        panic!("expected a completed run");
    };
    *report
}

/// A budget that holds one decode reservation and half the decoded frames, so
/// the run keeps its frames in scratch files.
fn scratch_file_budget(required: u64, frames: &[PathBuf]) -> u64 {
    let set = open_frame_set(frames, HostBudget::explicit(BIG)).expect("JPEG set opens");
    required + set.reader.develop_scratch_bytes().expect("store size") / 2
}

#[test]
fn a_jpeg_run_decodes_each_frame_once_when_the_cache_does_not_fit() {
    // Each frame's reservation is about 1.1 MB, so the quarter-budget cache
    // holds two frames.
    for (components, size) in [(1, (700, 500)), (3, (400, 300))] {
        for count in [2, 6] {
            let root = target_tmp();
            let (frames, required) = jpeg_frames(root.path(), count, size, components);
            let budget = 9 * required;
            let request = fuse_request(frames, root.path(), None, Some(budget));
            let report = completed(&request);
            assert_eq!(
                report.develop_counts,
                Some(vec![1; count]),
                "{components} components, {count} frames"
            );
        }
    }
}

/// [`jpeg_frames`] with frame `k` flat but for a fine checker in the `k`-th
/// vertical band, so each frame is the sharpest in its band.
fn banded_jpeg_frames(
    dir: &Path,
    count: usize,
    (width, height): (u32, u32),
    components: usize,
) -> (Vec<PathBuf>, u64) {
    let color = if components == 1 {
        ColorType::Luma
    } else {
        ColorType::Rgb
    };
    let band = width.div_ceil(count as u32);
    let mut required = 0;
    let paths = (0..count as u32)
        .map(|index| {
            let data: Vec<u8> = (0..width * height)
                .flat_map(|pixel| {
                    let (x, y) = (pixel % width, pixel / width);
                    let sharp = x / band == index && (x / 2 + y / 2) % 2 == 0;
                    std::iter::repeat_n(if sharp { 30 } else { 140 }, components)
                })
                .collect();
            let bytes = encode_with(width, height, color, &data, SamplingFactor::F_1_1, None);
            let samples = u64::from(width) * u64::from(height) * components as u64;
            required = u64::max(required, 3 * samples + bytes.len() as u64);
            write(dir, &format!("{index:02}.jpg"), &bytes)
        })
        .collect();
    (paths, required)
}

#[test]
fn a_count_decodes_each_jpeg_frame_once_when_the_cache_does_not_fit() {
    let count = |reader: &dyn FrameReader| {
        count_sharp_areas(
            reader,
            reader.len(),
            reader.dimensions(),
            reader.frame(0).samples_per_pixel,
            &ParamValues::new(),
            128,
            &NoControl,
        )
        .expect("the count completes")
    };
    for (components, size) in [(1, (700, 500)), (3, (400, 300))] {
        let root = target_tmp();
        let (frames, required) = banded_jpeg_frames(root.path(), 6, size, components);
        let budget = HostBudget::explicit(9 * required);
        let want = count(
            open_frame_set(&frames, HostBudget::explicit(BIG))
                .expect("JPEG set opens")
                .reader
                .as_ref(),
        );
        assert!(want.counts.iter().any(|&n| n > 0), "{want:?}");

        let swept = open_frame_set(&frames, budget).expect("JPEG set opens");
        assert_eq!(
            count(swept.reader.as_ref()),
            want,
            "{components} components"
        );
        let decodes = swept.reader.develop_counts().expect("JPEG counts decodes");
        assert!(decodes.iter().any(|&n| n > 1), "{decodes:?}");

        let set = open_frame_set(&frames, budget).expect("JPEG set opens");
        let reader = set.reader.as_ref();
        develop_for_count(
            reader,
            &root.path().join("scratch"),
            budget,
            None,
            &NoControl,
        )
        .expect("the pass decodes every frame");
        assert_eq!(count(reader), want, "{components} components");
        assert_eq!(
            reader.develop_counts(),
            Some(vec![1; 6]),
            "{components} components"
        );
    }
}

#[test]
fn jpeg_store_tiles_match_whole_frame() {
    let root = target_tmp();
    let (w, h) = (150_u32, 97_u32);
    for components in [1, 3] {
        let color = if components == 1 {
            ColorType::Luma
        } else {
            ColorType::Rgb
        };
        for value in 1..=8 {
            let exif = exif_blob(false, 274, value);
            let bytes = encode_with(
                w,
                h,
                color,
                &pixels(w, h, components),
                SamplingFactor::F_1_1,
                Some(&exif),
            );
            let path = write(root.path(), &format!("{components}-{value}.jpg"), &bytes);
            let paths = std::slice::from_ref(&path);
            let whole = full(
                &JpegStack::open_files_with_budget(paths, BIG).expect("opens"),
                0,
            );
            let (uw, uh) = if value >= 5 { (h, w) } else { (w, h) };
            for store in [DevelopStore::Memory, DevelopStore::ScratchFile] {
                let reader = JpegStack::open_files_with_budget(paths, BIG).expect("opens");
                reader
                    .develop_once(
                        &root.path().join("scratch"),
                        store,
                        HostBudget::explicit(BIG),
                        2,
                        &|| false,
                        &AtomicUsize::new(0),
                    )
                    .expect("the frame decodes into the store");
                let mut rects = Vec::new();
                for x in [0, 37, 64, uw - 17] {
                    for y in [0, 30, 64, uh - 9] {
                        rects.push(Rect {
                            x,
                            y,
                            width: 53.min(uw - x),
                            height: 40.min(uh - y),
                        });
                    }
                }
                for rect in rects {
                    let mut tile = vec![0; (rect.width * rect.height) as usize * components];
                    reader
                        .read_tile_into(0, rect, &mut tile)
                        .expect("tile reads");
                    let line = rect.width as usize * components;
                    let expected: Vec<u16> = (rect.y..rect.y + rect.height)
                        .flat_map(|row| {
                            let start = (row * uw + rect.x) as usize * components;
                            whole[start..start + line].to_vec()
                        })
                        .collect();
                    assert_eq!(
                        tile, expected,
                        "{components} components, orientation {value}, {store:?}, {rect:?}"
                    );
                }
                assert_eq!(reader.develop_counts(), Some(vec![1]), "decoded once");
            }
        }
    }
}

fn volume(free: u64) -> std::io::Result<VolumeSpace> {
    Ok(VolumeSpace {
        volume: "scratch".into(),
        free,
    })
}

#[test]
fn jpeg_store_refuses_when_the_disk_is_short() {
    let root = target_tmp();
    let (frames, required) = jpeg_frames(root.path(), 4, (400, 300), 3);
    let budget = scratch_file_budget(required, &frames);
    let store = 4 * 400 * 300 * 3;
    let mut request = fuse_request(frames, root.path(), None, Some(budget));
    request.free_space = Some(Arc::new(|_: &Path| volume(0)));
    let Err(PipelineError::DiskSpace(shortfalls)) =
        focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
    else {
        panic!("a run whose store does not fit must be refused");
    };
    let needed = shortfalls[0].needed;
    assert!(needed > store, "the store is counted: {shortfalls:?}");

    request.free_space = Some(Arc::new(move |_: &Path| volume(needed - 1)));
    let Err(error) =
        focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
    else {
        panic!("one byte short must be refused");
    };
    let PipelineError::DiskSpace(shortfalls) = &error else {
        panic!("expected the free-space refusal, got {error}");
    };
    assert_eq!(
        shortfalls
            .iter()
            .map(|short| (short.needed, short.free))
            .collect::<Vec<_>>(),
        [(needed, needed - 1)]
    );
    let text = error.to_string();
    for part in [
        shortfalls[0].path.display().to_string(),
        format!("{} bytes", needed - 1),
        format!("needs {needed} bytes"),
    ] {
        assert!(text.contains(&part), "{part:?} in {text}");
    }
    assert_scratch_empty(&request.scratch_root);

    request.free_space = Some(Arc::new(move |_: &Path| volume(needed)));
    let report = completed(&request);
    assert_eq!(report.developed_store, Some(DevelopStore::ScratchFile));
}

#[test]
fn jpeg_develop_failure_leaves_no_scratch() {
    let root = target_tmp();
    let (mut frames, required) = jpeg_frames(root.path(), 3, (400, 300), 3);
    let bytes = std::fs::read(&frames[1]).expect("frame bytes");
    let truncated = write(root.path(), "truncated.jpg", &bytes[..bytes.len() / 2]);
    frames[1] = truncated.clone();
    let budget = scratch_file_budget(required, &frames);
    let request = fuse_request(frames, root.path(), None, Some(budget));
    let observer = LastStage::default();
    let Err(error) = focusforge_core::pipeline::run(&request, &observer, JobControl::new(), None)
    else {
        panic!("a truncated frame must end the run");
    };
    assert_eq!(
        *observer.0.lock().expect("no panic while recording"),
        Some("develop"),
        "the run must fail in the decode pass: {error}"
    );
    assert!(
        error.to_string().contains(&truncated.display().to_string()),
        "{error}"
    );
    assert_scratch_empty(&request.scratch_root);
}

#[test]
fn jpeg_cancel_during_the_pass_leaves_no_scratch() {
    let root = target_tmp();
    let (frames, required) = jpeg_frames(root.path(), 4, (400, 300), 3);
    let budget = scratch_file_budget(required, &frames);
    let request = fuse_request(frames, root.path(), None, Some(budget));

    let control = JobControl::new();
    control.cancel();
    let outcome = focusforge_core::pipeline::run(&request, &NoopObserver, control, None)
        .expect("a pre-cancelled run is not an error");
    assert!(matches!(outcome, FuseOutcome::Cancelled { .. }));
    assert_scratch_empty(&request.scratch_root);

    let control = JobControl::new();
    let observer = CancelOnDevelop(Arc::clone(&control));
    let outcome = focusforge_core::pipeline::run(&request, &observer, control, None)
        .expect("a cancelled run is not an error");
    assert!(matches!(outcome, FuseOutcome::Cancelled { .. }));
    assert_scratch_empty(&request.scratch_root);
}

#[test]
fn jpeg_run_leaves_no_scratch_on_success() {
    let root = target_tmp();
    let (frames, required) = jpeg_frames(root.path(), 4, (400, 300), 3);
    for (budget, store) in [
        (1 << 30, DevelopStore::Memory),
        (
            scratch_file_budget(required, &frames),
            DevelopStore::ScratchFile,
        ),
    ] {
        let request = fuse_request(frames.clone(), root.path(), None, Some(budget));
        let report = completed(&request);
        assert_eq!(report.developed_store, Some(store));
        let stored = stored_frame_files(&request.scratch_root);
        assert!(stored.is_empty(), "{store:?} left {stored:?}");
    }
}

/// Every `.u8` file under `root`, at any depth.
fn stored_frame_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "u8") {
                found.push(path);
            }
        }
    }
    found
}

#[test]
fn jpeg_pass_reservations_stay_within_the_budget() {
    use std::sync::atomic::Ordering;

    let root = target_tmp();
    let (frames, required) = jpeg_frames(root.path(), 4, (400, 300), 3);
    let developed = AtomicUsize::new(0);
    let pass = |budget: u64| {
        let stack = JpegStack::open_files_with_budget(&frames, BIG).expect("opens");
        developed.store(0, Ordering::SeqCst);
        let result = stack.develop_once(
            &root.path().join("scratch"),
            DevelopStore::ScratchFile,
            HostBudget::explicit(budget),
            8,
            &|| false,
            &developed,
        );
        (stack, result)
    };
    for k in 1..=3 {
        let (stack, result) = pass(k * required);
        assert_eq!(result.expect("the reservations fit"), k as usize, "{k}");
        assert_eq!(stack.develop_counts(), Some(vec![1; 4]), "{k}");
        assert_eq!(developed.load(Ordering::SeqCst), 4, "{k}");
    }
    let (stack, result) = pass(required - 1);
    let error = result.expect_err("a budget below one reservation refuses");
    assert!(
        matches!(
            &error,
            AlgorithmError::Frame(FrameError::Jpeg(JpegError::CacheTooSmall { required: r, .. }))
                if *r == required
        ),
        "{error}"
    );
    assert!(error.to_string().contains("MB"), "{error}");
    assert_eq!(stack.develop_counts(), Some(vec![0; 4]));
    assert_eq!(developed.load(Ordering::SeqCst), 0);

    let budget = 1 << 30;
    let request = fuse_request(frames.clone(), root.path(), None, Some(budget));
    let report = completed(&request);
    let stored = open_frame_set(&frames, HostBudget::explicit(BIG))
        .expect("JPEG set opens")
        .reader
        .develop_scratch_bytes()
        .expect("store size");
    assert_eq!(stored, 4 * 400 * 300 * 3);
    assert_eq!(report.developed_store, Some(DevelopStore::Memory));
    assert_eq!(report.max_bytes_in_flight, budget - stored);
}
