// SPDX-License-Identifier: GPL-3.0-only

use crate::common;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use focusforge_core::algorithm::{
    AlgorithmError, AlignAlgorithm, AlignContext, AlignOutcome, AlignStatus, ReadBuf, ReadReq,
    StackAlgorithm, TileCtx, TileOutput, TileReader, derived_read,
};
use focusforge_core::align::{FailurePolicy, Transform, WarpingReader, align_stack};
use focusforge_core::defect_mask::DefectMask;
use focusforge_core::defect_repair::RepairReader;
use focusforge_core::equalize::{GainReader, UNIT_GAIN};
use focusforge_core::fuse::{FusionConsumer, FusionGeometry};
use focusforge_core::io::{
    FrameDesc, FrameError, FrameReader, RawStack, Rect, TiffError, TiffSpec, TiffStack, TiffWriter,
};
use focusforge_core::job::JobControl;
use focusforge_core::params::{ParamDesc, ParamValues};
use focusforge_core::pipeline::{AlignRequest, FuseOutput, FuseRequest, StageObserver};
use focusforge_core::test_algorithms::MemStack;
use focusforge_core::tile::{SampleFormat, Tile, TileScheduler, TileSchedulerOptions};

fn accepts_tile_reader(_: &dyn TileReader) {}

#[test]
fn trait_object_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<&dyn FrameReader>();
    let stack = TiffStack::open(common::mantis_512_dir()).expect("fixture stack must open");
    let reader: &dyn FrameReader = &stack;
    accepts_tile_reader(reader);
    assert_eq!(reader.stack_context().frame_count, reader.len());
}

struct MemoryReader {
    frames: Vec<Vec<u16>>,
    descs: Vec<FrameDesc>,
}

impl MemoryReader {
    fn new() -> Self {
        let frames = (0..3)
            .map(|frame| {
                (0..(40 * 24 * 3) as usize)
                    .map(|sample| (frame * 10_000 + sample % 9_000) as u16)
                    .collect()
            })
            .collect();
        let descs = (0..3)
            .map(|index| FrameDesc {
                path: PathBuf::from(format!("memory-{index}.tif")),
                file_size: 0,
                image_description: None,
                orientation: 1,
                width: 40,
                height: 24,
                samples_per_pixel: 3,
                strip_offsets: Vec::new(),
                strip_byte_counts: Vec::new(),
                raw_identity: None,
                layout_label: "memory".to_string(),
                layout_signature: vec!["memory".to_string()],
            })
            .collect();
        Self { frames, descs }
    }
}

impl TileReader for MemoryReader {
    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        let source = self
            .frames
            .get(frame)
            .ok_or(AlgorithmError::FrameOutOfRange {
                frame,
                frame_count: self.frames.len(),
            })?;
        let in_bounds = rect.width > 0
            && rect.height > 0
            && rect.x.checked_add(rect.width).is_some_and(|x| x <= 40)
            && rect.y.checked_add(rect.height).is_some_and(|y| y <= 24);
        if !in_bounds {
            return Err(AlgorithmError::Frame(FrameError::Tiff(
                TiffError::OutOfBounds {
                    path: PathBuf::from("memory"),
                    requested: rect,
                    frame: (40, 24),
                },
            )));
        }
        let expected = rect.width as usize * rect.height as usize * 3;
        if out.len() != expected {
            return Err(AlgorithmError::Frame(FrameError::Tiff(
                TiffError::BufferSize {
                    expected,
                    got: out.len(),
                },
            )));
        }
        let stride = 40 * 3;
        let row_len = rect.width as usize * 3;
        for (out_row, source_y) in (rect.y..rect.y + rect.height).enumerate() {
            let source_start = source_y as usize * stride + rect.x as usize * 3;
            let out_start = out_row * row_len;
            out[out_start..out_start + row_len]
                .copy_from_slice(&source[source_start..source_start + row_len]);
        }
        Ok(())
    }
}

impl FrameReader for MemoryReader {
    fn len(&self) -> usize {
        self.frames.len()
    }

    fn dimensions(&self) -> (u32, u32) {
        (40, 24)
    }

    fn frame(&self, index: usize) -> &FrameDesc {
        &self.descs[index]
    }
}

