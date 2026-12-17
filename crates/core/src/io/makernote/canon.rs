// SPDX-License-Identifier: GPL-3.0-only

//! Canon: an IFD with no header, in the byte order of the surrounding TIFF
//! stream, offsets counted from its header. The settings are arrays whose
//! element 0 is their length.

use super::{InTiff, MakerSignals, SequenceKind, SequenceMark, context, ints};
use crate::io::MakerNote;
use crate::io::tiff::header::read_ifd;

const TAG_CAMERA_SETTINGS: u16 = 0x0001;
const TAG_SHOT_INFO: u16 = 0x0004;
const TAG_FOCUS_BRACKETING_INFO: u16 = 0x4053;

/// `SHORT` and `SSHORT`.
const WORDS: [u16; 2] = [3, 8];
/// `LONG` and `SLONG`.
const LONGS: [u16; 2] = [4, 9];

pub(super) fn read(note: &MakerNote) -> MakerSignals {
    let source = InTiff::new(note);
    let ctx = context(&source, note.byte_order);
    let entries = read_ifd(&source, ctx.byte_order, note.tiff_offset, ctx.path).unwrap_or_default();
    let array = |tag, types: [u16; 2]| {
        types
            .into_iter()
            .find_map(|field_type| ints(&ctx, &entries, tag, field_type))
            .unwrap_or_default()
    };
    let settings = array(TAG_CAMERA_SETTINGS, WORDS);
    let bracketing = array(TAG_FOCUS_BRACKETING_INFO, LONGS);

    MakerSignals {
        sequence: sequence(&settings, &bracketing),
        focus_distance_m: focus_distance(&array(TAG_SHOT_INFO, WORDS)),
        stacked: false,
    }
}

/// `CameraSettings` holds `ContinuousDrive` at 5 and `FocusBracketing` at 50;
/// `FocusBracketingInfo` holds on/off at 1 and the image count at 2.
fn sequence(settings: &[u64], bracketing: &[u64]) -> Option<SequenceMark> {
    let (kind, total) = if settings.get(50) == Some(&1) || bracketing.get(1) == Some(&1) {
        // The count is signed, widened here as unsigned: a negative one
        // does not fit `i32`.
        let total = bracketing
            .get(2)
            .and_then(|&count| i32::try_from(count).ok())
            .and_then(|count| u32::try_from(count).ok())
            .filter(|&count| count > 0);
        (SequenceKind::FocusBracket, total)
    } else if matches!(settings.get(5), Some(1 | 3 | 4 | 5 | 8 | 10)) {
        (SequenceKind::Burst, None)
    } else {
        return None;
    };
    Some(SequenceMark {
        kind,
        index: None,
        total,
    })
}

