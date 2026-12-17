// SPDX-License-Identifier: GPL-3.0-only

//! `capture_info` over synthetic TIFF frames, JPEGs carrying those frames as
//! their EXIF block, and RAW containers built around either.

use std::path::{Path, PathBuf};

use crate::common::{fixtures_dir, tmp_dir};
use crate::raw_dng::{DngSpec, write_dng};
use focusforge_core::io::test_frames::{
    ByteOrderSpec, FrameMetadata, RawEntry, ascii_entry, longs_bo, rational_bo, shorts_bo,
    write_frame_with_metadata,
};
use focusforge_core::io::{
    BodyId, ByteOrder, CaptureInfo, CaptureTime, JPEG_EXTENSIONS, MakerNote, SequenceKind,
    SequenceMark, TIFF_EXTENSIONS, capture_info, capture_time, has_extension, propose,
    read_source_metadata,
};

const ORDERS: [ByteOrder; 2] = [ByteOrder::Little, ByteOrder::Big];
const MAKER_NOTE: &[u8] = b"OLYMPUS\0II\x03\0 vendor payload \x01\x02\x03";
const TAKEN: &str = "2026:08:29 18:42:41";

/// Every standard tag but `DateTimeOriginal`, plus the MakerNote.
fn tags(order: ByteOrder) -> FrameMetadata {
    let rational = |n, d| rational_bo(order, n, d);
    let short = |v| shorts_bo(order, &[v]);
    FrameMetadata {
        byte_order: ByteOrderSpec(order),
        ifd0: vec![
            (271, 2, ascii_entry("TestCam  ")),
            (272, 2, ascii_entry("Model One")),
        ],
        exif: vec![
            (33434, 5, rational(1, 250)),
            (33437, 5, rational(28, 10)),
            (34855, 3, short(400)),
            (37386, 5, rational(105, 1)),
            (37393, 4, longs_bo(order, &[77])),
            (37500, 7, MAKER_NOTE.to_vec()),
            (37521, 2, ascii_entry("25")),
            (42033, 2, ascii_entry("SN-1234")),
            (42036, 2, ascii_entry("Macro 105mm F2.8")),
            (42080, 3, short(3)),
        ],
        ..FrameMetadata::default()
    }
}

fn date_entry() -> RawEntry {
    (36867, 2, ascii_entry(TAKEN))
}

/// [`tags`] with `DateTimeOriginal` in IFD0 or in the EXIF sub-IFD.
fn full(order: ByteOrder, date_in_ifd0: bool) -> FrameMetadata {
    let mut meta = tags(order);
    if date_in_ifd0 {
        meta.ifd0.push(date_entry());
    } else {
        meta.exif.push(date_entry());
    }
    meta
}

fn time(sub_millis: Option<u16>) -> CaptureTime {
    CaptureTime {
        epoch_seconds: 1_788_028_961,
        text: TAKEN.to_string(),
        sub_millis,
    }
}

/// What [`full`] holds, for a frame whose TIFF stream is `tiff`.
fn expected(order: ByteOrder, tiff: &[u8]) -> CaptureInfo {
    CaptureInfo {
        time: Some(time(Some(250))),
        file_number: Some(77),
        body: Some(BodyId {
            make: "TestCam".to_string(),
            model: "Model One".to_string(),
            serial: Some("SN-1234".to_string()),
        }),
        lens: Some("Macro 105mm F2.8".to_string()),
        focal_length: Some(105.0),
        f_number: Some(2.8),
        exposure_s: Some(0.004),
        iso: Some(400),
        composite: true,
        sequence: None,
        focus_distance_m: None,
        maker_note: Some(MakerNote {
            bytes: MAKER_NOTE.to_vec(),
            tiff_offset: position(tiff, MAKER_NOTE) as u64,
            byte_order: order,
        }),
    }
}

fn position(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
        .expect("bytes present")
}

fn tiff_bytes(dir: &Path, meta: &FrameMetadata) -> Vec<u8> {
    let path = dir.join("source.tif");
    write_frame_with_metadata(&path, 8, 4, meta).expect("tiff");
    std::fs::read(path).expect("tiff bytes")
}

