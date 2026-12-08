// SPDX-License-Identifier: GPL-3.0-only

//! EXIF capture times and small TIFFs carrying them, for the capture-backend
//! and command-line test binaries, which include this file with `#[path]`.

use std::path::Path;

use focusforge_core::io::{MetadataTags, StripCompression, StripSpec, StripWriter, TagEntry};

/// `YYYY:MM:DD HH:MM:SS` of `secs` since the epoch.
pub fn exif_text(secs: i64) -> String {
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}:{month:02}:{day:02} {:02}:{:02}:{:02}",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

fn ascii(tag: u16, text: &str) -> TagEntry {
    let mut value = text.as_bytes().to_vec();
    value.push(0);
    TagEntry {
        tag,
        field_type: 2,
        count: value.len() as u32,
        value,
    }
}

/// A small TIFF whose EXIF holds the capture time `date` (the camera clock's
/// `YYYY:MM:DD HH:MM:SS`), its `subsec` digits and the `exposure` fraction.
/// `None` leaves that tag out.
pub fn write_tiff(
    path: &Path,
    date: Option<&str>,
    subsec: Option<&str>,
    exposure: Option<(u32, u32)>,
) {
    let mut exif = Vec::new();
    if let Some((n, d)) = exposure {
        let value = [n.to_le_bytes(), d.to_le_bytes()].concat();
        exif.push(TagEntry {
            tag: 33434,
            field_type: 5,
            count: 1,
            value,
        });
    }
    if let Some(date) = date {
        exif.push(ascii(36867, date));
    }
    if let Some(subsec) = subsec {
        exif.push(ascii(37521, subsec));
    }
    let stage = path.parent().unwrap().with_extension("stage");
    std::fs::create_dir_all(&stage).unwrap();
    let staged = stage.join(path.file_name().unwrap());
    let mut writer = StripWriter::create(
        &staged,
        StripSpec {
            width: 8,
            height: 8,
            samples_per_pixel: 1,
            bits_per_sample: 8,
            compression: StripCompression::None,
            description: None,
            metadata: MetadataTags {
                exif,
                ..Default::default()
            },
        },
    )
    .unwrap();
    writer.write_rows(&[7u8; 64]).unwrap();
    writer.finish().unwrap();
    // Renamed in whole, as an upload that finished.
    std::fs::rename(&staged, path).unwrap();
}
