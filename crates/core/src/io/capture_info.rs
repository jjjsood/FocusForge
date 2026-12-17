// SPDX-License-Identifier: GPL-3.0-only

//! The capture signals of one frame, read from header tags alone: no pixel is
//! decoded, and a tag that is missing or damaged leaves its field empty.

use std::fs::File;
use std::ops::Range;
use std::path::Path;

use super::grouping::parse_sub_seconds;
use super::tiff::header::{self, ByteSource, IfdContext, TAG_DATE_TIME_ORIGINAL};
use super::{
    ByteOrder, CaptureTime, JPEG_EXTENSIONS, RAW_EXTENSIONS, SequenceMark, SourceMetadata,
    TagEntry, TiffHeader, has_extension, jpeg, makernote, parse_exif_datetime,
    read_source_metadata,
};

const TAG_MAKE: u16 = 271;
const TAG_MODEL: u16 = 272;
const TAG_EXPOSURE_TIME: u16 = 33434;
const TAG_F_NUMBER: u16 = 33437;
const TAG_ISO: u16 = 34855;
const TAG_FOCAL_LENGTH: u16 = 37386;
const TAG_IMAGE_NUMBER: u16 = 37393;
const TAG_SUB_SEC_TIME_ORIGINAL: u16 = 37521;
const TAG_BODY_SERIAL_NUMBER: u16 = 42033;
const TAG_LENS_MODEL: u16 = 42036;
const TAG_COMPOSITE_IMAGE: u16 = 42080;

const SHORT: u16 = 3;
const LONG: u16 = 4;
const RATIONAL: u16 = 5;

/// An RW2's preview JPEG, in IFD0.
const TAG_JPG_FROM_RAW: u16 = 0x002e;
const TAG_DNG_PRIVATE_DATA: u16 = 50740;
const PANASONIC_MAGIC: u16 = 0x0055;
/// TIFF's magic number, Olympus's two and Panasonic's.
const TIFF_MAGICS: [u16; 4] = [42, 0x4F52, 0x5352, PANASONIC_MAGIC];
/// The type of the CR3 `uuid` box that holds the `CMT` boxes.
const CANON_UUID: [u8; 16] = [
    0x85, 0xc0, 0xb6, 0x87, 0x82, 0x0f, 0x11, 0xe0, 0x81, 0x11, 0xf4, 0xce, 0x46, 0x2b, 0x6a, 0x48,
];

/// What one frame's header says about how it was captured.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CaptureInfo {
    /// `DateTimeOriginal`, with `SubSecTimeOriginal` when present.
    pub time: Option<CaptureTime>,
    /// The last four digits of the file stem's trailing digits, else
    /// `ImageNumber`.
    pub file_number: Option<u32>,
    /// `None` when the frame names neither a make nor a model.
    pub body: Option<BodyId>,
    pub lens: Option<String>,
    /// Millimetres.
    pub focal_length: Option<f32>,
    pub f_number: Option<f32>,
    /// Exposure time in seconds.
    pub exposure_s: Option<f32>,
    pub iso: Option<u32>,
    /// `CompositeImage` or the MakerNote says the camera combined several
    /// shots.
    pub composite: bool,
    /// The frame's place in a sequence the camera shot, from the MakerNote.
    pub sequence: Option<SequenceMark>,
    /// Focus distance in metres from the MakerNote; infinite when the lens
    /// was focused at infinity.
    pub focus_distance_m: Option<f32>,
    /// The vendor's MakerNote, undecoded.
    pub maker_note: Option<MakerNote>,
}

/// The camera body that took a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyId {
    /// Empty when the frame names only a model.
    pub make: String,
    /// Empty when the frame names only a make.
    pub model: String,
    pub serial: Option<String>,
}

/// A vendor MakerNote as stored, with what is needed to resolve the offsets
/// inside it, whether they count from the MakerNote or from the TIFF header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MakerNote {
    pub bytes: Vec<u8>,
    /// Where `bytes` starts, counted from the TIFF header: the start of a TIFF
    /// file, or of a JPEG's EXIF block.
    pub tiff_offset: u64,
    /// The byte order of that TIFF stream.
    pub byte_order: ByteOrder,
}

