// SPDX-License-Identifier: GPL-3.0-only

//! The capture signals a camera vendor keeps in its MakerNote. A signal that
//! is absent or damaged stays empty; nothing here is an error.

mod canon;
mod fuji;
mod olympus;
mod panasonic;

use std::borrow::Cow;
use std::io;
use std::path::Path;

use super::tiff::header::{ByteSource, IfdContext, RawEntry};
use super::{ByteOrder, MakerNote};

/// A frame's place in a sequence the camera shot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequenceMark {
    pub kind: SequenceKind,
    /// The camera's shot number, counted from 1; `None` when the camera
    /// records no shot number.
    pub index: Option<u32>,
    /// How many shots the sequence has, where the camera records it.
    pub total: Option<u32>,
}

/// What made the camera shoot a sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequenceKind {
    FocusBracket,
    Burst,
    ProCapture,
    /// A bracket of anything but focus: exposure, white balance, flash, ISO.
    ExposureBracket,
}

impl SequenceKind {
    /// The kind in the words a camera menu uses.
    pub fn label(self) -> &'static str {
        match self {
            SequenceKind::FocusBracket => "focus bracket",
            SequenceKind::Burst => "burst",
            SequenceKind::ProCapture => "Pro Capture",
            SequenceKind::ExposureBracket => "exposure bracket",
        }
    }
}

/// What a MakerNote says about its frame.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct MakerSignals {
    pub(crate) sequence: Option<SequenceMark>,
    /// Metres; infinite when the lens was focused at infinity.
    pub(crate) focus_distance_m: Option<f32>,
    /// The camera combined several shots into this frame.
    pub(crate) stacked: bool,
}

/// The signals of `note`, from a frame whose camera make is `make`; all empty
/// for a MakerNote of an unknown layout.
pub(crate) fn read(note: &MakerNote, make: &str) -> MakerSignals {
    let bytes = note.bytes.as_slice();
    // The offset is that of the header's byte-order mark.
    if bytes.starts_with(b"OLYMPUS\0") {
        olympus::read(bytes, 8)
    } else if bytes.starts_with(b"OM SYSTEM\0") {
        olympus::read(bytes, 12)
    } else if bytes.starts_with(b"Panasonic\0\0\0") {
        panasonic::read(note)
    } else if bytes.starts_with(b"FUJIFILM") {
        fuji::read(bytes)
    } else if make.starts_with("Canon") {
        // Canon writes no header.
        canon::read(note)
    } else {
        MakerSignals::default()
    }
}

/// A MakerNote read at the offsets of the TIFF stream it was cut from; an
/// offset outside the note is an error.
struct InTiff<'a> {
    bytes: &'a [u8],
    start: u64,
}

impl<'a> InTiff<'a> {
    fn new(note: &'a MakerNote) -> Self {
        InTiff {
            bytes: &note.bytes,
            start: note.tiff_offset,
        }
    }
}

impl ByteSource for InTiff<'_> {
    fn len(&self) -> u64 {
        self.start + self.bytes.len() as u64
    }

    fn read_at(&self, off: u64, n: usize) -> io::Result<Cow<'_, [u8]>> {
        let off = off
            .checked_sub(self.start)
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        self.bytes.read_at(off, n)
    }
}

/// What resolving the entries of an IFD in `source` needs.
fn context<S: ByteSource>(source: &S, byte_order: ByteOrder) -> IfdContext<'_, S> {
    IfdContext {
        source,
        byte_order,
        file_size: source.len(),
        path: Path::new(""),
    }
}

/// The entry `tag` of `field_type` and its value bytes.
fn value<'e, S: ByteSource>(
    ctx: &IfdContext<'_, S>,
    entries: &'e [RawEntry],
    tag: u16,
    field_type: u16,
) -> Option<(&'e RawEntry, Vec<u8>)> {
    let entry = entries
        .iter()
        .find(|entry| entry.tag == tag && entry.field_type == field_type)?;
    Some((entry, ctx.resolve_bytes(entry).ok()?))
}

/// The integers of the entry `tag` of `field_type`.
fn ints<S: ByteSource>(
    ctx: &IfdContext<'_, S>,
    entries: &[RawEntry],
    tag: u16,
    field_type: u16,
) -> Option<Vec<u64>> {
    let (entry, bytes) = value(ctx, entries, tag, field_type)?;
    ctx.byte_order.ints_at(field_type, entry.count, &bytes)
}

/// Byte-level MakerNotes for the parser tests.
#[cfg(test)]
mod test_ifd {
    use super::{MakerSignals, SequenceKind, SequenceMark, read};
    use crate::io::test_frames::{longs_bo, shorts_bo};
    use crate::io::{ByteOrder, MakerNote};

    pub(super) const ORDERS: [ByteOrder; 2] = [ByteOrder::Little, ByteOrder::Big];

    /// The dispatching `read` over a MakerNote cut from a TIFF stream.
    pub(super) fn signals(
        bytes: &[u8],
        make: &str,
        tiff_offset: u64,
        byte_order: ByteOrder,
    ) -> MakerSignals {
        let note = MakerNote {
            bytes: bytes.to_vec(),
            tiff_offset,
            byte_order,
        };
        read(&note, make)
    }

    /// A mark of shot `index` in a sequence of unrecorded length.
    pub(super) fn mark(kind: SequenceKind, index: u32) -> Option<SequenceMark> {
        Some(SequenceMark {
            kind,
            index: Some(index),
            total: None,
        })
    }

    /// Tag, field type, count, value bytes.
    pub(super) type Entry = (u16, u16, u32, Vec<u8>);

    /// The IFD at `at`, followed by the values too long for their entries.
    pub(super) fn ifd(order: ByteOrder, at: usize, entries: &[Entry]) -> Vec<u8> {
        let mut table = shorts_bo(order, &[entries.len() as u16]);
        let mut values: Vec<u8> = Vec::new();
        let values_at = at + 2 + 12 * entries.len() + 4;
        for (tag, field_type, count, bytes) in entries {
            table.extend(shorts_bo(order, &[*tag, *field_type]));
            table.extend(longs_bo(order, &[*count]));
            if bytes.len() <= 4 {
                let mut inline = bytes.clone();
                inline.resize(4, 0);
                table.extend(inline);
            } else {
                table.extend(longs_bo(order, &[(values_at + values.len()) as u32]));
                values.extend(bytes);
            }
        }
        table.extend([0; 4]);
        table.extend(values);
        table
    }
}