#[test]
fn out_of_bounds_and_buffer_size_errors_pass_through() {
    let source = MemoryReader::new();
    let stack = write_tiff_stack("boundary", &source.frames);
    let reader: &dyn FrameReader = &stack;
    for rect in [
        Rect::new(40, 0, 1, 1),
        Rect::new(0, 0, 0, 1),
        Rect::new(u32::MAX, 0, 2, 1),
    ] {
        let mut out = vec![9; 3];
        assert!(matches!(
            reader.read(ReadReq::plain(0, rect), ReadBuf::U16(&mut out)),
            Err(AlgorithmError::Frame(FrameError::Tiff(
                TiffError::OutOfBounds { .. }
            )))
        ));
        assert_eq!(out, vec![9; 3]);
    }
    let full = Rect::new(0, 0, 40, 24);
    for len in [1, 40 * 24 * 3 + 1] {
        let mut out = vec![7; len];
        assert!(matches!(
            reader.read(ReadReq::plain(0, full), ReadBuf::U16(&mut out)),
            Err(AlgorithmError::Frame(FrameError::Tiff(
                TiffError::BufferSize { .. }
            )))
        ));
        assert!(out.iter().all(|sample| *sample == 7));
    }
}

#[test]
fn f32_read_rejects_out_of_frame_rects_and_wrong_lengths() {
    let source = MemoryReader::new();
    let stack = write_tiff_stack("f32-boundary", &source.frames);
    let reader: &dyn TileReader = &stack;
    for rect in [
        Rect::new(40, 0, 1, 1),
        Rect::new(0, 0, 0, 1),
        Rect::new(u32::MAX, 0, 2, 1),
    ] {
        let mut out = vec![9.0f32; 3];
        let error = reader
            .read(ReadReq::plain(0, rect), ReadBuf::F32(&mut out))
            .expect_err("a rect outside the frame is refused");
        assert!(error.to_string().contains("outside"), "{error}");
        assert_eq!(out, vec![9.0; 3]);
        let mut gained = vec![9.0f32; 3];
        reader
            .read(
                ReadReq::plain(0, rect).gained(1 << 16),
                ReadBuf::F32(&mut gained),
            )
            .expect_err("the gained read refuses it too");
        assert_eq!(gained, vec![9.0; 3]);
        let mut covered = vec![9.0f32; 3];
        reader
            .read(
                ReadReq::plain(0, rect).covered(),
                ReadBuf::F32(&mut covered),
            )
            .expect_err("the coverage read refuses it too");
        assert_eq!(covered, vec![9.0; 3]);
    }
    let full = Rect::new(0, 0, 40, 24);
    for len in [40 * 24 * 3 - 1, 40 * 24 * 3 + 1] {
        let mut out = vec![7.0f32; len];
        let error = reader
            .read(ReadReq::plain(0, full), ReadBuf::F32(&mut out))
            .expect_err("a wrong length is refused");
        assert!(error.to_string().contains(&len.to_string()), "{error}");
        assert!(out.iter().all(|sample| *sample == 7.0));
    }
}

#[test]
fn f32_read_widens_the_u16_read() {
    let source = MemoryReader::new();
    let stack = write_tiff_stack("f32-widen", &source.frames);
    let reader: &dyn TileReader = &stack;
    assert_eq!(reader.sample_format(), SampleFormat::U16);
    let rect = Rect::new(3, 2, 20, 11);
    let mut narrow = vec![0u16; 20 * 11 * 3];
    reader
        .read(ReadReq::plain(1, rect), ReadBuf::U16(&mut narrow))
        .unwrap();
    let mut wide = vec![-1.0f32; narrow.len()];
    reader
        .read(ReadReq::plain(1, rect), ReadBuf::F32(&mut wide))
        .unwrap();
    assert!(narrow.iter().zip(&wide).all(|(n, w)| f32::from(*n) == *w));
    let mut covered = vec![-1.0f32; narrow.len()];
    assert!(
        reader
            .read(
                ReadReq::plain(1, rect).covered(),
                ReadBuf::F32(&mut covered)
            )
            .unwrap()
            .is_none()
    );
    assert_eq!(covered, wide);
    let mut gained = vec![-1.0f32; narrow.len()];
    reader
        .read(
            ReadReq::plain(1, rect).gained(1 << 15),
            ReadBuf::F32(&mut gained),
        )
        .unwrap();
    assert!(narrow.iter().zip(&gained).all(|(n, g)| {
        let half = ((u32::from(*n) << 15) + (1 << 15)) >> 16;
        f32::from(half.min(65_535) as u16) == *g
    }));
}

struct SourceSelector;

impl StackAlgorithm for SourceSelector {
    fn id(&self) -> &str {
        "source-selector"
    }

    fn display_name(&self) -> &str {
        "Source Selector"
    }

    fn params(&self) -> &[ParamDesc] {
        &[]
    }

