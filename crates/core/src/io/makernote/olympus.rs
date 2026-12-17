// SPDX-License-Identifier: GPL-3.0-only

//! Olympus and OM System: an IFD behind a header with its own byte-order mark,
//! offsets counted from the start of the MakerNote.

use super::{MakerSignals, SequenceKind, SequenceMark, context, ints, value};
use crate::io::ByteOrder;
use crate::io::tiff::header::{IfdContext, RawEntry, read_ifd};

const TAG_CAMERA_SETTINGS: u16 = 0x2020;
const TAG_FOCUS_INFO: u16 = 0x2050;
const TAG_DRIVE_MODE: u16 = 0x0600;
const TAG_STACKED_IMAGE: u16 = 0x0804;
const TAG_FOCUS_DISTANCE: u16 = 0x0305;

const SHORT: u16 = 3;
const LONG: u16 = 4;
const RATIONAL: u16 = 5;

type Note<'a> = IfdContext<'a, &'a [u8]>;

/// Reads the signals of `note`, whose byte-order mark sits at `mark_at` and
/// whose main IFD follows four bytes later.
pub(super) fn read(note: &[u8], mark_at: usize) -> MakerSignals {
    let byte_order = match note.get(mark_at..mark_at + 2) {
        Some(b"II") => ByteOrder::Little,
        Some(b"MM") => ByteOrder::Big,
        _ => return MakerSignals::default(),
    };
    let ctx = context(&note, byte_order);
    let ifd = |offset| read_ifd(ctx.source, byte_order, offset, ctx.path).ok();
    let main = ifd(mark_at as u64 + 4).unwrap_or_default();
    // `13` is the `IFD` field type, which has no entry in the size table.
    let sub = |tag| {
        let pointer = main
            .iter()
            .find(|entry| entry.tag == tag && matches!(entry.field_type, 4 | 7 | 13))?;
        ifd(u64::from(byte_order.u32_at(&pointer.payload)?))
    };
    let settings = sub(TAG_CAMERA_SETTINGS).unwrap_or_default();

    MakerSignals {
        sequence: drive_mode(&ctx, &settings),
        stacked: stacked(&ctx, &settings),
        focus_distance_m: focus_distance(&ctx, &sub(TAG_FOCUS_INFO).unwrap_or_default()),
    }
}

/// `FocusDistance` is a rational whose numerator is in millimetres: all ones
/// at infinity, zero when unknown.
fn focus_distance(ctx: &Note<'_>, focus: &[RawEntry]) -> Option<f32> {
    let (_, bytes) = value(ctx, focus, TAG_FOCUS_DISTANCE, RATIONAL)?;
    match ctx.byte_order.u32_at(&bytes)? {
        0 => None,
        u32::MAX => Some(f32::INFINITY),
        mm => Some(mm as f32 / 1000.0),
    }
}

/// `StackedImage` is two values; `9 N` marks a focus stack of N shots.
fn stacked(ctx: &Note<'_>, settings: &[RawEntry]) -> bool {
    value(ctx, settings, TAG_STACKED_IMAGE, LONG)
        .is_some_and(|(entry, bytes)| entry.count == 2 && ctx.byte_order.u32_at(&bytes) == Some(9))
}

