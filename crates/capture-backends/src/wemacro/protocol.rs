// SPDX-License-Identifier: GPL-3.0-or-later
//! The controller's 12-byte frames and the pulse scale. Nothing here touches a
//! link, so any transport that writes bytes reuses it.

const OP_FIRE: u8 = 0x04;
const OP_STOP: u8 = 0x20;
const OP_FORWARD: u8 = 0x40;
const OP_BACK: u8 = 0x41;

/// The largest move one frame carries. `0xFF_FFFF` in the pulse field means
/// "run until stopped" and is never sent.
pub(crate) const MAX_PULSES: i64 = 0xFF_FFFE;

/// Checksum over a frame's first ten bytes: CRC-16, start `0xFFFF`, reflected
/// polynomial `0xA001`, with every byte sign-extended into the register, which
/// makes it differ from CRC-16/MODBUS for any byte from `0x80`. The controller
/// does not verify it: a frame with a wrong checksum is executed.
const fn checksum(body: &[u8; 10]) -> u16 {
    let mut register: i32 = 0xFFFF;
    let mut i = 0;
    while i < body.len() {
        register ^= body[i] as i8 as i32;
        let mut bit = 0;
        while bit < 8 {
            register = if register & 1 != 0 {
                (register >> 1) ^ 0xA001
            } else {
                register >> 1
            };
            bit += 1;
        }
        i += 1;
    }
    register as u16
}

/// `A5 5A <op> <7 argument bytes> <checksum low> <checksum high>`.
pub(crate) const fn frame(op: u8, args: [u8; 7]) -> [u8; 12] {
    let body = [
        0xA5, 0x5A, op, args[0], args[1], args[2], args[3], args[4], args[5], args[6],
    ];
    let crc = checksum(&body).to_le_bytes();
    [
        body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7], body[8], body[9],
        crc[0], crc[1],
    ]
}

pub(crate) const STOP: [u8; 12] = frame(OP_STOP, [0; 7]);
pub(crate) const FIRE: [u8; 12] = frame(OP_FIRE, [0; 7]);

/// A move the controller cannot be given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum MoveError {
    #[error("a move of zero pulses is not a command")]
    Zero,
    #[error("{0} pulses exceed the {MAX_PULSES} one command carries")]
    TooLong(i64),
}

/// Moves by `pulses`: forward when positive, back when negative.
pub(crate) fn move_frame(pulses: i64) -> Result<[u8; 12], MoveError> {
    let magnitude = pulses.unsigned_abs();
    if magnitude == 0 {
        return Err(MoveError::Zero);
    }
    if magnitude > MAX_PULSES as u64 {
        return Err(MoveError::TooLong(pulses));
    }
    let [.., high, mid, low] = (magnitude as u32).to_be_bytes();
    let op = if pulses > 0 { OP_FORWARD } else { OP_BACK };
    Ok(frame(op, [0, 0, 0, 0, high, mid, low]))
}

/// Pulses per millimetre of travel: the rail's calibration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Scale {
    pub pulses_per_mm: f64,
}

impl Scale {
    /// The nearest whole pulse to `nm`.
    pub(crate) fn nm_to_pulses(self, nm: i64) -> i64 {
        (nm as f64 * self.pulses_per_mm / 1e6).round() as i64
    }

    /// The nearest nanometre to `pulses`.
    pub(crate) fn pulses_to_nm(self, pulses: i64) -> i64 {
        (pulses as f64 * 1e6 / self.pulses_per_mm).round() as i64
    }
}

/// What the controller reports, as `5A A5 <code>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    /// `F5`: a forward move ended.
    ForwardDone,
    /// `F6`: a backward move ended, or a stop broke a move off.
    BackwardDone,
    /// `F7`: the shutter was released.
    ShotTaken,
}

/// Picks status frames out of the controller's byte stream, however it is
/// chunked. Stray bytes (a lone `00`, an `F7` without its header) are skipped,
/// and a frame with an unknown code is dropped.
#[derive(Debug, Default)]
pub(crate) struct StatusReader {
    /// Header bytes matched so far: 0, 1 (`5A`) or 2 (`5A A5`).
    matched: u8,
}