    fn fuse(&self, ctx: &TileCtx<'_>, _: &ParamValues) -> Result<TileOutput, AlgorithmError> {
        let rect = ctx.rect();
        let spp = ctx.samples_per_pixel()? as usize;
        let mut samples = vec![0; rect.width as usize * rect.height as usize * spp];
        let mut zmap = Vec::with_capacity(rect.width as usize * rect.height as usize);
        for pixel in 0..rect.width as usize * rect.height as usize {
            let source = (rect.x as usize + pixel % rect.width as usize) % ctx.frame_count();
            zmap.push(source as u16);
        }
        ctx.for_each_frame(|f, tile, _| {
            for (pixel, &source) in zmap.iter().enumerate() {
                if source as usize == f {
                    let start = pixel * spp;
                    samples[start..start + spp].copy_from_slice(&tile.samples[start..start + spp]);
                }
            }
            Ok(())
        })?;
        Ok(TileOutput {
            tile: Tile {
                rect,
                samples_per_pixel: spp as u32,
                samples,
            },
            zmap,
            sharpness: None,
        })
    }
}

struct IdentityAligner;

impl AlignAlgorithm for IdentityAligner {
    fn id(&self) -> &str {
        "identity"
    }

    fn display_name(&self) -> &str {
        "Identity"
    }

    fn params(&self) -> &[ParamDesc] {
        &[]
    }

    fn align_frame(
        &self,
        ctx: &AlignContext<'_>,
        frame: usize,
        _: &ParamValues,
    ) -> Result<AlignOutcome, AlgorithmError> {
        let mut samples = vec![0; ctx.stack().samples_per_pixel as usize];
        ctx.read(
            ReadReq::plain(frame, Rect::new(0, 0, 1, 1)),
            ReadBuf::U16(&mut samples),
        )?;
        assert!(samples.iter().any(|sample| *sample != 0));
        Ok(AlignOutcome {
            transform: Transform::identity(),
            status: AlignStatus::Converged,
            iterations: 0,
            residual: 1.0,
        })
    }
}

static SOURCE_SELECTOR: SourceSelector = SourceSelector;
static IDENTITY_ALIGNER: IdentityAligner = IdentityAligner;

fn write_tiff_stack(label: &str, frames: &[Vec<u16>]) -> TiffStack {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("frame-reader-{label}"));
    std::fs::create_dir_all(&dir).expect("test frame directory must be creatable");
    let mut paths = Vec::new();
    let full = Rect::new(0, 0, 40, 24);
    for (index, samples) in frames.iter().enumerate() {
        let path = dir.join(format!("{index:02}.tif"));
        let mut writer = TiffWriter::create(
            &path,
            TiffSpec {
                width: 40,
                height: 24,
                samples_per_pixel: 3,
                description: None,
            },
        )
        .expect("writer must create frame");
        writer
            .write_tile(full, samples)
            .expect("writer must accept frame");
        writer.finish().expect("writer must finish frame");
        paths.push(path);
    }
    TiffStack::open_files(&paths).expect("written frames must open")
}

fn run_pipeline(label: &str, reader: &dyn FrameReader) -> (Vec<u16>, Vec<u16>) {
    let temp = common::target_tmp();
    let root = temp.path();
    let composite_path = root.join(format!("{label}.tif"));
    let zmap_path = root.join(format!("{label}-zmap.tif"));
    let mut options =
        TileSchedulerOptions::explicit_budget(root.join(format!("{label}-tiles")), 1 << 30);
    options.tile_size = 16;
    options.levels = 0;
    let scheduler = TileScheduler::new(reader, reader.stack_context(), 3, &options)
        .expect("scheduler must accept reader");
    let consumer = FusionConsumer::create(
        &SOURCE_SELECTOR,
        ParamValues::new(),
        &composite_path,
        Some(&zmap_path),
        FusionGeometry {
            width: 40,
            height: 24,
            samples_per_pixel: 3,
            frame_count: 3,
            crop: None,
            description: None,
        },
    )
    .expect("consumer must create");
    scheduler.run(&consumer).expect("pipeline must run");
    consumer.finish().expect("consumer must finish");
    let full = Rect::new(0, 0, 40, 24);
    let composite = TiffStack::open_files(&[composite_path])
        .expect("composite must open")
        .read_tile(0, full)
        .expect("composite must read")
        .samples;
    let zmap = TiffStack::open_files(&[zmap_path])
        .expect("z-map must open")
        .read_tile(0, full)
        .expect("z-map must read")
        .samples;
    (composite, zmap)
}

#[test]
fn an_in_memory_reader_drives_the_pipeline() {
    let memory = MemoryReader::new();
    let tiff = write_tiff_stack("source", &memory.frames);
    let values = ParamValues::new();
    let memory_alignment = align_stack(
        &IDENTITY_ALIGNER,
        memory.stack_context(),
        &memory,
        &values,
        FailurePolicy::Strict,
    )
    .expect("memory alignment must run");
    let tiff_alignment = align_stack(
        &IDENTITY_ALIGNER,
        tiff.stack_context(),
        &tiff,
        &values,
        FailurePolicy::Strict,
    )
    .expect("TIFF alignment must run");
    assert_eq!(memory_alignment.frames, tiff_alignment.frames);

    let (memory_composite, memory_zmap) = run_pipeline("memory", &memory);
    let (tiff_composite, tiff_zmap) = run_pipeline("tiff", &tiff);
    assert_eq!(memory_composite, tiff_composite);
    assert_eq!(memory_zmap, tiff_zmap);
    assert!(memory_composite.iter().any(|sample| *sample != 0));
    for frame in 0..3 {
        assert!(memory_zmap.contains(&frame));
    }
}