/// A JPEG that ends at its SOS marker: EXIF block `tiff`, an 8x4 grey frame
/// header, no scan data.
fn jpeg_header(tiff: &[u8]) -> Vec<u8> {
    let length = u16::try_from(2 + 6 + tiff.len()).expect("fits one segment");
    let mut bytes = vec![0xff, 0xd8, 0xff, 0xe1];
    bytes.extend(length.to_be_bytes());
    bytes.extend(b"Exif\0\0");
    bytes.extend(tiff);
    bytes.extend([0xff, 0xc0, 0, 11, 8, 0, 4, 0, 8, 1, 1, 0x11, 0]);
    bytes.extend([0xff, 0xda]);
    bytes
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).expect("write frame");
    path
}

/// `tiff` written as a TIFF file and as a JPEG's EXIF block, named `stem`.
fn both_forms(dir: &Path, stem: &str, tiff: &[u8]) -> [PathBuf; 2] {
    [
        write(dir, &format!("{stem}.tif"), tiff),
        write(dir, &format!("{stem}.jpg"), &jpeg_header(tiff)),
    ]
}

#[test]
fn standard_tags_round_trip() {
    let dir = tmp_dir("capture_info_round_trip");
    for order in ORDERS {
        for date_in_ifd0 in [true, false] {
            let tiff = tiff_bytes(&dir, &full(order, date_in_ifd0));
            for path in both_forms(&dir, "frame", &tiff) {
                assert_eq!(
                    capture_info(&path),
                    expected(order, &tiff),
                    "{order:?}, date in IFD0 {date_in_ifd0}, {}",
                    path.display()
                );
            }
        }
        let bare = FrameMetadata {
            byte_order: ByteOrderSpec(order),
            ..FrameMetadata::default()
        };
        for path in both_forms(&dir, "bare", &tiff_bytes(&dir, &bare)) {
            assert_eq!(capture_info(&path), CaptureInfo::default(), "{order:?}");
        }
    }
}

#[test]
fn maker_note_bytes_and_position() {
    let dir = tmp_dir("capture_info_maker_note");
    for order in ORDERS {
        let tiff = tiff_bytes(&dir, &full(order, false));
        let want = expected(order, &tiff).maker_note;
        // The note sits elsewhere in the JPEG file than in its EXIF block.
        assert_ne!(
            position(&tiff, MAKER_NOTE),
            position(&jpeg_header(&tiff), MAKER_NOTE)
        );
        for path in both_forms(&dir, "note", &tiff) {
            assert_eq!(capture_info(&path).maker_note, want);
        }

        // Four bytes or fewer sit in the entry itself and have no offset.
        let mut inline = full(order, false);
        inline.exif[5] = (37500, 7, vec![1, 2, 3, 4]);
        for path in both_forms(&dir, "inline", &tiff_bytes(&dir, &inline)) {
            assert_eq!(capture_info(&path).maker_note, None);
        }
    }
}

/// Overwrites the count and value words of the entry `(tag, field_type)`.
fn patch_entry(tiff: &mut [u8], order: ByteOrder, entry: (u16, u16), count: u32, value: u32) {
    let header = shorts_bo(order, &[entry.0, entry.1]);
    let at = position(tiff, &header);
    tiff[at + 4..at + 12].copy_from_slice(&longs_bo(order, &[count, value]));
}

