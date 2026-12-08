// SPDX-License-Identifier: GPL-3.0-only

//! `info` and `stack` over a directory of JPEG frames encoded in memory.

use crate::common;
use std::path::{Path, PathBuf};

use focusforge_core::io::test_frames::{
    FrameMetadata, ascii_entry, rational_bo, shorts_bo, write_frame_with_metadata,
};
use focusforge_core::io::{ByteOrder, Rect, TiffSpec, TiffStack, TiffWriter, read_source_metadata};
use jpeg_encoder::{ColorType, Encoder};

const WIDTH: u16 = 40;
const HEIGHT: u16 = 24;

fn write_frames(dir: &Path, count: usize) -> Vec<PathBuf> {
    std::fs::create_dir_all(dir).expect("frame directory");
    (0..count)
        .map(|index| {
            let data: Vec<u8> = (0..usize::from(WIDTH) * usize::from(HEIGHT) * 3)
                .map(|i| ((i / 3 * 7 + i % 3 * 60 + index * 5) % 251) as u8)
                .collect();
            let mut bytes = Vec::new();
            Encoder::new(&mut bytes, 90)
                .encode(&data, WIDTH, HEIGHT, ColorType::Rgb)
                .expect("frame encodes");
            let path = dir.join(format!("{index:02}.jpg"));
            std::fs::write(&path, bytes).expect("frame file");
            path
        })
        .collect()
}

fn run(cwd: &Path, args: &[&str]) -> std::process::Output {
    common::cli_bin("jpeg_input")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run CLI")
}