/// `ShotInfo` holds `FocusDistanceUpper` at 19, in centimetres: all ones at
/// infinity, zero when unknown.
fn focus_distance(shot_info: &[u64]) -> Option<f32> {
    match *shot_info.get(19)? {
        0 => None,
        0xffff => Some(f32::INFINITY),
        cm => Some(cm as f32 / 100.0),
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_ifd::{Entry, ORDERS, ifd, signals};
    use super::super::{MakerSignals, SequenceKind, SequenceMark};
    use crate::io::ByteOrder;
    use crate::io::test_frames::{longs_bo, shorts_bo};

    const MAKE: &str = "Canon";
    const SHORT: u16 = 3;
    const SSHORT: u16 = 8;
    const LONG: u16 = 4;
    const SLONG: u16 = 9;

    /// `len` words of `field_type`, zero but for the length word and `set`.
    fn words(
        order: ByteOrder,
        tag: u16,
        field_type: u16,
        len: usize,
        set: &[(usize, u16)],
    ) -> Entry {
        let mut values = vec![0; len];
        values[0] = 2 * len as u16;
        for &(at, value) in set {
            values[at] = value;
        }
        (tag, field_type, len as u32, shorts_bo(order, &values))
    }

    fn settings(order: ByteOrder, drive: u16, bracketing: u16) -> Entry {
        words(order, 0x0001, SHORT, 51, &[(5, drive), (50, bracketing)])
    }

    fn shot_info(order: ByteOrder, distance_cm: u16) -> Entry {
        words(order, 0x0004, SHORT, 34, &[(19, distance_cm)])
    }

    fn bracketing_info(order: ByteOrder, on: u32, count: u32) -> Entry {
        (0x4053, SLONG, 3, longs_bo(order, &[12, on, count]))
    }

    fn mark(kind: SequenceKind, total: Option<u32>) -> Option<SequenceMark> {
        Some(SequenceMark {
            kind,
            index: None,
            total,
        })
    }

    fn bracket(total: Option<u32>) -> Option<SequenceMark> {
        mark(SequenceKind::FocusBracket, total)
    }

    /// A focus bracket of 15 shots, focused at 1.23 m.
    fn full(order: ByteOrder, tiff_offset: u64) -> Vec<u8> {
        let entries = [
            settings(order, 0, 1),
            shot_info(order, 123),
            bracketing_info(order, 1, 15),
        ];
        ifd(order, tiff_offset as usize, &entries)
    }

    fn intact() -> MakerSignals {
        MakerSignals {
            sequence: bracket(Some(15)),
            focus_distance_m: Some(1.23),
            stacked: false,
        }
    }

    /// The signals of the entries, which must not depend on where in its TIFF
    /// stream the note sits.
    fn decode(order: ByteOrder, entries: &[Entry]) -> MakerSignals {
        let at = |tiff_offset: u64| {
            let note = ifd(order, tiff_offset as usize, entries);
            signals(&note, MAKE, tiff_offset, order)
        };
        let decoded = at(0);
        assert_eq!(at(1000), decoded, "{order:?}");
        decoded
    }

    #[test]
    fn focus_bracket() {
        for order in ORDERS {
            let sequence = |entries: &[Entry]| decode(order, entries).sequence;
            assert_eq!(sequence(&[settings(order, 0, 1)]), bracket(None));
            assert_eq!(
                sequence(&[bracketing_info(order, 1, 15)]),
                bracket(Some(15))
            );
            let both = [settings(order, 5, 1), bracketing_info(order, 1, 15)];
            assert_eq!(sequence(&both), bracket(Some(15)), "over a drive mode");
            for count in [0, u32::MAX] {
                let info = bracketing_info(order, 1, count);
                assert_eq!(sequence(&[info]), bracket(None), "count {count}");
            }
            let off = [settings(order, 0, 0), bracketing_info(order, 0, 15)];
            assert_eq!(sequence(&off), None);
        }
    }

    #[test]
    fn continuous_drive() {
        for order in ORDERS {
            let sequence = |drive| decode(order, &[settings(order, drive, 0)]).sequence;
            for drive in [1, 3, 4, 5, 8, 10] {
                let burst = mark(SequenceKind::Burst, None);
                assert_eq!(sequence(drive), burst, "drive {drive}");
            }
            for drive in [0, 2, 6, 9] {
                assert_eq!(sequence(drive), None, "drive {drive}");
            }
        }
    }

    #[test]
    fn focus_distance() {
        for order in ORDERS {
            for (cm, metres) in [(123, Some(1.23)), (0, None), (65535, Some(f32::INFINITY))] {
                let decoded = decode(order, &[shot_info(order, cm)]);
                assert_eq!(decoded.focus_distance_m, metres, "{cm} cm");
            }
        }
    }

    #[test]
    fn signed_and_unsigned_field_types() {
        for order in ORDERS {
            let as_type = |mut entry: Entry, field_type| {
                entry.1 = field_type;
                entry
            };
            let entries = [
                as_type(settings(order, 0, 1), SSHORT),
                as_type(shot_info(order, 123), SSHORT),
                as_type(bracketing_info(order, 1, 15), LONG),
            ];
            assert_eq!(decode(order, &entries), intact());
        }
    }

    #[test]
    fn values_count_from_the_tiff_header() {
        for order in ORDERS {
            for at in [0, 1000] {
                let note = full(order, at);
                assert_eq!(signals(&note, MAKE, at, order), intact(), "at {at}");
                let shifted = signals(&note, MAKE, at + 2, order);
                assert_eq!(shifted, MakerSignals::default(), "at {at}");
            }
        }
    }

    #[test]
    fn every_truncation() {
        for order in ORDERS {
            let note = full(order, 1000);
            assert_eq!(signals(&note, MAKE, 1000, order), intact());
            for len in 0..note.len() {
                let cut = signals(&note[..len], MAKE, 1000, order);
                // The total is the note's last value, so every cut loses it.
                assert!(
                    cut.sequence.is_none_or(|s| Some(s) == bracket(None)),
                    "{len}: {cut:?}"
                );
                assert!(
                    cut.focus_distance_m.is_none_or(|d| d == 1.23),
                    "{len}: {cut:?}"
                );
            }
        }
    }

    #[test]
    fn damage_leaves_the_signals_it_hits_empty() {
        for order in ORDERS {
            let note = full(order, 1000);
            let no_distance = MakerSignals {
                focus_distance_m: None,
                ..intact()
            };
            let no_total = MakerSignals {
                sequence: bracket(None),
                ..intact()
            };
            // Each entry's value offset, before the note and past its end.
            // `CameraSettings` lost, `FocusBracketingInfo` still says bracket.
            for (entry, want) in [intact(), no_distance, no_total].iter().enumerate() {
                let offset_at = 2 + 12 * entry + 8;
                for to in [4, 999, 1000 + note.len() as u32, u32::MAX] {
                    let mut broken = note.clone();
                    broken[offset_at..offset_at + 4].copy_from_slice(&longs_bo(order, &[to]));
                    let got = signals(&broken, MAKE, 1000, order);
                    assert_eq!(&got, want, "entry {entry} at {to}");
                }
            }

            // An entry count past the end.
            let mut broken = note.clone();
            broken[..2].fill(0xff);
            assert_eq!(signals(&broken, MAKE, 1000, order), MakerSignals::default());

            // Arrays that end before the words read from them.
            let short = [
                words(order, 0x0001, SHORT, 20, &[]),
                words(order, 0x0004, SHORT, 19, &[]),
                (0x4053, SLONG, 1, longs_bo(order, &[4])),
            ];
            assert_eq!(decode(order, &short), MakerSignals::default());
        }
    }

    #[test]
    fn only_a_headerless_note_of_a_canon_frame() {
        for order in ORDERS {
            let note = full(order, 1000);
            let of = |make| signals(&note, make, 1000, order);
            assert_eq!(of("Canon"), intact());
            for make in ["Nikon", "NIKON CORPORATION", ""] {
                assert_eq!(of(make), MakerSignals::default(), "{make}");
            }

            let mut headed = b"Nikon\0\0\0".to_vec();
            headed.extend(&note);
            assert_eq!(signals(&headed, MAKE, 1000, order), MakerSignals::default());
        }
    }
}