const GAIN: u32 = 0x1_8000;
const STEP: u32 = 4;

/// Every request shape: `f32` samples, step, gain, coverage.
const SHAPES: [(bool, u32, Option<u32>, bool); 14] = [
    (false, 1, None, false),
    (false, 1, Some(UNIT_GAIN), false),
    (false, 1, Some(GAIN), false),
    (false, STEP, None, false),
    (false, STEP, Some(UNIT_GAIN), false),
    (false, STEP, Some(GAIN), false),
    (false, 1, None, true),
    (true, 1, None, false),
    (true, 1, Some(UNIT_GAIN), false),
    (true, 1, Some(GAIN), false),
    (true, STEP, None, false),
    (true, STEP, Some(UNIT_GAIN), false),
    (true, STEP, Some(GAIN), false),
    (true, 1, None, true),
];

/// One digest per shape of [`SHAPES`] over frame 1 of each reader, `+mask`
/// where the read reported a coverage mask.
#[rustfmt::skip]
const EXPECTED: &[(&str, [&str; 14])] = &[
    ("mem-u16", ["096baabacde8", "096baabacde8", "8af16910d965", "73807c25f8fa", "73807c25f8fa", "96eeb54de743", "096baabacde8", "83e9437ee752", "83e9437ee752", "660280db6782", "5706460ea8c4", "5706460ea8c4", "107430e3f39a", "83e9437ee752"]),
    ("mem-u16-spp1", ["706c6a6f177b", "706c6a6f177b", "60a6fcd588db", "66fe146d2c63", "66fe146d2c63", "c332a7de4abe", "706c6a6f177b", "1e001e43444f", "1e001e43444f", "3d3b713deb3e", "1f9934d76998", "1f9934d76998", "142bd4a27cb5", "1e001e43444f"]),
    ("mem-f32", ["96e36533dee4", "96e36533dee4", "ba6395b50239", "5b0fd9f17547", "5b0fd9f17547", "a25de1847880", "96e36533dee4", "e1e434cda5fc", "e12b431ff674", "148ee8d0290e", "a4571bf0472f", "07781f6dcaaa", "ab28508a7122", "e1e434cda5fc"]),
    ("warp-identity-u16", ["096baabacde8", "096baabacde8", "8af16910d965", "73807c25f8fa", "73807c25f8fa", "96eeb54de743", "096baabacde8", "83e9437ee752", "83e9437ee752", "660280db6782", "5706460ea8c4", "5706460ea8c4", "107430e3f39a", "83e9437ee752"]),
    ("warp-shift-u16", ["a394f64bc943", "a394f64bc943", "024b6d9e455a", "a001871c55eb", "a001871c55eb", "cdc5a8c7c05c", "dad3561866e0+mask", "02af492e5139", "7bc744e090a9", "86cffa08e6dc", "baf344d6cb51", "2db81a2c3862", "6170da5ba40b", "38c42e58869d+mask"]),
    ("gain-u16", ["d400bbed0e6e", "d400bbed0e6e", "3e9f620168b5", "eb6a46ed5fbd", "eb6a46ed5fbd", "8dad281cbd25", "5a0df6048e56+mask", "3fb300bf2d21", "3fb300bf2d21", "48c49f473179", "184345868489", "184345868489", "4a985256e274", "61f714c3eb43+mask"]),
    ("gain-unit-u16", ["a394f64bc943", "a394f64bc943", "024b6d9e455a", "a001871c55eb", "a001871c55eb", "cdc5a8c7c05c", "dad3561866e0+mask", "7bc744e090a9", "7bc744e090a9", "86cffa08e6dc", "2db81a2c3862", "2db81a2c3862", "6170da5ba40b", "d752893883f5+mask"]),
    ("gain-linear-u16", ["d400bbed0e6e", "d400bbed0e6e", "3e9f620168b5", "eb6a46ed5fbd", "eb6a46ed5fbd", "8dad281cbd25", "d400bbed0e6e", "3fb300bf2d21", "3fb300bf2d21", "48c49f473179", "184345868489", "184345868489", "4a985256e274", "3fb300bf2d21"]),
    ("warp-identity-f32", ["96e36533dee4", "96e36533dee4", "ba6395b50239", "5b0fd9f17547", "5b0fd9f17547", "a25de1847880", "96e36533dee4", "e1e434cda5fc", "e12b431ff674", "148ee8d0290e", "a4571bf0472f", "07781f6dcaaa", "ab28508a7122", "e1e434cda5fc"]),
    ("warp-shift-f32", ["ec4d2ff3573c", "ec4d2ff3573c", "bd4aeeb315ec", "a4edbac97f8c", "a4edbac97f8c", "8b996544c2f8", "5da641708697+mask", "9fafd9e1433e", "6037394aa0b9", "245ce72da41b", "8edf7fb7fa81", "7de683c9ffff", "7a3d67cf9b7e", "79fab5f03edd+mask"]),
    ("gain-f32", ["26da9463258e", "26da9463258e", "0192ea3ea89d", "6d988843adf8", "6d988843adf8", "d236691fcd3c", "835adac59d5f+mask", "8e0dbf08f03e", "8e0dbf08f03e", "74995eab2749", "cdc344a05c07", "cdc344a05c07", "8d637ec2f391", "8e0dbf08f03e"]),
    ("gain-unit-f32", ["ec4d2ff3573c", "ec4d2ff3573c", "bd4aeeb315ec", "a4edbac97f8c", "a4edbac97f8c", "8b996544c2f8", "5da641708697+mask", "6037394aa0b9", "6037394aa0b9", "245ce72da41b", "7de683c9ffff", "7de683c9ffff", "7a3d67cf9b7e", "79fab5f03edd+mask"]),
    ("gain-linear-f32", ["26da9463258e", "26da9463258e", "0192ea3ea89d", "6d988843adf8", "6d988843adf8", "d236691fcd3c", "26da9463258e", "8e0dbf08f03e", "8e0dbf08f03e", "74995eab2749", "cdc344a05c07", "cdc344a05c07", "8d637ec2f391", "8e0dbf08f03e"]),
    ("tiff-mantis-64", ["76a8905175ac", "76a8905175ac", "8566097be776", "997472364180", "997472364180", "e3069c5bd180", "76a8905175ac", "8f324aa802b2", "8f324aa802b2", "decc59c6058c", "598742a3aedf", "598742a3aedf", "f2ee99852883", "8f324aa802b2"]),
    ("raw-panasonic", ["f15388c76fa8", "f15388c76fa8", "01727c62e3f0", "0b88d28c209b", "0b88d28c209b", "5e20848971b7", "f15388c76fa8", "624ad9ffe0ed", "624ad9ffe0ed", "fe5e481c3125", "ec237dee52d0", "ec237dee52d0", "59e6f8509bd1", "624ad9ffe0ed"]),
];

