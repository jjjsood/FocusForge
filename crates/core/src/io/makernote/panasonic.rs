// SPDX-License-Identifier: GPL-3.0-only

//! Panasonic: an IFD behind a twelve-byte header, in the byte order of the
//! surrounding TIFF stream, offsets counted from its header.

use super::{InTiff, MakerSignals, SequenceKind, SequenceMark, context, ints, value};
use crate::io::MakerNote;
use crate::io::tiff::header::read_ifd;

const TAG_BURST_MODE: u16 = 0x002a;
const TAG_SEQUENCE_NUMBER: u16 = 0x002b;

const SHORT: u16 = 3;
const LONG: u16 = 4;

pub(super) fn read(note: &MakerNote) -> MakerSignals {
    MakerSignals {
        sequence: sequence(note),
        ..Default::default()
    }
}

fn sequence(note: &MakerNote) -> Option<SequenceMark> {
    let source = InTiff::new(note);
    let ctx = context(&source, note.byte_order);
    let ifd_at = note.tiff_offset + 12;
    let entries = read_ifd(&source, ctx.byte_order, ifd_at, ctx.path).ok()?;

    let kind = match ints(&ctx, &entries, TAG_BURST_MODE, SHORT)?.first()? {
        3 => SequenceKind::FocusBracket,
        2 => SequenceKind::ExposureBracket,
        1 | 4 | 17 => SequenceKind::Burst,
        _ => return None,
    };
    let (_, bytes) = value(&ctx, &entries, TAG_SEQUENCE_NUMBER, LONG)?;
    let shot = ctx.byte_order.u32_at(&bytes).filter(|&shot| shot > 0)?;
    Some(SequenceMark {
        kind,
        index: Some(shot),
        total: None,
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_ifd::{Entry, ORDERS, ifd, mark, signals};
    use super::super::{MakerSignals, SequenceKind};
    use crate::io::ByteOrder;
    use crate::io::test_frames::{longs_bo, shorts_bo};

    const HEADER: &[u8] = b"Panasonic\0\0\0";
    const MAKE: &str = "Panasonic";

    fn burst_mode(order: ByteOrder, mode: u16) -> Entry {
        (0x002a, 3, 1, shorts_bo(order, &[mode]))
    }

    fn sequence_number(order: ByteOrder, shot: u32) -> Entry {
        (0x002b, 4, 1, longs_bo(order, &[shot]))
    }

    /// `SequenceNumber` as two LONGs, too long for its entry.
    fn sequence_out_of_line(order: ByteOrder, shot: u32) -> Entry {
        (0x002b, 4, 2, longs_bo(order, &[shot, 0]))
    }

    fn build(order: ByteOrder, tiff_offset: u64, entries: &[Entry]) -> Vec<u8> {
        let mut note = HEADER.to_vec();
        note.extend(ifd(order, tiff_offset as usize + HEADER.len(), entries));
        note
    }

    /// Shot 7 of a focus bracket, the shot number stored out of line.
    fn full(order: ByteOrder, tiff_offset: u64) -> Vec<u8> {
        let entries = [burst_mode(order, 3), sequence_out_of_line(order, 7)];
        build(order, tiff_offset, &entries)
    }

    fn intact() -> MakerSignals {
        MakerSignals {
            sequence: mark(SequenceKind::FocusBracket, 7),
            ..Default::default()
        }
    }

    #[test]
    fn burst_mode_classes() {
        use SequenceKind::{Burst, ExposureBracket, FocusBracket};
        for order in ORDERS {
            let sequence =
                |entries: &[Entry]| signals(&build(order, 0, entries), MAKE, 0, order).sequence;
            for (mode, kind) in [
                (3, FocusBracket),
                (2, ExposureBracket),
                (1, Burst),
                (4, Burst),
                (17, Burst),
            ] {
                let entries = [burst_mode(order, mode), sequence_number(order, 5)];
                assert_eq!(sequence(&entries), mark(kind, 5), "{mode} {order:?}");
            }
            for mode in [0, 5, 99] {
                let entries = [burst_mode(order, mode), sequence_number(order, 5)];
                assert_eq!(sequence(&entries), None, "{mode} {order:?}");
            }
            assert_eq!(sequence(&[sequence_number(order, 5)]), None);
            assert_eq!(sequence(&[burst_mode(order, 3)]), None);
            let shot_zero = [burst_mode(order, 3), sequence_number(order, 0)];
            assert_eq!(sequence(&shot_zero), None);
        }
    }

    #[test]
    fn values_count_from_the_tiff_header() {
        for order in ORDERS {
            for at in [0, 1000] {
                let note = full(order, at);
                assert_eq!(signals(&note, MAKE, at, order), intact(), "at {at}");
                let shifted = signals(&note, MAKE, at + 2, order);
                assert_ne!(shifted, intact(), "at {at}");
            }
        }
    }

    #[test]
    fn every_truncation() {
        for order in ORDERS {
            // The shot number is the note's last value, so every cut loses it.
            let note = full(order, 1000);
            assert_eq!(signals(&note, MAKE, 1000, order), intact());
            for len in 0..note.len() {
                let cut = signals(&note[..len], MAKE, 1000, order);
                assert_eq!(cut, MakerSignals::default(), "{len}");
            }
        }
    }

    #[test]
    fn damage_leaves_no_mark() {
        for order in ORDERS {
            let note = full(order, 1000);
            assert_eq!(signals(&note, MAKE, 1000, order), intact());
            let empty = |note: &[u8]| {
                assert_eq!(
                    signals(note, MAKE, 1000, order),
                    MakerSignals::default(),
                    "{note:?}"
                );
            };

            // An entry count past the end.
            let mut broken = note.clone();
            broken[HEADER.len()..][..2].fill(0xff);
            empty(&broken);

            // The shot number's offset word, behind the second entry's
            // tag, type and count: before the note and past its end.
            let offset_at = HEADER.len() + 2 + 12 + 8;
            for to in [4, 999, 1000 + note.len() as u32, u32::MAX] {
                let mut broken = note.clone();
                broken[offset_at..offset_at + 4].copy_from_slice(&longs_bo(order, &[to]));
                empty(&broken);
            }

            let mut broken = note.clone();
            broken[..HEADER.len()].copy_from_slice(b"Panasonix\0\0\0");
            empty(&broken);

            // The IFD of another make behind this header: Fujifilm's drive tags.
            let foreign = [
                (0x1101, 3, 1, shorts_bo(order, &[5])),
                (0x1103, 4, 1, longs_bo(order, &[2])),
            ];
            empty(&build(order, 1000, &foreign));
        }
    }
}