fn stdout(output: &std::process::Output) -> String {
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn info_reports_jpeg_frames() {
    let cwd = common::tmp_dir("jpeg_input_info");
    let input = cwd.join("input");
    let frames = write_frames(&input, 3);

    let directory = stdout(&run(
        &cwd,
        &["info", input.to_str().expect("UTF-8"), "--json"],
    ));
    let report: serde_json::Value = serde_json::from_str(&directory).expect("JSON report");
    assert_eq!(report["frame_count"], 3);
    assert_eq!(report["unreadable_count"], 0);
    assert!(
        report["uniform_layout"].as_bool().expect("flag"),
        "{report}"
    );
    for file in report["files"].as_array().expect("files") {
        assert_eq!(file["width"], WIDTH);
        assert_eq!(file["height"], HEIGHT);
        assert_eq!(file["bits_per_sample"], serde_json::json!([8, 8, 8]));
        assert_eq!(file["samples_per_pixel"], 3);
        assert_eq!(file["reader"], "JpegStack");
    }

    let single = stdout(&run(&cwd, &["info", frames[0].to_str().expect("UTF-8")]));
    assert!(single.contains("40x24 3ch 8-bit"), "{single}");
    assert!(single.contains("reader: JpegStack"), "{single}");

    let text = stdout(&run(&cwd, &["info", input.to_str().expect("UTF-8")]));
    assert!(text.contains("3 frames (0 TIFF, 3 JPEG)"), "{text}");
}

#[test]
fn stack_writes_a_sixteen_bit_composite_of_the_frame_geometry() {
    let cwd = common::tmp_dir("jpeg_input_stack");
    let input = cwd.join("input");
    let output = cwd.join("output");
    write_frames(&input, 3);
    std::fs::create_dir(&output).expect("output directory");

    let mut args = vec![
        "stack",
        input.to_str().expect("UTF-8"),
        "-o",
        output.to_str().expect("UTF-8"),
        "--algorithm",
        "laplacian",
        "--no-align",
        "--no-crop",
    ];
    if cfg!(feature = "gpu") {
        args.push("--cpu");
    }
    stdout(&run(&cwd, &args));
    let project = output.join("input.ffp");
    assert!(project.is_file());

    let composite = output.join("composite.tif");
    stdout(&run(
        &cwd,
        &[
            "export",
            project.to_str().expect("UTF-8"),
            "-o",
            composite.to_str().expect("UTF-8"),
        ],
    ));
    let stack = TiffStack::open_files(&[composite]).expect("exported composite");
    assert_eq!(stack.dimensions(), (u32::from(WIDTH), u32::from(HEIGHT)));
    assert_eq!(stack.header(0).bits_per_sample.as_ref(), &[16, 16, 16]);
}

#[test]
fn a_jpeg_stack_announces_its_decode_pass_without_naming_raw() {
    let cwd = common::tmp_dir("jpeg_input_develop_label");
    let input = cwd.join("input");
    let output = cwd.join("output");
    write_frames(&input, 3);
    std::fs::create_dir(&output).expect("output directory");

    let mut args = vec![
        "stack",
        input.to_str().expect("UTF-8"),
        "-o",
        output.to_str().expect("UTF-8"),
        "--algorithm",
        "weighted-average",
        "--no-align",
        "--no-crop",
    ];
    if cfg!(feature = "gpu") {
        args.push("--cpu");
    }
    let stacked = run(&cwd, &args);
    stdout(&stacked);
    let stderr = String::from_utf8_lossy(&stacked.stderr);
    assert!(stderr.contains("develop 3 frames"), "{stderr}");
    assert!(!stderr.contains("RAW"), "{stderr}");
}

/// Frames whose Exif payload is a TIFF carrying orientation 6 and the tags
/// the export must pass through.
fn write_frames_with_exif(dir: &Path, count: usize) {
    let metadata = FrameMetadata {
        ifd0: vec![
            (271, 2, ascii_entry("TestCam")),
            (272, 2, ascii_entry("Model One")),
            (274, 3, shorts_bo(ByteOrder::Little, &[6])),
        ],
        exif: vec![
            (33434, 5, rational_bo(ByteOrder::Little, 1, 250)),
            (36867, 2, ascii_entry("2024:03:17 08:00:00")),
        ],
        ..FrameMetadata::default()
    };
    let tiff = dir.join("exif-source.tif");
    std::fs::create_dir_all(dir).expect("frame directory");
    write_frame_with_metadata(&tiff, 8, 4, &metadata).expect("EXIF source");
    let blob = std::fs::read(&tiff).expect("EXIF bytes");
    std::fs::remove_file(&tiff).expect("EXIF source removed");
    for index in 0..count {
        let data: Vec<u8> = (0..usize::from(WIDTH) * usize::from(HEIGHT) * 3)
            .map(|i| ((i / 3 * 7 + i % 3 * 60 + index * 5) % 251) as u8)
            .collect();
        let mut bytes = Vec::new();
        let mut encoder = Encoder::new(&mut bytes, 90);
        encoder.add_exif_metadata(&blob).expect("EXIF segment fits");
        encoder
            .encode(&data, WIDTH, HEIGHT, ColorType::Rgb)
            .expect("frame encodes");
        std::fs::write(dir.join(format!("{index:02}.jpg")), bytes).expect("frame file");
    }
}

#[test]
fn export_carries_the_jpeg_source_exif() {
    let cwd = common::tmp_dir("jpeg_input_exif");
    let input = cwd.join("input");
    let output = cwd.join("output");
    write_frames_with_exif(&input, 3);
    std::fs::create_dir(&output).expect("output directory");

    let mut args = vec![
        "stack",
        input.to_str().expect("UTF-8"),
        "-o",
        output.to_str().expect("UTF-8"),
        "--algorithm",
        "laplacian",
        "--no-align",
        "--no-crop",
    ];
    if cfg!(feature = "gpu") {
        args.push("--cpu");
    }
    stdout(&run(&cwd, &args));
    let project = output.join("input.ffp");

    let tif = output.join("out.tif");
    let jpg = output.join("out.jpg");
    for (path, extra) in [(&tif, None), (&jpg, Some(["--format", "jpeg"]))] {
        let mut args = vec![
            "export",
            project.to_str().expect("UTF-8"),
            "-o",
            path.to_str().expect("UTF-8"),
        ];
        args.extend(extra.into_iter().flatten());
        stdout(&run(&cwd, &args));

        let metadata = read_source_metadata(path);
        let name = path.display();
        assert!(
            metadata.warnings.is_empty(),
            "{name}: {:?}",
            metadata.warnings
        );
        let ifd0 = |tag: u16| {
            metadata
                .ifd0
                .iter()
                .find(|e| e.tag == tag)
                .map(|e| &e.value)
        };
        let exif = |tag: u16| {
            metadata
                .exif
                .iter()
                .find(|e| e.tag == tag)
                .map(|e| &e.value)
        };
        assert_eq!(
            ifd0(271).map(Vec::as_slice),
            Some(&b"TestCam\0"[..]),
            "{name}"
        );
        assert_eq!(
            ifd0(272).map(Vec::as_slice),
            Some(&b"Model One\0"[..]),
            "{name}"
        );
        assert_eq!(
            ifd0(274).map(Vec::as_slice),
            Some(&1u16.to_le_bytes()[..]),
            "{name}"
        );
        let software = ifd0(305).expect("Software");
        assert!(software.starts_with(b"FocusForge"), "{name}");
        assert_eq!(
            exif(36867).map(Vec::as_slice),
            Some(&b"2024:03:17 08:00:00\0"[..]),
            "{name}"
        );
        assert!(exif(33434).is_some(), "{name}: ExposureTime");
    }
    let stack = TiffStack::open_files(&[tif]).expect("exported composite");
    assert_eq!(stack.dimensions(), (u32::from(HEIGHT), u32::from(WIDTH)));
}

#[test]
fn jpeg_stack_output_is_identical_in_ram_and_on_disk() {
    use zune_jpeg::JpegDecoder;
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    const W: u16 = 400;
    const H: u16 = 300;
    const FRAMES: usize = 4;
    let cwd = common::tmp_dir("jpeg_input_ram_and_disk");
    let jpegs = cwd.join("jpeg");
    let tiffs = cwd.join("tiff");
    std::fs::create_dir(&jpegs).expect("JPEG directory");
    std::fs::create_dir(&tiffs).expect("TIFF directory");

    // Frame `index` is textured in its own band of columns and smooth
    // elsewhere, so the Z-Map picks a different frame per band.
    let mut required = 0u64;
    for index in 0..FRAMES {
        let band = usize::from(W) / FRAMES;
        let mut data = Vec::with_capacity(usize::from(W) * usize::from(H) * 3);
        for y in 0..usize::from(H) {
            for x in 0..usize::from(W) {
                for channel in 0..3 {
                    let value = if x / band == index {
                        if (x / 2 + y / 2 + channel) % 2 == 0 {
                            40
                        } else {
                            215
                        }
                    } else {
                        (x + y + channel * 30 + index * 17) / 4 % 200 + 20
                    };
                    data.push(value as u8);
                }
            }
        }
        let mut bytes = Vec::new();
        Encoder::new(&mut bytes, 90)
            .encode(&data, W, H, ColorType::Rgb)
            .expect("frame encodes");
        std::fs::write(jpegs.join(format!("{index:02}.jpg")), &bytes).expect("frame file");
        required = required.max(u64::from(W) * u64::from(H) * 3 * 3 + bytes.len() as u64);

        let mut decoder = JpegDecoder::new_with_options(
            ZCursor::new(&bytes),
            DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB),
        );
        let widened: Vec<u16> = decoder
            .decode()
            .expect("frame decodes")
            .into_iter()
            .map(|code| u16::from(code) * 257)
            .collect();
        let (width, height) = (u32::from(W), u32::from(H));
        let mut writer = TiffWriter::create(
            &tiffs.join(format!("{index:02}.tif")),
            TiffSpec {
                width,
                height,
                samples_per_pixel: 3,
                description: None,
            },
        )
        .expect("reference frame writer");
        writer
            .write_tile(Rect::new(0, 0, width, height), &widened)
            .expect("reference frame tile");
        writer.finish().expect("reference frame finishes");
    }

    let stored = (FRAMES as u64) * u64::from(W) * u64::from(H) * 3;
    let roomy = (1u64 << 30).to_string();
    // One decode reservation fits, the decoded frames beside it do not.
    let tight = (required + stored - 1).to_string();
    let stack = |name: &str, input: &Path, ceiling: &str| {
        let output = cwd.join(name);
        std::fs::create_dir(&output).expect("output directory");
        let args = common::push_no_gpu(vec![
            "stack",
            input.to_str().expect("UTF-8"),
            "-o",
            output.to_str().expect("UTF-8"),
            "--json",
            "--no-align",
            "--no-crop",
            "--algorithm",
            "laplacian",
            "--tile-size",
            "160",
            "--set",
            "levels=3",
            "--max-host-memory",
            ceiling,
        ]);
        let report: serde_json::Value =
            serde_json::from_str(&stdout(&run(&cwd, &args))).expect("JSON report");
        let (composite, zmap) = common::export_both(&cwd, &common::only_project(&output));
        (
            report,
            common::read_whole(&composite),
            common::read_whole(&zmap),
        )
    };

    let (_, tiff_composite, tiff_zmap) = stack("tiff-out", &tiffs, &roomy);
    let mut picked = tiff_zmap.0.clone();
    picked.sort_unstable();
    picked.dedup();
    assert!(picked.len() > 1, "the Z-Map picks more than one frame");
    let ones = serde_json::json!([1u64; FRAMES].as_slice());
    for (name, ceiling, store) in [("ram", &roomy, "memory"), ("disk", &tight, "scratch_file")] {
        let (report, composite, zmap) = stack(name, &jpegs, ceiling);
        assert_eq!(report["developed_store"], store, "{name}: {report}");
        assert_eq!(report["develop_counts"], ones, "{name}: {report}");
        assert!(composite == tiff_composite, "{name}: composite differs");
        assert!(zmap == tiff_zmap, "{name}: Z-Map differs");
    }
}