#[test]
fn damaged_headers_leave_fields_none() {
    let dir = tmp_dir("capture_info_damaged");
    for order in ORDERS {
        let intact = tiff_bytes(&dir, &full(order, true));
        let len = MAKER_NOTE.len() as u32;
        let at = position(&intact, MAKER_NOTE) as u32;

        for (count, offset) in [(len, 0x00ff_0000), (u32::MAX, at)] {
            let mut tiff = intact.clone();
            patch_entry(&mut tiff, order, (37500, 7), count, offset);
            let want = CaptureInfo {
                maker_note: None,
                ..expected(order, &intact)
            };
            for path in both_forms(&dir, "note", &tiff) {
                assert_eq!(capture_info(&path), want, "MakerNote {count} at {offset}");
            }
        }

        // Only what IFD0 holds is left: the time, make and model.
        for (count, offset) in [(1, 0x00ff_0000), (u32::MAX, 0x00ff_0000)] {
            let mut tiff = intact.clone();
            patch_entry(&mut tiff, order, (34665, 4), count, offset);
            let want = CaptureInfo {
                time: Some(time(None)),
                body: Some(BodyId {
                    make: "TestCam".to_string(),
                    model: "Model One".to_string(),
                    serial: None,
                }),
                ..CaptureInfo::default()
            };
            for path in both_forms(&dir, "pointer", &tiff) {
                assert_eq!(capture_info(&path), want, "EXIF pointer count {count}");
            }
        }

        let mut meta = full(order, true);
        meta.exif[0] = (33434, 5, rational_bo(order, 1, 0));
        let tiff = tiff_bytes(&dir, &meta);
        let want = CaptureInfo {
            exposure_s: None,
            ..expected(order, &tiff)
        };
        for path in both_forms(&dir, "zero", &tiff) {
            assert_eq!(capture_info(&path), want, "zero denominator");
        }

        let truncated = &jpeg_header(&intact)[..40];
        let path = write(&dir, "DSC_0042.jpg", truncated);
        assert_eq!(
            capture_info(&path),
            CaptureInfo {
                file_number: Some(42),
                ..CaptureInfo::default()
            }
        );
    }
}

#[test]
fn capture_time_matches() {
    let dir = tmp_dir("capture_info_capture_time");
    let tiff = tiff_bytes(&dir, &full(ByteOrder::Big, false));
    let mut dng = DngSpec::new(14, 0, 16_383, [0, 1, 1, 2], vec![1000; 64]);
    dng.capture_time = Some(TAKEN.to_string());
    let dng = write_dng(&dng, false);
    let [tif, jpg] = both_forms(&dir, "frame", &tiff);
    for (path, sub_millis) in [
        (tif.as_path(), Some(250)),
        (jpg.as_path(), Some(250)),
        (dng.path(), None),
    ] {
        let want = Some(time(sub_millis));
        assert_eq!(capture_info(path).time, want, "{}", path.display());
        assert_eq!(capture_time(path), want, "{}", path.display());
    }
}

#[test]
fn reads_no_pixels() {
    let dir = tmp_dir("capture_info_no_pixels");
    for order in ORDERS {
        // The frame's own pixels are cut away, so the EXIF block holds tags only.
        let mut tiff = tiff_bytes(&dir, &full(order, false));
        tiff.truncate(tiff.len() - 8 * 4 * 3 * 2);
        let path = write(&dir, "frame.jpg", &jpeg_header(&tiff));
        assert_eq!(capture_info(&path), expected(order, &tiff), "{order:?}");
    }
}

/// A generated scenario's frames, in file-name order.
fn scenario_paths(name: &str) -> Vec<PathBuf> {
    let dir = fixtures_dir().join("stack-detection").join(name);
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("scenario directory")
        .map(|entry| entry.expect("directory entry").path())
        .filter(|path| has_extension(path, TIFF_EXTENSIONS) || has_extension(path, JPEG_EXTENSIONS))
        .collect();
    paths.sort();
    paths
}

/// The capture details of a generated scenario's frames, in file-name order.
fn scenario(name: &str) -> Vec<CaptureInfo> {
    let paths = scenario_paths(name);
    paths.iter().map(|path| capture_info(path)).collect()
}

/// The marks of one sequence of `shots` numbered frames.
fn marks(kind: SequenceKind, shots: u32) -> impl Iterator<Item = Option<SequenceMark>> {
    (1..=shots).map(move |index| {
        Some(SequenceMark {
            kind,
            index: Some(index),
            total: None,
        })
    })
}

fn sequences(frames: &[CaptureInfo]) -> Vec<Option<SequenceMark>> {
    frames.iter().map(|info| info.sequence).collect()
}

#[test]
fn vendor_sequence_marks_from_scenarios() {
    use SequenceKind::{Burst, FocusBracket};

    let panasonic = scenario("panasonic-bracket-pair");
    let want: Vec<_> = marks(FocusBracket, 10)
        .chain(marks(FocusBracket, 10))
        .collect();
    assert_eq!(sequences(&panasonic), want);

    // Canon writes no shot number.
    let canon = scenario("canon-bracket-no-index");
    let unnumbered = Some(SequenceMark {
        kind: FocusBracket,
        index: None,
        total: None,
    });
    assert_eq!(sequences(&canon), vec![unnumbered; 24]);
    assert!(canon.iter().all(|info| info.focus_distance_m.is_none()));

    let fuji = scenario("fuji-sequence-pair");
    let want: Vec<_> = marks(Burst, 8).chain(marks(Burst, 8)).collect();
    assert_eq!(sequences(&fuji), want);
}