/// Header-only read of one TIFF, JPEG or RAW frame. Never fails: a frame that
/// cannot be read at all yields only what its file name says.
pub fn capture_info(path: &Path) -> CaptureInfo {
    let (metadata, maker_note) = read(path);
    let standard = decode(&metadata, path);
    let make = standard.body.as_ref().map_or("", |body| body.make.as_str());
    let signals = maker_note
        .as_ref()
        .map(|note| makernote::read(note, make))
        .unwrap_or_default();
    CaptureInfo {
        composite: standard.composite || signals.stacked,
        sequence: signals.sequence,
        focus_distance_m: signals.focus_distance_m,
        maker_note,
        ..standard
    }
}

/// What the standard tags say; the source metadata leaves the MakerNote out.
fn decode(metadata: &SourceMetadata, path: &Path) -> CaptureInfo {
    // The EXIF list holds an IFD0 `DateTimeOriginal` ahead of the sub-IFD's.
    let find = |tag: u16| {
        let mut entries = metadata.exif.iter().chain(&metadata.ifd0);
        entries.find(|entry| entry.tag == tag)
    };
    let text = |tag: u16| {
        find(tag)
            .and_then(ascii)
            .map(|text| text.trim_matches(' '))
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let rational = |tag: u16| {
        let entry = find(tag).filter(|entry| entry.field_type == RATIONAL)?;
        let word = |at: usize| {
            let bytes = entry.value.get(at..at + 4)?;
            Some(u32::from_le_bytes(bytes.try_into().ok()?))
        };
        let (num, den) = (word(0)?, word(4)?);
        (den != 0).then(|| (f64::from(num) / f64::from(den)) as f32)
    };
    let integer = |tag: u16| {
        let entry = find(tag)?;
        match entry.field_type {
            SHORT => Some(u32::from(u16::from_le_bytes(*entry.value.first_chunk()?))),
            LONG => Some(u32::from_le_bytes(*entry.value.first_chunk()?)),
            _ => None,
        }
    };

    let time = find(TAG_DATE_TIME_ORIGINAL)
        .and_then(ascii)
        .and_then(parse_exif_datetime)
        .map(|time| CaptureTime {
            sub_millis: find(TAG_SUB_SEC_TIME_ORIGINAL)
                .and_then(ascii)
                .and_then(parse_sub_seconds),
            ..time
        });
    let (make, model) = (text(TAG_MAKE), text(TAG_MODEL));
    let body = (make.is_some() || model.is_some()).then(|| BodyId {
        make: make.unwrap_or_default(),
        model: model.unwrap_or_default(),
        serial: text(TAG_BODY_SERIAL_NUMBER),
    });

    CaptureInfo {
        time,
        file_number: stem_number(path).or_else(|| integer(TAG_IMAGE_NUMBER)),
        body,
        lens: text(TAG_LENS_MODEL),
        focal_length: rational(TAG_FOCAL_LENGTH),
        f_number: rational(TAG_F_NUMBER),
        exposure_s: rational(TAG_EXPOSURE_TIME),
        iso: integer(TAG_ISO),
        composite: find(TAG_COMPOSITE_IMAGE).is_some_and(|entry| entry.field_type == SHORT)
            && matches!(integer(TAG_COMPOSITE_IMAGE), Some(2 | 3)),
        sequence: None,
        focus_distance_m: None,
        maker_note: None,
    }
}

/// An ASCII value up to its first NUL.
fn ascii(entry: &TagEntry) -> Option<&str> {
    std::str::from_utf8(entry.value.split(|&byte| byte == 0).next()?).ok()
}

/// The last four digits of the file stem's trailing digit run, or all of a
/// shorter run: a camera's counter, whatever precedes it in the name.
fn stem_number(path: &Path) -> Option<u32> {
    let stem = path.file_stem()?.as_encoded_bytes();
    let trailing = stem.iter().rev().take_while(|byte| byte.is_ascii_digit());
    let digits = &stem[stem.len() - trailing.take(4).count()..];
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// The standard tags and the MakerNote of one frame.
type FrameTags = (SourceMetadata, Option<MakerNote>);

fn read(path: &Path) -> FrameTags {
    if has_extension(path, RAW_EXTENSIONS) {
        return read_raw(path);
    }
    if has_extension(path, JPEG_EXTENSIONS) {
        return match jpeg::read_exif(path) {
            Ok(Some(blob)) => from_exif(&blob, path),
            _ => FrameTags::default(),
        };
    }
    let maker_note = TiffHeader::open(path).ok().and_then(|tiff| {
        let file = File::open(path).ok()?;
        walked_maker_note(&file, tiff.byte_order, tiff.ifd_offset, path)
    });
    (read_source_metadata(path), maker_note)
}

/// The MakerNote of the EXIF sub-IFD behind the IFD0 at `ifd0`.
fn walked_maker_note(
    file: &File,
    byte_order: ByteOrder,
    ifd0: u64,
    path: &Path,
) -> Option<MakerNote> {
    let (bytes, tiff_offset) = header::read_maker_note(file, byte_order, ifd0, path)?;
    Some(MakerNote {
        bytes,
        tiff_offset,
        byte_order,
    })
}

/// The tags of a JPEG's EXIF block.
fn from_exif(blob: &[u8], path: &Path) -> FrameTags {
    let maker_note =
        header::exif_maker_note(blob).map(|(byte_order, (bytes, tiff_offset))| MakerNote {
            bytes,
            tiff_offset,
            byte_order,
        });
    (header::read_exif_metadata(blob, path), maker_note)
}

/// A RAW frame, read from its container without opening a decoder; the decoder
/// supplies the standard tags only where the container yields no EXIF data, and
/// never for a CR3: its box parser aborts on a damaged size.
fn read_raw(path: &Path) -> FrameTags {
    let cr3 = has_extension(path, &["cr3"]);
    let walked = File::open(path).ok().and_then(|file| {
        if let Some(tiff) = tiff_header(&file) {
            Some(read_raw_tiff(&file, tiff, path))
        } else if cr3 {
            read_cr3(&file, path)
        } else if has_extension(path, &["raf"]) {
            read_raf(&file, path)
        } else {
            None
        }
    });
    let (mut metadata, maker_note) = walked.unwrap_or_default();
    if metadata.exif.is_empty() && !cr3 {
        append(&mut metadata, read_source_metadata(path));
    }
    (metadata, maker_note)
}

/// Adds `more` behind the tags already read: the first entry of a tag wins.
fn append(metadata: &mut SourceMetadata, more: SourceMetadata) {
    metadata.ifd0.extend(more.ifd0);
    metadata.exif.extend(more.exif);
}

/// The byte order, magic number and IFD0 offset of a TIFF-shaped file.
fn tiff_header(file: &File) -> Option<(ByteOrder, u16, u64)> {
    let head = file.read_at(0, 8).ok()?;
    let (byte_order, ifd0) = header::blob_ifd0(&head)?;
    let magic = byte_order.u16_at(&head[2..4])?;
    TIFF_MAGICS
        .contains(&magic)
        .then_some((byte_order, magic, ifd0))
}

fn read_raw_tiff(
    file: &File,
    (byte_order, magic, ifd0): (ByteOrder, u16, u64),
    path: &Path,
) -> FrameTags {
    let mut metadata = header::read_tiff_metadata(file, byte_order, ifd0, path);
    let mut maker_note = walked_maker_note(file, byte_order, ifd0, path);
    let entries = header::read_ifd(file, byte_order, ifd0, path).unwrap_or_default();
    let entry = |tag: u16| entries.iter().find(|entry| entry.tag == tag);

    // An RW2 keeps its MakerNote and part of its EXIF in the preview JPEG.
    if magic == PANASONIC_MAGIC
        && let Some(preview) = entry(TAG_JPG_FROM_RAW)
        && let Some(offset) = byte_order.u32_at(&preview.payload)
        && let Some(blob) = preview_exif(file, offset.into(), preview.count.into(), path)
    {
        let (more, note) = from_exif(&blob, path);
        append(&mut metadata, more);
        maker_note = maker_note.or(note);
    }

    let maker_note = maker_note.or_else(|| {
        let ctx = IfdContext {
            source: file,
            byte_order,
            file_size: file.len(),
            path,
        };
        private_maker_note(&ctx.resolve_bytes(entry(TAG_DNG_PRIVATE_DATA)?).ok()?)
    });
    (metadata, maker_note)
}

/// The MakerNote a DNG converter keeps in `DNGPrivateData`: `Adobe\0MakN`, the
/// block's length, the source file's byte-order mark, the offset the note had
/// there, then the note.
fn private_maker_note(data: &[u8]) -> Option<MakerNote> {
    let rest = data.strip_prefix(b"Adobe\0MakN")?;
    let (length, rest) = rest.split_first_chunk()?;
    let block = rest.get(..usize::try_from(u32::from_be_bytes(*length)).ok()?)?;
    let (mark, block) = block.split_first_chunk()?;
    let (offset, note) = block.split_first_chunk()?;
    let byte_order = match mark {
        b"II" => ByteOrder::Little,
        b"MM" => ByteOrder::Big,
        _ => return None,
    };
    Some(MakerNote {
        bytes: note.to_vec(),
        tiff_offset: u32::from_be_bytes(*offset).into(),
        byte_order,
    })
}

/// The EXIF block of the preview JPEG at `offset`; `None` when the preview
/// reaches outside the file, is damaged or carries none.
fn preview_exif(file: &File, offset: u64, length: u64, path: &Path) -> Option<Vec<u8>> {
    if offset.checked_add(length)? > file.len() {
        return None;
    }
    let preview = file.read_at(offset, usize::try_from(length).ok()?).ok()?;
    jpeg::read_exif_bytes(&preview, path).ok()?
}

/// A RAF header names its preview JPEG's offset and length, big-endian, at
/// bytes 84 and 88.
fn read_raf(file: &File, path: &Path) -> Option<FrameTags> {
    let location = file.read_at(84, 8).ok()?;
    let (offset, length) = location.split_first_chunk()?;
    let offset = u32::from_be_bytes(*offset);
    let length = u32::from_be_bytes(*length.first_chunk()?);
    let blob = preview_exif(file, offset.into(), length.into(), path)?;
    Some(from_exif(&blob, path))
}

/// The ISO base media file boxes that fill `range` of `file`: each one's type
/// and payload. A size that does not fit ends the walk.
fn boxes(file: &File, range: Range<u64>) -> impl Iterator<Item = ([u8; 4], Range<u64>)> {
    let Range { start: mut at, end } = range;
    std::iter::from_fn(move || {
        if at >= end {
            return None;
        }
        let head = file.read_at(at, 8).ok()?;
        let (size, kind) = head.split_first_chunk()?;
        let kind = *kind.first_chunk()?;
        let (size, header_len) = match u32::from_be_bytes(*size) {
            0 => (end - at, 8),
            1 => {
                let large = file.read_at(at + 8, 8).ok()?;
                (u64::from_be_bytes(*large.first_chunk()?), 16)
            }
            size => (u64::from(size), 8),
        };
        if size < header_len || size > end - at {
            return None;
        }
        let payload = at + header_len..at + size;
        at += size;
        Some((kind, payload))
    })
}

/// A CR3's `CMT1` (IFD0), `CMT2` (EXIF) and `CMT3` (MakerNote) boxes, each a
/// TIFF of its own, inside Canon's `uuid` box in `moov`.
fn read_cr3(file: &File, path: &Path) -> Option<FrameTags> {
    let (_, moov) = boxes(file, 0..file.len()).find(|(kind, _)| kind == b"moov")?;
    let (_, canon) = boxes(file, moov).find(|(kind, payload)| {
        kind == b"uuid"
            && file
                .read_at(payload.start, CANON_UUID.len())
                .is_ok_and(|id| *id == CANON_UUID)
    })?;

    let mut cmts: [Vec<u8>; 3] = Default::default();
    for (kind, payload) in boxes(file, canon.start + CANON_UUID.len() as u64..canon.end) {
        let index = match &kind {
            b"CMT1" => 0,
            b"CMT2" => 1,
            b"CMT3" => 2,
            _ => continue,
        };
        let length = usize::try_from(payload.end - payload.start).ok()?;
        cmts[index] = file.read_at(payload.start, length).ok()?.into_owned();
    }
    let [cmt1, cmt2, cmt3] = cmts;

    let mut metadata = header::read_exif_metadata(&cmt1, path);
    metadata.exif.extend(header::read_exif_tags(&cmt2, path));
    // The MakerNote parser reads its IFD at `tiff_offset`.
    let maker_note = header::blob_ifd0(&cmt3).and_then(|(byte_order, ifd0)| {
        Some(MakerNote {
            bytes: cmt3.get(usize::try_from(ifd0).ok()?..)?.to_vec(),
            tiff_offset: ifd0,
            byte_order,
        })
    });
    Some((metadata, maker_note))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(tag: u16, field_type: u16, value: &[u8]) -> TagEntry {
        TagEntry {
            tag,
            field_type,
            count: 1,
            value: value.to_vec(),
        }
    }

    fn decoded(name: &str, exif: Vec<TagEntry>) -> CaptureInfo {
        let metadata = SourceMetadata {
            exif,
            ..Default::default()
        };
        decode(&metadata, Path::new(name))
    }

    fn rational(tag: u16, num: u32, den: u32) -> TagEntry {
        let value = [num.to_le_bytes(), den.to_le_bytes()].concat();
        entry(tag, RATIONAL, &value)
    }

    #[test]
    fn sub_seconds() {
        let sub_millis = |text: Option<&str>| {
            let mut exif = vec![entry(36867, 2, b"2026:08:29 18:42:41\0")];
            exif.extend(text.map(|text| entry(37521, 2, text.as_bytes())));
            let time = decoded("a.tif", exif).time.expect("a capture time");
            assert_eq!(time.text, "2026:08:29 18:42:41");
            assert_eq!(time.epoch_seconds, 1_788_028_961);
            time.sub_millis
        };
        for (text, expected) in [
            ("5\0", Some(500)),
            ("05\0", Some(50)),
            ("123\0", Some(123)),
            ("1234\0", Some(123)),
            ("007", Some(7)),
            ("5   \0", Some(500)),
            ("12\0\0\0", Some(120)),
            ("1a\0", None),
            (" 5\0", None),
            ("   \0", None),
            ("\0", None),
        ] {
            assert_eq!(sub_millis(Some(text)), expected, "{text:?}");
        }
        assert_eq!(sub_millis(None), None);
    }

    #[test]
    fn composite_image() {
        let composite = |entries: Vec<TagEntry>| decoded("a.tif", entries).composite;
        for (value, expected) in [(0u16, false), (1, false), (2, true), (3, true), (4, false)] {
            let tag = entry(42080, SHORT, &value.to_le_bytes());
            assert_eq!(composite(vec![tag]), expected, "value {value}");
        }
        assert!(!composite(Vec::new()), "no tag");
        let long = entry(42080, LONG, &2u32.to_le_bytes());
        assert!(!composite(vec![long]), "wrong field type");
        assert!(!composite(vec![entry(42080, SHORT, &[])]), "no value");
    }

    #[test]
    fn file_number() {
        let image_number = || vec![entry(37393, LONG, &123_456u32.to_le_bytes())];
        for (name, expected) in [
            ("P8299999.ORF", 9999),
            ("IMG_0007.jpg", 7),
            ("shot12.tif", 12),
            ("2026-stack/P1010001.tif", 1),
        ] {
            assert_eq!(
                decoded(name, image_number()).file_number,
                Some(expected),
                "{name}"
            );
        }
        assert_eq!(
            decoded("result.tif", image_number()).file_number,
            Some(123_456)
        );
        let short = vec![entry(37393, SHORT, &41u16.to_le_bytes())];
        assert_eq!(decoded("7-result.tif", short).file_number, Some(41));
        assert_eq!(decoded("result.tif", Vec::new()).file_number, None);
    }

    #[test]
    fn rationals_and_iso() {
        let info = decoded(
            "a.tif",
            vec![
                rational(33434, 1, 250),
                rational(33437, 28, 10),
                rational(37386, 105, 1),
                entry(34855, SHORT, &[0x90, 0x01, 0x20, 0x03]),
            ],
        );
        assert_eq!(info.exposure_s, Some(0.004));
        assert_eq!(info.f_number, Some(2.8));
        assert_eq!(info.focal_length, Some(105.0));
        assert_eq!(info.iso, Some(400), "the first of two values");

        let long = decoded("a.tif", vec![entry(34855, LONG, &80_000u32.to_le_bytes())]);
        assert_eq!(long.iso, Some(80_000));

        let broken = decoded(
            "a.tif",
            vec![
                rational(33434, 1, 0),
                entry(33437, RATIONAL, &[1, 0, 0, 0]),
                entry(37386, LONG, &105u32.to_le_bytes()),
                entry(34855, 2, b"400\0"),
            ],
        );
        assert_eq!(broken, CaptureInfo::default());
    }
}
