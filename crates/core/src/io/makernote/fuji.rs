// SPDX-License-Identifier: GPL-3.0-only

//! Fujifilm: `FUJIFILM`, the offset of an IFD, always little-endian, offsets
//! counted from the start of the MakerNote.

use super::{MakerSignals, SequenceKind, SequenceMark, context, ints, value};
use crate::io::ByteOrder;
use crate::io::tiff::header::read_ifd;

const TAG_AUTO_BRACKETING: u16 = 0x1100;
const TAG_SEQUENCE_NUMBER: u16 = 0x1101;
const TAG_DRIVE_SETTINGS: u16 = 0x1103;

const SHORT: u16 = 3;
const LONG: u16 = 4;

pub(super) fn read(note: &[u8]) -> MakerSignals {
    MakerSignals {
        sequence: sequence(note),
        ..Default::default()
    }
}

fn sequence(note: &[u8]) -> Option<SequenceMark> {
    let ctx = context(&note, ByteOrder::Little);
    let ifd_at = ctx.byte_order.u32_at(note.get(8..)?)?;
    let entries = read_ifd(ctx.source, ctx.byte_order, ifd_at.into(), ctx.path).ok()?;
    let short = |tag| ints(&ctx, &entries, tag, SHORT)?.first().copied();

    let shot = u32::try_from(short(TAG_SEQUENCE_NUMBER)?).ok()?;
    if shot == 0 {
        return None;
    }
    // The low byte is the drive mode: 1 continuous low, 2 continuous high.
    let continuous = || {
        value(&ctx, &entries, TAG_DRIVE_SETTINGS, LONG)
            .and_then(|(_, bytes)| ctx.byte_order.u32_at(&bytes))
            .is_some_and(|settings| matches!(settings & 0xff, 1 | 2))
    };
    let kind = if short(TAG_AUTO_BRACKETING) == Some(1) {
        SequenceKind::ExposureBracket
    } else if continuous() {
        SequenceKind::Burst
    } else {
        return None;
    };
    Some(SequenceMark {
        kind,
        index: Some(shot),
        total: None,
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_ifd::{Entry, ORDERS, ifd, mark, signals};
    use super::super::{MakerSignals, SequenceKind, SequenceMark};
    use crate::io::ByteOrder;
    use crate::io::test_frames::{longs_bo, shorts_bo};

    const MAKE: &str = "FUJIFILM";
    const LE: ByteOrder = ByteOrder::Little;

    fn auto_bracketing(mode: u16) -> Entry {
        (0x1100, 3, 1, shorts_bo(LE, &[mode]))
    }

    fn sequence_number(shot: u16) -> Entry {
        (0x1101, 3, 1, shorts_bo(LE, &[shot]))
    }

    /// `DriveSettings` with the drive mode in the low byte and a speed of 10
    /// in the high byte.
    fn drive(mode: u8) -> Entry {
        let word = (10 << 24) | u32::from(mode);
        (0x1103, 4, 1, longs_bo(LE, &[word]))
    }

    /// The header, the IFD offset, and the IFD right behind it.
    fn build(entries: &[Entry]) -> Vec<u8> {
        let mut note = b"FUJIFILM".to_vec();
        note.extend(longs_bo(LE, &[12]));
        note.extend(ifd(LE, 12, entries));
        note
    }

    fn sequence(entries: &[Entry]) -> Option<SequenceMark> {
        signals(&build(entries), MAKE, 0, LE).sequence
    }

    /// Shot 7 of a burst, the shot number stored out of line.
    fn full() -> Vec<u8> {
        build(&[(0x1101, 3, 3, shorts_bo(LE, &[7, 0, 0])), drive(2)])
    }

    fn intact() -> MakerSignals {
        MakerSignals {
            sequence: mark(SequenceKind::Burst, 7),
            ..Default::default()
        }
    }

    #[test]
    fn drive_modes() {
        for mode in [1, 2] {
            let entries = [sequence_number(5), drive(mode)];
            assert_eq!(sequence(&entries), mark(SequenceKind::Burst, 5), "{mode}");
        }
        for mode in [0, 3] {
            assert_eq!(sequence(&[sequence_number(5), drive(mode)]), None, "{mode}");
        }
        assert_eq!(sequence(&[sequence_number(5)]), None);
    }

    #[test]
    fn auto_bracketing_modes() {
        let shot = |bracketing, mode| {
            sequence(&[auto_bracketing(bracketing), sequence_number(3), drive(mode)])
        };
        for mode in [0, 1, 2] {
            let want = mark(SequenceKind::ExposureBracket, 3);
            assert_eq!(shot(1, mode), want, "drive {mode}");
        }
        for bracketing in [0, 2, 6] {
            assert_eq!(shot(bracketing, 0), None, "{bracketing}");
            assert_eq!(
                shot(bracketing, 1),
                mark(SequenceKind::Burst, 3),
                "{bracketing}"
            );
        }
    }

    #[test]
    fn no_mark_without_a_shot_number() {
        let burst = [sequence_number(0), drive(2)];
        assert_eq!(sequence(&burst), None);
        let bracket = [auto_bracketing(1), sequence_number(0)];
        assert_eq!(sequence(&bracket), None);
        assert_eq!(sequence(&[auto_bracketing(1), drive(2)]), None);
    }

    #[test]
    fn little_endian_from_the_note_start() {
        let note = full();
        for order in ORDERS {
            for at in [0, 2, 1000] {
                assert_eq!(signals(&note, MAKE, at, order), intact(), "{order:?} {at}");
            }
        }

        let big = ByteOrder::Big;
        let mut swapped = b"FUJIFILM".to_vec();
        swapped.extend(longs_bo(big, &[12]));
        swapped.extend(ifd(
            big,
            12,
            &[
                (0x1101, 3, 1, shorts_bo(big, &[7])),
                (0x1103, 4, 1, longs_bo(big, &[2])),
            ],
        ));
        assert_eq!(signals(&swapped, MAKE, 0, big), MakerSignals::default());
    }

    #[test]
    fn every_truncation() {
        // The shot number is the note's last value, so every cut loses it.
        let note = full();
        assert_eq!(signals(&note, MAKE, 0, LE), intact());
        for len in 0..note.len() {
            let cut = signals(&note[..len], MAKE, 0, LE);
            assert_eq!(cut, MakerSignals::default(), "{len}");
        }
    }

    #[test]
    fn damage_leaves_no_mark() {
        let note = full();
        assert_eq!(signals(&note, MAKE, 0, LE), intact());
        let empty = |note: &[u8]| {
            let got = signals(note, MAKE, 0, LE);
            assert_eq!(got, MakerSignals::default(), "{note:?}");
        };
        // The IFD offset, and the shot number's offset behind the first
        // entry's tag, type and count.
        for offset_at in [8, 12 + 2 + 8] {
            for to in [note.len() as u32, u32::MAX] {
                let mut broken = note.clone();
                broken[offset_at..offset_at + 4].copy_from_slice(&longs_bo(LE, &[to]));
                empty(&broken);
            }
        }

        // An entry count past the end.
        let mut broken = note.clone();
        broken[12..14].fill(0xff);
        empty(&broken);

        let mut broken = note.clone();
        broken[..8].copy_from_slice(b"FUJIFILN");
        empty(&broken);

        // The IFD of another make behind this header: Panasonic's burst tags.
        empty(&build(&[
            (0x002a, 3, 1, shorts_bo(LE, &[3])),
            (0x002b, 4, 1, longs_bo(LE, &[5])),
        ]));
    }
}