#[test]
fn olympus_sequence_marks_from_scenarios() {
    use SequenceKind::{Burst, FocusBracket};

    let brackets = scenario("om-two-brackets-same-second");
    let want: Vec<_> = marks(FocusBracket, 15)
        .chain(marks(FocusBracket, 15))
        .collect();
    assert_eq!(sequences(&brackets), want);
    let distances: Vec<_> = brackets.iter().map(|info| info.focus_distance_m).collect();
    let want: Vec<_> = (0..30u16)
        .map(|frame| Some(f32::from(200 + 2 * (frame % 15)) / 1000.0))
        .collect();
    assert_eq!(distances, want);

    let jpegs = scenario("om-burst-then-bracket");
    let want: Vec<_> = marks(Burst, 20).chain(marks(FocusBracket, 10)).collect();
    assert_eq!(sequences(&jpegs), want);

    // Frame 116 is the in-camera stack, which carries no `CompositeImage`.
    let day = scenario("om-mixed-day");
    assert!(!day[114].composite);
    assert!(day[115].composite);

    let damaged = scenario("damaged-makernote");
    assert_eq!(damaged.len(), 12);
    for info in damaged {
        assert!(info.maker_note.is_some());
        assert_eq!(info.sequence, None);
        assert_eq!(info.focus_distance_m, None);
    }
}

/// `tiff` with the magic number of its header replaced, as TIFF-based RAW
/// formats do.
fn with_magic(tiff: &[u8], magic: u16) -> Vec<u8> {
    let order = if tiff.starts_with(b"II") {
        ByteOrder::Little
    } else {
        ByteOrder::Big
    };
    let mut bytes = tiff.to_vec();
    bytes[2..4].copy_from_slice(&shorts_bo(order, &[magic]));
    bytes
}

#[test]
fn raw_tiff_based_matches_tiff() {
    let dir = tmp_dir("capture_info_raw_tiff");
    let mut sources = Vec::new();
    for order in ORDERS {
        for date_in_ifd0 in [true, false] {
            sources.push(("frame", tiff_bytes(&dir, &full(order, date_in_ifd0))));
        }
    }
    let scenario = &scenario_paths("om-two-brackets-same-second")[0];
    sources.push(("P8290007", std::fs::read(scenario).expect("scenario frame")));
    assert!(capture_info(scenario).sequence.is_some());

    for (stem, tiff) in &sources {
        let want = capture_info(&write(&dir, &format!("{stem}.tif"), tiff));
        assert!(want.time.is_some() && want.maker_note.is_some(), "{want:?}");
        for (magic, extension) in [
            (42, "dng"),
            (0x4F52, "orf"),
            (0x5352, "orf"),
            (0x0055, "rw2"),
        ] {
            let name = format!("{stem}.{extension}");
            let path = write(&dir, &name, &with_magic(tiff, magic));
            assert_eq!(capture_info(&path), want, "{name}, magic {magic:#x}");
        }
    }
}

#[test]
fn raw_rw2_fixture() {
    let path = fixtures_dir().join("panasonic-lx7-rw2/frame.rw2");
    let info = capture_info(&path);
    let Some(note) = &info.maker_note else {
        panic!("no MakerNote: {info:?}");
    };
    assert!(note.bytes.starts_with(b"Panasonic\0\0\0"));
    let time = info.time.as_ref().expect("a capture time");
    assert_eq!(time.text, "2023:11:18 09:49:12");
    assert_eq!(time.sub_millis, None);
    assert_eq!(
        info.body,
        Some(BodyId {
            make: "Panasonic".to_string(),
            model: "DMC-LX7".to_string(),
            serial: None,
        })
    );
    assert_eq!(info.sequence, None);
    assert_eq!(info.iso, Some(80));
    assert!(info.exposure_s.is_some(), "{info:?}");
    assert!(info.f_number.is_some() && info.focal_length.is_some());

    let decoded = read_source_metadata(&path);
    let original = decoded.exif.iter().find(|entry| entry.tag == 36867);
    let original = &original.expect("DateTimeOriginal").value;
    assert_eq!(original.strip_suffix(b"\0"), Some(time.text.as_bytes()));
}

