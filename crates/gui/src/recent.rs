// SPDX-License-Identifier: GPL-3.0-only

//! The `Recent` list's own table: `[recent]` in `<config_dir>/settings.toml`,
//! capped at [`MAX_ENTRIES`](crate::recent::MAX_ENTRIES), most recent first.
//! No `use slint::` anywhere in this file, mirroring `crate::input_config`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::texts::{Text, TextKey};
use crate::{entry, settings};

/// The most entries the file ever holds.
pub const MAX_ENTRIES: usize = 5;

/// One saved project, as the file and the rail both hold it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecentEntry {
    pub name: String,
    pub folder: PathBuf,
    /// The exact path a click on this row reopens: the project's own `.ffp`.
    pub path: PathBuf,
    /// Unix seconds.
    pub opened_at: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RecentFile {
    #[serde(default)]
    entries: Vec<RecentEntry>,
}

#[derive(Debug, Default, Deserialize)]
struct SettingsWrapper {
    #[serde(default)]
    recent: Option<RecentFile>,
}

/// Loads `[recent]` from `settings.toml`, keeping only rows whose `path`
/// has the project extension; whether the file exists is not checked. Any
/// failure -- the table absent, broken (a row without `path` included), or
/// the file unreadable -- reads as an empty list; there is nothing here
/// worth refusing a whole file over, unlike `input_config::load`'s bindings.
pub fn load(config_dir: &Path) -> Vec<RecentEntry> {
    let (_, read_result) = settings::read(config_dir);
    let src = match read_result {
        Ok(text) => text.unwrap_or_default(),
        // The file exists but could not be read (permissions, non-UTF-8
        // bytes, a directory in its place) -- treated the same as broken.
        Err(_) => return Vec::new(),
    };

    match toml::from_str::<SettingsWrapper>(&src) {
        Ok(SettingsWrapper {
            recent: Some(file), ..
        }) => file
            .entries
            .into_iter()
            .filter(|e| entry::has_project_extension(&e.path))
            .collect(),
        _ => Vec::new(),
    }
}

/// Writes `entries` as `settings.toml`'s `[recent]` table, creating
/// `config_dir` if needed. Every other table in the file is left as it was.
pub fn save(config_dir: &Path, entries: &[RecentEntry]) -> Result<PathBuf, settings::WriteError> {
    let table = settings::to_table(&RecentFile {
        entries: entries.to_vec(),
    });
    settings::write_table(config_dir, "recent", table)
}

/// Records an open or a save at the front of `entries`, dropping any existing
/// entry for the same target and capping the result at [`MAX_ENTRIES`].
/// Two entries name the same target when their `path`s match.
pub fn record(
    entries: &mut Vec<RecentEntry>,
    name: String,
    folder: PathBuf,
    path: PathBuf,
    opened_at: i64,
) {
    entries.retain(|e| e.path != path);
    entries.insert(
        0,
        RecentEntry {
            name,
            folder,
            path,
            opened_at,
        },
    );
    entries.truncate(MAX_ENTRIES);
}

/// A civil day count (days since the Unix epoch, UTC).
fn civil_day(unix_secs: i64) -> i64 {
    unix_secs.div_euclid(86_400)
}

/// Today, yesterday, or `"D Mon"` (e.g. `"21 Aug"`) -- both
/// `opened_at` and `now` are Unix seconds, so a test controls "now" without
/// touching the system clock. An older `opened_at` outside years 1 to 9999
/// reads as the bare number.
pub fn format_date(opened_at: i64, now: i64) -> Text {
    match civil_day(now) - civil_day(opened_at) {
        0 => Text::new(TextKey::DayToday),
        1 => Text::new(TextKey::DayYesterday),
        // Civil arithmetic, because `jiff::Timestamp` ends more than a day
        // before year 9999 does.
        _ => Text::plain(
            jiff::civil::date(1970, 1, 1)
                .at(0, 0, 0, 0)
                .checked_add(jiff::SignedDuration::from_secs(opened_at))
                .ok()
                .filter(|utc| utc.year() >= 1)
                .map_or_else(
                    || opened_at.to_string(),
                    |utc| format!("{} {}", utc.day(), utc.strftime("%b")),
                ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::format_date;
    use crate::texts::{Text, TextKey, english};

    // tier: synthetic; layer: GUI controller
    #[test]
    fn the_last_two_days_are_keys_and_an_older_day_is_plain() {
        let now = 1_772_452_800;
        assert_eq!(format_date(now, now), Text::new(TextKey::DayToday));
        assert_eq!(
            format_date(now - 86_400, now),
            Text::new(TextKey::DayYesterday)
        );
        assert_eq!(format_date(now - 2 * 86_400, now), Text::plain("28 Feb"));
    }

    #[test]
    fn today_yesterday_and_older_days_across_month_and_year_boundaries() {
        for (opened_at, now, text) in [
            // 2026-03-01 00:00, seen at noon the same day.
            (1_772_323_200, 1_772_366_400, "Today"),
            // 28 Feb 23:59:59, seen 11 s later on 1 March.
            (1_772_323_199, 1_772_323_210, "Yesterday"),
            // 31 Dec 23:59:59, seen at midnight.
            (1_798_761_599, 1_798_761_600, "Yesterday"),
            (1_772_323_199, 1_772_452_800, "28 Feb"),
            (1_798_761_599, 1_798_891_200, "31 Dec"),
            (1_709_208_000, 1_709_640_000, "29 Feb"),
        ] {
            assert_eq!(english(&format_date(opened_at, now)), text);
        }
    }

    #[test]
    fn an_older_day_reads_from_year_1_to_year_9999() {
        let now = 1_772_366_400;
        assert_eq!(format_date(-62_135_596_800, now), Text::plain("1 Jan"));
        assert_eq!(format_date(-1, now), Text::plain("31 Dec"));
        assert_eq!(format_date(0, now), Text::plain("1 Jan"));
        assert_eq!(format_date(253_402_300_799, now), Text::plain("31 Dec"));
    }

    #[test]
    fn a_second_outside_years_1_to_9999_prints_as_raw_seconds() {
        for opened_at in [i64::MIN, -62_135_596_801, 253_402_300_800, i64::MAX] {
            assert_eq!(
                format_date(opened_at, 1_772_366_400),
                Text::plain(opened_at.to_string())
            );
        }
    }
}