/// The digests of every shape over a 13 x 9 rect of frame 1. `quantise`
/// rounds `f32` samples, for a reader whose values go through the platform's
/// `powf`.
fn digests(
    spp: u32,
    quantise: bool,
    read: impl Fn(ReadReq, ReadBuf<'_>) -> Result<Option<Vec<bool>>, AlgorithmError>,
) -> Vec<String> {
    SHAPES
        .iter()
        .map(|&(wide, step, gain, coverage)| {
            let mut req = ReadReq::plain(1, Rect::new(0, 0, 13, 9));
            if step > 1 {
                req = req.stepped(NonZeroU32::new(step).unwrap(), spp);
            }
            if let Some(gain) = gain {
                req = req.gained(gain);
            }
            if coverage {
                req = req.covered();
            }
            let len = (13u32.div_ceil(step) * 9u32.div_ceil(step) * spp) as usize;
            let (mask, mut bytes): (_, Vec<u8>) = if wide {
                let mut out = vec![-1.0f32; len];
                let mask = read(req, ReadBuf::F32(&mut out)).expect("the shape reads");
                let bytes = out
                    .into_iter()
                    .map(|v| if quantise { v.round() } else { v })
                    .flat_map(f32::to_le_bytes)
                    .collect();
                (mask, bytes)
            } else {
                let mut out = vec![1u16; len];
                let mask = read(req, ReadBuf::U16(&mut out)).expect("the shape reads");
                (mask, out.into_iter().flat_map(u16::to_le_bytes).collect())
            };
            if let Some(mask) = &mask {
                bytes.push(1);
                bytes.extend(mask.iter().map(|&covered| u8::from(covered)));
            }
            let suffix = if mask.is_some() { "+mask" } else { "" };
            format!("{}{suffix}", &blake3::hash(&bytes).to_hex()[..12])
        })
        .collect()
}

#[track_caller]
fn assert_digests(label: &str, got: Vec<String>) {
    let (_, want) = EXPECTED
        .iter()
        .find(|(name, _)| *name == label)
        .expect("the reader has a row");
    assert_eq!(got.len(), want.len(), "{label}");
    for (shape, (got, want)) in SHAPES.iter().zip(got.iter().zip(want)) {
        assert_eq!(
            got, want,
            "{label}: (f32, step, gain, coverage) = {shape:?}"
        );
    }
}

fn shape_frames(spp: u32) -> Vec<Vec<u16>> {
    (0..3u32)
        .map(|frame| {
            (0..40 * 24 * spp)
                .map(|i| ((frame * 7919 + i * 977) % 65_536) as u16)
                .collect()
        })
        .collect()
}

/// Fractional samples, a fifth of them above 65535.
fn shape_frames_f32() -> Vec<Vec<f32>> {
    shape_frames(3)
        .into_iter()
        .map(|f| f.into_iter().map(|v| f32::from(v) * 1.25 + 0.25).collect())
        .collect()
}

/// A warped reader that reports linear-light samples.
struct LinearLight<'a>(WarpingReader<'a>);