impl StatusReader {
    pub(crate) fn push(&mut self, byte: u8) -> Option<Status> {
        let status = match (self.matched, byte) {
            (2, 0xF5) => Some(Status::ForwardDone),
            (2, 0xF6) => Some(Status::BackwardDone),
            (2, 0xF7) => Some(Status::ShotTaken),
            _ => None,
        };
        self.matched = match (self.matched, byte) {
            (1, 0xA5) => 2,
            (_, 0x5A) => 1,
            _ => 0,
        };
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Textbook CRC-16/MODBUS, for the contrast with the controller's variant.
    fn modbus(data: &[u8]) -> u16 {
        let mut crc = 0xFFFFu16;
        for &byte in data {
            crc ^= u16::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xA001
                } else {
                    crc >> 1
                };
            }
        }
        crc
    }

    fn read(chunks: &[&[u8]]) -> Vec<Status> {
        let mut reader = StatusReader::default();
        chunks
            .iter()
            .flat_map(|chunk| chunk.iter())
            .filter_map(|&byte| reader.push(byte))
            .collect()
    }

    #[test]
    fn the_reader_resyncs_across_stray_bytes() {
        let stream = [0x00, 0xF7, 0x5A, 0xA5, 0xF5, 0x5A, 0xA5, 0xF6];
        let want = [Status::ForwardDone, Status::BackwardDone];
        assert_eq!(read(&[&stream]), want);
        let bytes: Vec<&[u8]> = stream.chunks(1).collect();
        assert_eq!(read(&bytes), want);
        for at in 0..=stream.len() {
            let (head, tail) = stream.split_at(at);
            assert_eq!(read(&[head, tail]), want, "split at {at}");
        }
    }

    #[test]
    fn the_reader_drops_an_unknown_status() {
        assert_eq!(read(&[&[0x5A, 0xA5, 0x00]]), []);
        assert_eq!(read(&[&[0x5A, 0x5A, 0xA5, 0xF7]]), [Status::ShotTaken]);
        assert_eq!(
            read(&[&[0x5A, 0xA5, 0x5A, 0xA5, 0xF5]]),
            [Status::ForwardDone]
        );
    }

    #[test]
    fn five_ops_encode_to_their_known_frames() {
        let known: [(&str, [u8; 12], [u8; 12]); 5] = [
            (
                "stop",
                STOP,
                [0xA5, 0x5A, 0x20, 0, 0, 0, 0, 0, 0, 0, 0x1D, 0xA1],
            ),
            (
                "fire",
                FIRE,
                [0xA5, 0x5A, 0x04, 0, 0, 0, 0, 0, 0, 0, 0x1E, 0x4A],
            ),
            (
                "forward 1 mm",
                move_frame(6400).unwrap(),
                [0xA5, 0x5A, 0x40, 0, 0, 0, 0, 0x00, 0x19, 0x00, 0x10, 0x19],
            ),
            (
                "back 1 mm",
                move_frame(-6400).unwrap(),
                [0xA5, 0x5A, 0x41, 0, 0, 0, 0, 0x00, 0x19, 0x00, 0xD1, 0xD5],
            ),
            (
                "forward 5 mm",
                move_frame(32_000).unwrap(),
                [0xA5, 0x5A, 0x40, 0, 0, 0, 0, 0x00, 0x7D, 0x00, 0x3A, 0xD9],
            ),
        ];
        for (name, got, want) in known {
            assert_eq!(got, want, "{name}");
        }
    }

    #[test]
    fn the_checksum_is_not_the_textbook_one() {
        assert_eq!(modbus(&STOP[..10]).to_le_bytes(), [0xE6, 0x2E]);
        assert_ne!(STOP[10..], modbus(&STOP[..10]).to_le_bytes());
        assert_eq!(STOP[10..], [0x1D, 0xA1]);
    }

    #[test]
    fn the_pulse_field_is_big_endian_over_three_bytes() {
        let frame = move_frame(0x01_02_03).unwrap();
        assert_eq!(frame[7..10], [0x01, 0x02, 0x03]);
        assert_eq!(frame[3..7], [0, 0, 0, 0]);
    }

    #[test]
    fn pulse_bounds_are_one_and_the_largest_command() {
        for pulses in [1, -1, MAX_PULSES, -MAX_PULSES] {
            let frame = move_frame(pulses).unwrap_or_else(|e| panic!("{pulses}: {e}"));
            assert_eq!(frame[2], if pulses > 0 { 0x40 } else { 0x41 }, "{pulses}");
        }
        assert_eq!(move_frame(0), Err(MoveError::Zero));
        for pulses in [0xFF_FFFF, -0xFF_FFFF, i64::MAX, i64::MIN] {
            assert_eq!(move_frame(pulses), Err(MoveError::TooLong(pulses)));
        }
    }

    #[test]
    fn a_millimetre_is_one_scale_of_pulses() {
        let scale = Scale {
            pulses_per_mm: 6400.0,
        };
        assert_eq!(scale.nm_to_pulses(1_000_000), 6400);
        assert_eq!(scale.nm_to_pulses(100_000), 640);
        assert_eq!(scale.nm_to_pulses(-1_000_000), -6400);
        assert_eq!(scale.pulses_to_nm(6400), 1_000_000);
    }

    #[test]
    fn conversions_round_to_the_nearest() {
        let at_6400 = Scale {
            pulses_per_mm: 6400.0,
        };
        // 156.25 nm per pulse.
        assert_eq!(at_6400.nm_to_pulses(1_000), 6);
        assert_eq!(at_6400.nm_to_pulses(78), 0);
        assert_eq!(at_6400.nm_to_pulses(79), 1);
        assert_eq!(at_6400.pulses_to_nm(6), 938);
        let at_5000 = Scale {
            pulses_per_mm: 5000.0,
        };
        // 200 nm per pulse.
        assert_eq!(at_5000.nm_to_pulses(99), 0);
        assert_eq!(at_5000.nm_to_pulses(100), 1);
        assert_eq!(at_5000.nm_to_pulses(300), 2);
        assert_eq!(at_5000.nm_to_pulses(-300), -2);
        assert_eq!(at_5000.pulses_to_nm(7), 1_400);
        for scale in [
            at_6400,
            at_5000,
            Scale {
                pulses_per_mm: 4321.5,
            },
        ] {
            for pulses in [-12_345, -1, 0, 1, 99, 640_000] {
                assert_eq!(scale.nm_to_pulses(scale.pulses_to_nm(pulses)), pulses);
            }
        }
    }
}