/// A RAF header pointing at `preview`, `padding` bytes after the header.
fn raf(preview: &[u8], padding: usize) -> Vec<u8> {
    let offset = 92 + padding;
    let mut bytes = b"FUJIFILMCCD-RAW ".to_vec();
    bytes.resize(84, 0);
    let location = [offset as u32, preview.len() as u32];
    bytes.extend(longs_bo(ByteOrder::Big, &location));
    bytes.resize(offset, 0);
    bytes.extend(preview);
    bytes
}

fn fuji_jpeg() -> Vec<u8> {
    std::fs::read(&scenario_paths("fuji-sequence-pair")[0]).expect("scenario frame")
}

#[test]
fn raw_raf_preview_exif() {
    let dir = tmp_dir("capture_info_raw_raf");
    let jpeg = fuji_jpeg();
    let want = capture_info(&write(&dir, "P5140001.jpg", &jpeg));
    assert!(want.sequence.is_some(), "{want:?}");
    assert!(want.time.as_ref().is_some_and(|t| t.sub_millis.is_some()));
    for padding in [0, 300] {
        let path = write(&dir, "P5140001.raf", &raf(&jpeg, padding));
        assert_eq!(capture_info(&path), want, "padding {padding}");
    }
}

/// A TIFF whose IFD0 is a Canon MakerNote with focus bracketing on, of `total`
/// shots where the camera records them.
fn canon_note_tiff(dir: &Path, order: ByteOrder, total: Option<u32>) -> Vec<u8> {
    let mut settings = vec![0; 51];
    settings[0] = 102;
    settings[50] = 1;
    let mut ifd0 = vec![(0x0001, 3, shorts_bo(order, &settings))];
    ifd0.extend(total.map(|total| (0x4053, 4, longs_bo(order, &[12, 1, total]))));
    ifd0_tiff(dir, order, ifd0)
}

/// A TIFF carrying `ifd0` and no EXIF IFD.
fn ifd0_tiff(dir: &Path, order: ByteOrder, ifd0: Vec<RawEntry>) -> Vec<u8> {
    let meta = FrameMetadata {
        byte_order: ByteOrderSpec(order),
        ifd0,
        ..FrameMetadata::default()
    };
    tiff_bytes(dir, &meta)
}

fn bmff_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let size = 8 + payload.len() as u32;
    [&size.to_be_bytes()[..], kind, payload].concat()
}

/// A CR3 reduced to its header boxes: `CMT1` to `CMT3` in Canon's `uuid` box,
/// optionally behind a `uuid` box of no interest.
fn cr3(cmts: &[Vec<u8>; 3], extra_box: bool) -> Vec<u8> {
    let mut canon = vec![
        0x85, 0xc0, 0xb6, 0x87, 0x82, 0x0f, 0x11, 0xe0, 0x81, 0x11, 0xf4, 0xce, 0x46, 0x2b, 0x6a,
        0x48,
    ];
    for (kind, blob) in [b"CMT1", b"CMT2", b"CMT3"].into_iter().zip(cmts) {
        canon.extend(bmff_box(kind, blob));
    }
    let mut moov = Vec::new();
    if extra_box {
        moov.extend(bmff_box(b"uuid", &[7; 24]));
    }
    moov.extend(bmff_box(b"uuid", &canon));
    [
        bmff_box(b"ftyp", b"crx \0\0\0\x01crx isom"),
        bmff_box(b"moov", &moov),
        bmff_box(b"mdat", &[0; 64]),
    ]
    .concat()
}

fn canon_cmts(dir: &Path, order: ByteOrder, total: Option<u32>) -> [Vec<u8>; 3] {
    let body = vec![
        (271, 2, ascii_entry("Canon")),
        (272, 2, ascii_entry("Canon EOS R5")),
    ];
    let exif = vec![date_entry(), (37521, 2, ascii_entry("25"))];
    [
        ifd0_tiff(dir, order, body),
        ifd0_tiff(dir, order, exif),
        canon_note_tiff(dir, order, total),
    ]
}