impl TileReader for LinearLight<'_> {
    fn sample_format(&self) -> SampleFormat {
        self.0.sample_format()
    }

    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        let req = ReadReq::plain(frame, rect);
        self.0.read(req, ReadBuf::U16(out)).map(drop)
    }

    fn read_plain_f32(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        let req = ReadReq::plain(frame, rect);
        self.0.read(req, ReadBuf::F32(out)).map(drop)
    }

    fn read(&self, req: ReadReq, out: ReadBuf<'_>) -> Result<Option<Vec<bool>>, AlgorithmError> {
        match out {
            ReadBuf::U16(out) if req.coverage && req.step.get() == 1 && req.gain.is_none() => {
                self.0.read(req, ReadBuf::U16(out))
            }
            out => derived_read(self, req, out),
        }
    }

    fn linear_means(&self, _: usize) -> Result<Option<[f64; 3]>, AlgorithmError> {
        Ok(Some([1.0; 3]))
    }
}

#[test]
fn read_request_returns_the_same_samples_and_mask_for_every_shape() {
    let mem = MemStack::new(40, 24, 3, shape_frames(3));
    let mem1 = MemStack::new(40, 24, 1, shape_frames(1));
    let wide = MemStack::new(40, 24, 3, shape_frames_f32());
    for (label, reader, spp) in [
        ("mem-u16", &mem as &dyn TileReader, 3),
        ("mem-u16-spp1", &mem1, 1),
        ("mem-f32", &wide, 3),
    ] {
        assert_digests(label, digests(spp, false, |req, out| reader.read(req, out)));
        // A reader that overrides nothing gets the derived routing.
        assert_digests(
            label,
            digests(spp, false, |req, out| derived_read(reader, req, out)),
        );
    }

    let still = vec![Transform::identity(); 3];
    let mut moved = still.clone();
    moved[1] = Transform::translation(-2.5, -1.25);
    let gains = [UNIT_GAIN, 0xC000, UNIT_GAIN];
    for (name, inner) in [("u16", &mem as &dyn TileReader), ("f32", &wide)] {
        let warp =
            |transforms: &[Transform]| WarpingReader::new(inner, (40, 24), 3, transforms.to_vec());
        let identity = warp(&still);
        let shifted = warp(&moved);
        let linear = LinearLight(warp(&moved));
        let gained = GainReader::new(&shifted, &gains);
        let unit = GainReader::new(&shifted, &[]);
        let linear_gained = GainReader::new(&linear, &gains);
        for (prefix, reader) in [
            ("warp-identity", &identity as &dyn TileReader),
            ("warp-shift", &shifted),
            ("gain", &gained),
            ("gain-unit", &unit),
            // No mask: a gain in linear light reports none.
            ("gain-linear", &linear_gained),
        ] {
            assert_digests(
                &format!("{prefix}-{name}"),
                digests(3, false, |req, out| reader.read(req, out)),
            );
        }
    }

    let tiff = TiffStack::open(common::fixtures_dir().join("mantis-64/frames"))
        .expect("fixture stack must open");
    assert_digests(
        "tiff-mantis-64",
        digests(3, false, |req, out| TileReader::read(&tiff, req, out)),
    );
    let rw2 = common::fixtures_dir().join("panasonic-lx7-rw2/frame.rw2");
    let raw = RawStack::open_files(&[rw2.clone(), rw2]).expect("fixture RAW must open");
    assert_digests(
        "raw-panasonic",
        digests(3, true, |req, out| raw.read(req, out)),
    );
}

#[test]
fn read_request_unit_gain_clips_a_float_read_and_a_plain_one_does_not() {
    let wide = MemStack::new(40, 24, 3, shape_frames_f32());
    let peak = |req: ReadReq| {
        let mut out = vec![0.0f32; 40 * 24 * 3];
        wide.read(req, ReadBuf::F32(&mut out)).unwrap();
        out.into_iter().fold(0.0f32, f32::max)
    };
    let full = ReadReq::plain(1, Rect::new(0, 0, 40, 24));
    assert!(peak(full) > 65_535.0);
    assert_eq!(peak(full.gained(UNIT_GAIN)), 65_535.0);
}