/// `DriveMode` is `[mode, shot, mode bits, -, shutter, shooting mode]`.
fn drive_mode(ctx: &Note<'_>, settings: &[RawEntry]) -> Option<SequenceMark> {
    let values = ints(ctx, settings, TAG_DRIVE_MODE, SHORT)?;
    let (&mode, &shot) = (values.first()?, values.get(1)?);
    let bits = values.get(2).copied().unwrap_or(0);
    if shot == 0 {
        return None;
    }
    let kind = match mode {
        5 if bits & 0x40 != 0 => SequenceKind::FocusBracket,
        2..=5 => SequenceKind::ExposureBracket,
        // The ProCapture shooting modes; every other continuous mode is a burst.
        1 => match values.get(5) {
            Some(0x41 | 0x42 | 0x43 | 0x48 | 0x49) => SequenceKind::ProCapture,
            _ => SequenceKind::Burst,
        },
        _ => return None,
    };
    Some(SequenceMark {
        kind,
        index: Some(u32::try_from(shot).ok()?),
        total: None,
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_ifd::{self, Entry, ORDERS, ifd, mark};
    use super::*;
    use crate::io::test_frames::{longs_bo, rational_bo, shorts_bo};

    const OLYMPUS: &[u8] = b"OLYMPUS\0";
    const OM: &[u8] = b"OM SYSTEM\0\0\0";
    const HEADERS: [&[u8]; 2] = [OLYMPUS, OM];

    /// The `IFD` field type newer bodies give their sub-IFD pointers.
    const IFD: u16 = 13;

    fn drive(order: ByteOrder, values: &[u16]) -> Entry {
        let bytes = shorts_bo(order, values);
        (0x0600, SHORT, values.len() as u32, bytes)
    }

    fn stacked(order: ByteOrder, values: [u32; 2]) -> Entry {
        (0x0804, LONG, 2, longs_bo(order, &values))
    }

    fn distance(order: ByteOrder, mm: u32) -> Entry {
        (0x0305, RATIONAL, 1, rational_bo(order, mm, 1))
    }

    /// A MakerNote with the given sub-IFDs, FocusInfo stored ahead of
    /// CameraSettings.
    fn build(
        header: &[u8],
        order: ByteOrder,
        pointer_type: u16,
        settings: &[Entry],
        focus: &[Entry],
    ) -> Vec<u8> {
        let mut note = header.to_vec();
        note.extend(order.tag().as_bytes());
        note.extend(shorts_bo(order, &[3]));
        let main_at = note.len();
        let focus_at = main_at + 2 + 12 * 2 + 4;
        let focus = ifd(order, focus_at, focus);
        let settings_at = focus_at + focus.len();
        let pointer = |tag, at: usize| (tag, pointer_type, 1, longs_bo(order, &[at as u32]));
        note.extend(ifd(
            order,
            main_at,
            &[
                pointer(TAG_CAMERA_SETTINGS, settings_at),
                pointer(TAG_FOCUS_INFO, focus_at),
            ],
        ));
        note.extend(focus);
        note.extend(ifd(order, settings_at, settings));
        note
    }

    /// Through the dispatching `read`, so that the header match is under test.
    fn signals(bytes: &[u8]) -> MakerSignals {
        test_ifd::signals(bytes, "", 0, ByteOrder::Little)
    }

    /// Shot 7 of a focus bracket, stacked from 15, focused at 1.234 m.
    fn full(header: &[u8], order: ByteOrder, pointer_type: u16) -> Vec<u8> {
        build(
            header,
            order,
            pointer_type,
            &[
                drive(order, &[5, 7, 0x40, 0, 4, 0]),
                stacked(order, [9, 15]),
            ],
            &[distance(order, 1234)],
        )
    }

    fn intact() -> MakerSignals {
        MakerSignals {
            sequence: mark(SequenceKind::FocusBracket, 7),
            focus_distance_m: Some(1.234),
            stacked: true,
        }
    }

    #[test]
    fn focus_bracket_shot() {
        for header in HEADERS {
            for order in ORDERS {
                let note = full(header, order, IFD);
                assert_eq!(
                    signals(&note).sequence,
                    mark(SequenceKind::FocusBracket, 7),
                    "{header:?} {order:?}"
                );
            }
        }
    }

    #[test]
    fn drive_mode_classes() {
        use SequenceKind::{Burst, ExposureBracket, FocusBracket, ProCapture};
        for order in ORDERS {
            let sequence = |values: &[u16]| {
                signals(&build(OLYMPUS, order, LONG, &[drive(order, values)], &[])).sequence
            };
            let shooting = |code| sequence(&[1, 4, 0, 0, 0, code]);
            for code in [
                0x02, 0x03, 0x07, 0x12, 0x13, 0x17, 0x22, 0x23, 0x27, 0x28, 0x29,
            ] {
                assert_eq!(shooting(code), mark(Burst, 4), "code {code:#x}");
            }
            for code in [0x41, 0x42, 0x43, 0x48, 0x49] {
                assert_eq!(shooting(code), mark(ProCapture, 4), "code {code:#x}");
            }
            assert_eq!(shooting(0x01), mark(Burst, 4), "any other code");
            assert_eq!(sequence(&[1, 4]), mark(Burst, 4), "two values, inline");

            for (values, kind) in [
                ([5, 4, 0x01, 0, 0, 0], ExposureBracket),
                ([5, 4, 0x10, 0, 0, 0], ExposureBracket),
                ([5, 4, 0x41, 0, 0, 0], FocusBracket),
                ([2, 4, 0, 0, 0, 0], ExposureBracket),
                ([3, 4, 0, 0, 0, 0x49], ExposureBracket),
                ([4, 4, 0x40, 0, 0, 0], ExposureBracket),
            ] {
                assert_eq!(sequence(&values), mark(kind, 4), "{values:?}");
            }

            let none: [&[u16]; 6] = [
                &[0, 4, 0, 0, 0, 0x49],
                &[6, 4, 0x40, 0, 0, 0],
                &[5, 0, 0x40, 0, 0, 0],
                &[1, 0, 0, 0, 0, 0x03],
                &[5],
                &[],
            ];
            for values in none {
                assert_eq!(sequence(values), None, "{values:?}");
            }
        }
    }

    #[test]
    fn stacked_image() {
        for header in HEADERS {
            for order in ORDERS {
                for (values, expected) in [([9, 15], true), ([0, 0], false), ([5, 3], false)] {
                    let note = build(header, order, IFD, &[stacked(order, values)], &[]);
                    assert_eq!(signals(&note).stacked, expected, "{values:?}");
                }
            }
        }
    }

    #[test]
    fn focus_distance() {
        for header in HEADERS {
            for order in ORDERS {
                for (mm, expected) in [
                    (1234, Some(1.234)),
                    (u32::MAX, Some(f32::INFINITY)),
                    (0, None),
                ] {
                    let note = build(header, order, IFD, &[], &[distance(order, mm)]);
                    assert_eq!(signals(&note).focus_distance_m, expected, "{mm} mm");
                }
            }
        }
    }

    /// Where the entry `(tag, field_type)` starts.
    fn entry_at(note: &[u8], order: ByteOrder, tag: u16, field_type: u16) -> usize {
        let start = shorts_bo(order, &[tag, field_type]);
        note.windows(4)
            .position(|window| window == start)
            .expect("entry present")
    }

    /// `note` with the value word of the pointer `tag` replaced.
    fn repoint(note: &[u8], order: ByteOrder, tag: u16, to: u32) -> Vec<u8> {
        let mut note = note.to_vec();
        let at = entry_at(&note, order, tag, IFD) + 8;
        note[at..at + 4].copy_from_slice(&longs_bo(order, &[to]));
        note
    }

    #[test]
    fn pointer_field_types() {
        for order in ORDERS {
            for pointer_type in [LONG, 7, IFD] {
                let note = full(OM, order, pointer_type);
                assert_eq!(signals(&note), intact(), "type {pointer_type}");
            }
            let note = full(OM, order, SHORT);
            assert_eq!(signals(&note), MakerSignals::default());
        }
    }

    #[test]
    fn every_truncation() {
        for order in ORDERS {
            let note = full(OM, order, IFD);
            let whole = intact();
            assert_eq!(signals(&note), whole);
            for len in 0..note.len() {
                let cut = signals(&note[..len]);
                assert!(cut.sequence.is_none_or(|s| Some(s) == whole.sequence));
                assert!(
                    cut.focus_distance_m
                        .is_none_or(|d| Some(d) == whole.focus_distance_m)
                );
            }
            // The header alone says nothing.
            assert_eq!(signals(&note[..16]), MakerSignals::default());
        }
    }

    #[test]
    fn damaged_sub_ifd_leaves_the_other_intact() {
        for order in ORDERS {
            let note = full(OM, order, IFD);
            let main_ifd = 16;
            let no_focus = MakerSignals {
                focus_distance_m: None,
                ..intact()
            };
            let no_settings = MakerSignals {
                sequence: None,
                stacked: false,
                ..intact()
            };
            // Past the end, and back at the main IFD, which holds neither tag.
            for to in [0x00ff_ffff, u32::MAX, main_ifd] {
                let broken = repoint(&note, order, TAG_FOCUS_INFO, to);
                assert_eq!(signals(&broken), no_focus, "FocusInfo at {to}");
                let broken = repoint(&note, order, TAG_CAMERA_SETTINGS, to);
                assert_eq!(signals(&broken), no_settings, "CameraSettings at {to}");
            }

            // An entry count the slice cannot hold.
            let mut broken = note.clone();
            broken[main_ifd as usize..][..2].fill(0xff);
            assert_eq!(signals(&broken), MakerSignals::default());
            let focus_ifd = entry_at(&note, order, 0x0305, RATIONAL) - 2;
            let mut broken = note.clone();
            broken[focus_ifd..][..2].fill(0xff);
            assert_eq!(signals(&broken), no_focus);

            let wrong_type = build(
                OM,
                order,
                IFD,
                &[(0x0600, LONG, 2, vec![5; 8]), stacked(order, [9, 15])],
                &[distance(order, 1234)],
            );
            let want = MakerSignals {
                sequence: None,
                ..intact()
            };
            assert_eq!(signals(&wrong_type), want, "DriveMode as LONG");
        }
    }

    #[test]
    fn unreadable_headers() {
        for order in ORDERS {
            let mut unmarked = full(OM, order, IFD);
            unmarked[12..14].copy_from_slice(b"XX");
            let old_style = full(b"OLYMP\0", order, IFD);
            let foreign = full(b"Nikon\0\0\0", order, IFD);
            for note in [unmarked, old_style, foreign, Vec::new()] {
                assert_eq!(signals(&note), MakerSignals::default(), "{note:?}");
            }
        }
    }
}