/// The body [`canon_cmts`] names.
fn canon_body() -> BodyId {
    BodyId {
        make: "Canon".to_string(),
        model: "Canon EOS R5".to_string(),
        serial: None,
    }
}

#[test]
fn raw_cr3_cmt_boxes() {
    let dir = tmp_dir("capture_info_raw_cr3");
    for (order, total, extra_box) in [
        (ByteOrder::Little, None, false),
        (ByteOrder::Big, Some(24), false),
        (ByteOrder::Little, Some(24), true),
    ] {
        let cmts = canon_cmts(&dir, order, total);
        let path = write(&dir, "IMG_0042.CR3", &cr3(&cmts, extra_box));
        let want = CaptureInfo {
            time: Some(time(Some(250))),
            file_number: Some(42),
            body: Some(canon_body()),
            sequence: Some(SequenceMark {
                kind: SequenceKind::FocusBracket,
                index: None,
                total,
            }),
            maker_note: Some(MakerNote {
                bytes: cmts[2][8..].to_vec(),
                tiff_offset: 8,
                byte_order: order,
            }),
            ..CaptureInfo::default()
        };
        assert_eq!(capture_info(&path), want, "{order:?}, {total:?}");
    }
}

/// A BMFF parser that trusts a box size would try to allocate what these claim
/// and abort the process.
#[test]
fn raw_cr3_damaged_cmt_size_stays_empty() {
    let dir = tmp_dir("capture_info_raw_cr3_damaged");
    let intact = cr3(&canon_cmts(&dir, ByteOrder::Little, None), false);
    for (kind, body) in [(b"CMT1", None), (b"CMT2", Some(canon_body()))] {
        let mut bytes = intact.clone();
        let at = position(&bytes, kind) - 4;
        bytes[at..at + 4].copy_from_slice(&1u32.to_be_bytes());
        bytes[at + 8..at + 16].copy_from_slice(&(1u64 << 62).to_be_bytes());
        let want = CaptureInfo {
            body,
            ..CaptureInfo::default()
        };
        assert_eq!(capture_info(&write(&dir, "frame.cr3", &bytes)), want);
    }
}

#[test]
fn raw_damaged_never_panics() {
    let work = tmp_dir("capture_info_raw_damaged_work");
    let frames = tmp_dir("capture_info_raw_damaged");
    let order = ByteOrder::Little;
    let tiff = with_magic(&tiff_bytes(&work, &full(order, false)), 0x4F52);
    let mut exif_past_end = tiff.clone();
    patch_entry(&mut exif_past_end, order, (34665, 4), 1, 0x00ff_0000);
    let mut note_past_end = tiff_bytes(&work, &tags(order));
    let len = MAKER_NOTE.len() as u32;
    patch_entry(&mut note_past_end, order, (37500, 7), len, 0x00ff_0000);
    let patched = |mut bytes: Vec<u8>, at: usize, value: &[u8]| {
        bytes[at..at + value.len()].copy_from_slice(value);
        bytes
    };
    let raf = raf(&fuji_jpeg(), 0);
    let cr3 = cr3(&canon_cmts(&work, order, None), false);
    let moov = position(&cr3, b"moov") - 4;
    let cmt2 = position(&cr3, b"CMT2") - 4;
    let huge_largesize = [&1u32.to_be_bytes()[..], b"moov", &[0xff; 8]].concat();

    let cases = [
        ("cut.orf", tiff[..40].to_vec()),
        ("exif.orf", exif_past_end),
        ("note.orf", with_magic(&note_past_end, 0x4F52)),
        ("offset.raf", patched(raf.clone(), 84, &[0xff; 4])),
        ("length.raf", patched(raf, 88, &[0xff; 4])),
        ("text.cr3", b"not a box file at all".to_vec()),
        ("past.cr3", patched(cr3.clone(), moov, &[0xff; 4])),
        ("large.cr3", patched(cr3.clone(), moov, &huge_largesize)),
        ("small.cr3", patched(cr3.clone(), moov, &[0, 0, 0, 4])),
        ("inner.cr3", patched(cr3, cmt2, &[0xff; 4])),
        ("empty.orf", Vec::new()),
    ];
    for (name, bytes) in &cases {
        let info = capture_info(&write(&frames, name, bytes));
        assert_eq!(info.time, None, "{name}");
        if *name == "note.orf" {
            assert_eq!(info.maker_note, None);
            assert_eq!(info.lens.as_deref(), Some("Macro 105mm F2.8"));
        }
    }

    let proposal = propose(&frames).expect("a proposal");
    assert_eq!(proposal.capture_times.len(), cases.len());
    assert!(proposal.capture_times.values().all(Option::is_none));
}