/// Reads every shape of frame 1 through the context of a run, whose reader
/// records each frame's first read and forwards it.
struct ShapeRecorder {
    seen: Mutex<Vec<String>>,
}

impl AlignAlgorithm for ShapeRecorder {
    fn id(&self) -> &str {
        "shape-recorder"
    }

    fn display_name(&self) -> &str {
        "Shape Recorder"
    }

    fn params(&self) -> &[ParamDesc] {
        &[]
    }

    fn align_frame(
        &self,
        ctx: &AlignContext<'_>,
        _: usize,
        _: &ParamValues,
    ) -> Result<AlignOutcome, AlgorithmError> {
        let seen = digests(3, false, |req, out| ctx.read(req, out));
        *self.seen.lock().unwrap() = seen;
        Ok(AlignOutcome {
            transform: Transform::identity(),
            status: AlignStatus::Converged,
            iterations: 0,
            residual: 1.0,
        })
    }
}

static SHAPE_RECORDER: ShapeRecorder = ShapeRecorder {
    seen: Mutex::new(Vec::new()),
};

struct Quiet;

impl StageObserver for Quiet {}

#[test]
fn read_request_through_a_run_matches_a_direct_read() {
    let temp = common::target_tmp();
    write_tiff_stack("shapes", &shape_frames(3));
    let written = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("frame-reader-shapes");
    let request = FuseRequest {
        frames: (0..3)
            .map(|i| written.join(format!("{i:02}.tif")))
            .collect(),
        output: FuseOutput::Hold(temp.path().join("hold")),
        scratch_root: temp.path().join("scratch"),
        staging_key: "shapes".to_string(),
        algorithm: &SOURCE_SELECTOR,
        explicit: ParamValues::new(),
        align: Some(AlignRequest {
            algorithm: &SHAPE_RECORDER,
            explicit: ParamValues::new(),
            lax: false,
        }),
        crop: false,
        equalize: None,
        defects: None,
        tile_size: Some(16),
        max_host_memory: None,
        backend: None,
        align_backend: None,
        resume: false,
        cache: false,
        poll: Duration::from_millis(5),
        free_space: None,
        raw_precision: Default::default(),
    };
    focusforge_core::pipeline::run(&request, &Quiet, JobControl::new(), None)
        .expect("the run completes");
    let seen = std::mem::take(&mut *SHAPE_RECORDER.seen.lock().unwrap());
    assert_digests("mem-u16", seen);
}

#[test]
fn read_request_rejects_wrong_lengths_and_rects_past_the_edge() {
    let mem = MemStack::new(40, 24, 3, shape_frames(3));
    let wide = MemStack::new(40, 24, 3, shape_frames_f32());
    let tiff = write_tiff_stack("rejects", &shape_frames(3));
    let full = ReadReq::plain(1, Rect::new(0, 0, 40, 24));
    // One pixel past the right edge.
    let past = ReadReq::plain(1, Rect::new(28, 0, 13, 9));
    let stepped = past.stepped(NonZeroU32::new(STEP).unwrap(), 3);

    for (label, reader) in [
        ("mem-u16", &mem as &dyn TileReader),
        ("mem-f32", &wide),
        ("tiff", &tiff),
    ] {
        let mut narrow = vec![7u16; 40 * 24 * 3 - 1];
        let mut float = vec![7.0f32; 40 * 24 * 3 + 1];
        for result in [
            reader.read(full, ReadBuf::U16(&mut narrow)),
            reader.read(full, ReadBuf::F32(&mut float)),
        ] {
            assert!(
                matches!(
                    result,
                    Err(AlgorithmError::Frame(FrameError::Tiff(
                        TiffError::BufferSize { .. }
                    )))
                ),
                "{label}: {result:?}"
            );
        }
        assert!(narrow.iter().all(|&v| v == 7), "{label}");
        assert!(float.iter().all(|&v| v == 7.0), "{label}");

        for (req, len) in [
            (past, 13 * 9 * 3),
            (past.covered(), 13 * 9 * 3),
            (past.gained(GAIN), 13 * 9 * 3),
            (stepped, 4 * 3 * 3),
        ] {
            let mut narrow = vec![7u16; len];
            let mut float = vec![7.0f32; len];
            for result in [
                reader.read(req, ReadBuf::U16(&mut narrow)),
                reader.read(req, ReadBuf::F32(&mut float)),
            ] {
                assert!(
                    matches!(
                        result,
                        Err(AlgorithmError::Frame(FrameError::Tiff(
                            TiffError::OutOfBounds { .. }
                        )))
                    ),
                    "{label} {req:?}: {result:?}"
                );
            }
            assert!(narrow.iter().all(|&v| v == 7), "{label} {req:?}");
            assert!(float.iter().all(|&v| v == 7.0), "{label} {req:?}");
        }
    }
}

#[test]
fn read_request_rejects_a_stepped_buffer_one_sample_short() {
    let mem = MemStack::new(40, 24, 3, shape_frames(3));
    let tiff = write_tiff_stack("rejects-short", &shape_frames(3));
    let stepped =
        ReadReq::plain(1, Rect::new(0, 0, 13, 9)).stepped(NonZeroU32::new(STEP).unwrap(), 3);
    let want = "buffer size mismatch: expected 36 samples, got 35";
    let mut narrow = [7u16; 35];
    let mut float = [7.0f32; 35];
    for result in [
        mem.read(stepped, ReadBuf::U16(&mut narrow)),
        mem.read(stepped, ReadBuf::F32(&mut float)),
        mem.read(stepped.gained(GAIN), ReadBuf::U16(&mut narrow)),
        mem.read(stepped.gained(GAIN), ReadBuf::F32(&mut float)),
        TileReader::read(&tiff, stepped, ReadBuf::F32(&mut float)),
    ] {
        assert!(
            matches!(&result, Err(AlgorithmError::Failed { detail, .. }) if detail == want),
            "{result:?}"
        );
    }
    // A TIFF steps `u16` rows itself and keeps its own error.
    let result = TileReader::read(&tiff, stepped, ReadBuf::U16(&mut narrow));
    assert!(
        matches!(
            result,
            Err(AlgorithmError::Frame(FrameError::Tiff(
                TiffError::BufferSize {
                    expected: 36,
                    got: 35
                }
            )))
        ),
        "{result:?}"
    );
    assert_eq!(narrow, [7; 35]);
    assert_eq!(float, [7.0; 35]);
}

#[test]
fn read_request_rejects_coverage_with_a_step_or_a_gain() {
    let mem = MemStack::new(40, 24, 3, shape_frames(3));
    let wide = MemStack::new(40, 24, 3, shape_frames_f32());
    let still = vec![Transform::identity(); 3];
    let moved = vec![Transform::translation(-2.5, -1.25); 3];
    let identity = WarpingReader::new(&mem, (40, 24), 3, still);
    let shifted = WarpingReader::new(&mem, (40, 24), 3, moved.clone());
    let gains = [0xC000; 3];
    let gained = GainReader::new(&mem, &gains);
    let gained_wide = GainReader::new(&wide, &gains);
    let linear = LinearLight(WarpingReader::new(&mem, (40, 24), 3, moved));
    let linear_gained = GainReader::new(&linear, &gains);
    let mut mask = DefectMask::new(40, 24);
    mask.insert(1, 1);
    let repair = RepairReader::new(&mem, &mask, 3).expect("one defect is in reach");
    let tiff = TiffStack::open(common::fixtures_dir().join("mantis-64/frames"))
        .expect("fixture stack must open");
    let rw2 = common::fixtures_dir().join("panasonic-lx7-rw2/frame.rw2");
    let raw = RawStack::open_files(&[rw2.clone(), rw2]).expect("fixture RAW must open");
    let readers: [(&str, &dyn TileReader); 9] = [
        ("mem", &mem),
        ("warp-identity", &identity),
        ("warp-shift", &shifted),
        ("gain", &gained),
        ("gain-f32", &gained_wide),
        ("gain-linear", &linear_gained),
        ("repair", &repair),
        ("tiff", &tiff),
        ("raw", &raw),
    ];

    let covered = ReadReq::plain(1, Rect::new(0, 0, 4, 4)).covered();
    let stepped = covered.stepped(NonZeroU32::new(2).unwrap(), 3);
    for (name, reader) in readers {
        for (req, len) in [(covered.gained(UNIT_GAIN), 48), (stepped, 12)] {
            let mut narrow = vec![7u16; len];
            let mut float = vec![7.0f32; len];
            for result in [
                reader.read(req, ReadBuf::U16(&mut narrow)),
                reader.read(req, ReadBuf::F32(&mut float)),
                derived_read(reader, req, ReadBuf::U16(&mut narrow)),
                derived_read(reader, req, ReadBuf::F32(&mut float)),
            ] {
                assert!(
                    matches!(&result, Err(AlgorithmError::Failed { detail, .. })
                        if detail.contains("coverage")),
                    "{name} {req:?}: {result:?}"
                );
            }
            assert!(narrow.iter().all(|&v| v == 7), "{name} {req:?}");
            assert!(float.iter().all(|&v| v == 7.0), "{name} {req:?}");
        }
    }
}