#[test]
fn raw_propose_times_header_only_frames() {
    let work = tmp_dir("capture_info_raw_propose_work");
    let frames = tmp_dir("capture_info_raw_propose");
    let taken = [41, 42, 43].map(|second| format!("2026:08:29 18:42:{second}"));
    for (number, when) in taken.iter().enumerate() {
        let mut meta = tags(ByteOrder::Little);
        meta.exif.push((36867, 2, ascii_entry(when)));
        let mut tiff = tiff_bytes(&work, &meta);
        tiff.truncate(tiff.len() - 8 * 4 * 3 * 2);
        let name = format!("P829000{number}.orf");
        write(&frames, &name, &with_magic(&tiff, 0x4F52));
    }
    let proposal = propose(&frames).expect("a proposal");
    assert_eq!(proposal.groups.len(), 1);
    let times = proposal.capture_times.values().flatten();
    let mut times: Vec<_> = times.map(|time| time.text.clone()).collect();
    times.sort();
    assert_eq!(times, taken);
}

/// The `DNGPrivateData` block a DNG converter keeps a MakerNote in.
fn private_data(mark: &[u8], original_offset: u64, note: &[u8]) -> Vec<u8> {
    let mut block = b"Adobe\0MakN".to_vec();
    block.extend((6 + note.len() as u32).to_be_bytes());
    block.extend(mark);
    block.extend((original_offset as u32).to_be_bytes());
    block.extend(note);
    block
}

#[test]
fn raw_dng_private_data_makernote() {
    let dir = tmp_dir("capture_info_raw_dng_private");
    let dng = |order, make: &str, block: Vec<u8>| {
        let meta = FrameMetadata {
            byte_order: ByteOrderSpec(order),
            ifd0: vec![(271, 2, ascii_entry(make)), (50740, 1, block)],
            exif: vec![date_entry()],
            ..FrameMetadata::default()
        };
        capture_info(&write(&dir, "frame.dng", &tiff_bytes(&dir, &meta)))
    };
    let mark = |order| match order {
        ByteOrder::Little => b"II",
        ByteOrder::Big => b"MM",
    };

    let om = capture_info(&scenario_paths("om-two-brackets-same-second")[0]);
    let om_note = om.maker_note.expect("an OM SYSTEM MakerNote");
    assert!(om.sequence.is_some() && om.focus_distance_m.is_some());

    // The host DNG of the Canon note has the other byte order than the note.
    for (order, host) in ORDERS.into_iter().zip(ORDERS.into_iter().rev()) {
        let om_mark = mark(om_note.byte_order);
        let block = private_data(om_mark, om_note.tiff_offset, &om_note.bytes);
        let info = dng(order, "OM Digital Solutions", block);
        assert_eq!(info.maker_note.as_ref(), Some(&om_note), "{order:?}");
        assert_eq!(info.sequence, om.sequence);
        assert_eq!(info.focus_distance_m, om.focus_distance_m);

        let canon = canon_note_tiff(&dir, order, Some(24));
        let block = private_data(mark(order), 8, &canon[8..]);
        let info = dng(host, "Canon", block.clone());
        let want = SequenceMark {
            kind: SequenceKind::FocusBracket,
            index: None,
            total: Some(24),
        };
        assert_eq!(info.sequence, Some(want), "{order:?}");

        for damaged in [
            block[..block.len() - 1].to_vec(),
            private_data(b"XX", 8, &canon[8..]),
        ] {
            let info = dng(host, "Canon", damaged);
            assert_eq!(info.maker_note, None, "{order:?}");
            assert!(info.time.is_some());
        }

        let mut native = full(order, false);
        native.ifd0.push((50740, 1, block));
        let tiff = tiff_bytes(&dir, &native);
        let info = capture_info(&write(&dir, "native.dng", &tiff));
        assert_eq!(info.maker_note, expected(order, &tiff).maker_note);
    }
}
