// SPDX-License-Identifier: GPL-3.0-only

//! The panic hook and the crash report it writes: one JSON object per
//! panic, holding the panic's own facts and the flight recorder's dump.

use std::backtrace::Backtrace;
use std::fs::File;
use std::io::{self, Write};
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::ring::Ring;

/// The path of the last report this process wrote, so a caught panic can
/// point at it.
static LAST_REPORT: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The path of the most recent crash report this process wrote.
pub fn last_report() -> Option<PathBuf> {
    LAST_REPORT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Where a data directory keeps its crash evidence.
pub fn crash_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("crashes")
}

/// Every readable file in `dir` as a (path, file name) pair, by name. A
/// directory that cannot be read yields nothing.
pub(crate) fn read_dir_sorted(dir: &Path) -> Vec<(PathBuf, String)> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(PathBuf, String)> = read
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            Some((entry.path(), name))
        })
        .collect();
    files.sort_by(|a, b| a.1.cmp(&b.1));
    files
}

/// Installs a panic hook that writes a crash report into `crash_dir` and
/// then runs whatever hook was installed before, so the default panic text
/// still reaches stderr and a test harness keeps its own behaviour.
///
/// A panic inside a [`focusforge_core::gpu::catch_device_call_panic`] scope is
/// held back instead: nothing is printed or written until the scope's caller
/// resumes the panic, and a caller that drops it leaves no trace. The earlier
/// hook can only run while the panic is raised, so a held panic prints its
/// own text.
///
/// The hook never panics: I/O errors are swallowed and the ring is read
/// without waiting for its lock. It touches no device, whose locks the
/// panicking thread may still hold.
pub(crate) fn install_hook(crash_dir: PathBuf, ring: Ring, binary: String) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let panic = PanicRecord::capture(info, ring.dump());
        if focusforge_core::gpu::in_device_call() {
            let (crash_dir, binary) = (crash_dir.clone(), binary.clone());
            focusforge_core::gpu::defer_panic_report(Box::new(move || {
                panic.record(&crash_dir, &binary);
                panic.print();
            }));
            return;
        }
        panic.record(&crash_dir, &binary);
        previous(info);
    }));
}

/// A panic as the hook saw it, owned so it can outlive the hook call.
struct PanicRecord {
    seconds: i64,
    /// `panicked at <file>:<line>:<column>:` and the message, if it is text.
    headline: String,
    payload: String,
    location: Option<(String, u32, u32)>,
    thread: Option<String>,
    backtrace: Backtrace,
    ring: Vec<String>,
}

impl PanicRecord {
    fn capture(info: &PanicHookInfo<'_>, ring: Vec<String>) -> Self {
        Self {
            seconds: focusforge_core::project::seal::now_unix(),
            headline: info.to_string(),
            payload: crate::panic_payload(info.payload()),
            location: info
                .location()
                .map(|l| (l.file().to_string(), l.line(), l.column())),
            thread: std::thread::current().name().map(str::to_string),
            backtrace: Backtrace::force_capture(),
            ring,
        }
    }

    /// Writes the crash report and remembers its path.
    fn record(&self, crash_dir: &Path, binary: &str) {
        if let Some(path) = self.write_report(crash_dir, binary) {
            *LAST_REPORT.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
        }
    }

    /// Prints what the default hook prints: the thread, the location and the
    /// message, then the backtrace when `RUST_BACKTRACE` asks for one and a
    /// hint at it otherwise.
    fn print(&self) {
        let mut err = io::stderr().lock();
        let thread = self.thread.as_deref().unwrap_or("<unnamed>");
        let _ = writeln!(err, "\nthread '{thread}' {}", self.headline);
        if std::env::var_os("RUST_BACKTRACE").is_some_and(|v| v != "0") {
            let _ = writeln!(err, "stack backtrace:\n{}", self.backtrace);
        } else {
            let _ = writeln!(
                err,
                "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace"
            );
        }
    }

    /// Writes one report, returning its path, or `None` when anything about
    /// writing it failed -- a panic that cannot be recorded must still reach
    /// the rest of the hook chain.
    fn write_report(&self, crash_dir: &Path, binary: &str) -> Option<PathBuf> {
        let location = self.location.as_ref();
        let report = serde_json::json!({
            "timestamp": rfc3339(self.seconds),
            "payload": self.payload,
            // `file!()` carries the build host's separators; a report reads the same everywhere.
            "file": location.map(|(file, ..)| file.replace('\\', "/")),
            "line": location.map(|&(_, line, _)| line),
            "column": location.map(|&(.., column)| column),
            "thread": self.thread.as_deref().unwrap_or("unnamed"),
            "backtrace": self.backtrace.to_string(),
            "ring": self.ring,
        });
        let body = serde_json::to_vec_pretty(&report).ok()?;

        let stem = report_stem(self.seconds, binary, std::process::id());
        let (mut file, path) = create_new_numbered(crash_dir, &stem, "json").ok()?;
        file.write_all(&body).ok()?;
        file.flush().ok()?;
        Some(path)
    }
}

/// The number of stems tried before giving up, which bounds the work done
/// inside a panic hook.
const MAX_STEM_ATTEMPTS: u32 = 64;

/// Creates `<dir>/<stem>.<extension>`, or the first free
/// `<stem>-2.<extension>`, `<stem>-3.<extension>`, ... when that name is
/// taken. Two crash events in the same second of the same process share a
/// stem, and neither may overwrite the other.
pub(crate) fn create_new_numbered(
    dir: &Path,
    stem: &str,
    extension: &str,
) -> io::Result<(File, PathBuf)> {
    std::fs::create_dir_all(dir)?;
    for attempt in 1..=MAX_STEM_ATTEMPTS {
        let name = if attempt == 1 {
            format!("{stem}.{extension}")
        } else {
            format!("{stem}-{attempt}.{extension}")
        };
        let path = dir.join(name);
        match File::create_new(&path) {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{MAX_STEM_ATTEMPTS} crash files already carry the stem {stem}"),
    ))
}

/// `<YYYYMMDD>T<HHMMSS>Z-<binary>-<pid>`: basic ISO 8601, whose lack of a
/// `:` is what makes the name legal on every target filesystem. Full
/// RFC 3339 precision lives in the report body instead.
pub(crate) fn report_stem(unix_seconds: i64, binary: &str, pid: u32) -> String {
    format!("{}-{binary}-{pid}", utc_stamp(unix_seconds))
}

/// `<YYYYMMDD>T<HHMMSS>Z`: the timestamp half of [`report_stem`], and the
/// one colon-free spelling of an instant this crate puts into a file name.
pub(crate) fn utc_stamp(unix_seconds: i64) -> String {
    format_utc(unix_seconds, "%Y%m%dT%H%M%SZ")
}

/// The same instant as an RFC 3339 UTC timestamp; outside years 1 to 9999,
/// the bare number of seconds.
pub fn rfc3339(unix_seconds: i64) -> String {
    format_utc(unix_seconds, "%Y-%m-%dT%H:%M:%SZ")
}

/// Civil arithmetic, because `jiff::Timestamp` ends more than a day before
/// year 9999 does.
fn format_utc(unix_seconds: i64, format: &str) -> String {
    jiff::civil::date(1970, 1, 1)
        .at(0, 0, 0, 0)
        .checked_add(jiff::SignedDuration::from_secs(unix_seconds))
        .ok()
        .filter(|utc| utc.year() >= 1)
        .map_or_else(
            || unix_seconds.to_string(),
            |utc| utc.strftime(format).to_string(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_stem_is_colon_free_basic_iso_8601() {
        assert_eq!(
            report_stem(1789482330, "focusforge-cli", 4242),
            "20260915T142530Z-focusforge-cli-4242"
        );
        assert_eq!(
            report_stem(1709208000, "focusforge-gui", 7),
            "20240229T120000Z-focusforge-gui-7"
        );
        assert!(!report_stem(0, "focusforge-cli", 1).contains(':'));
    }

    #[test]
    fn the_timestamp_half_of_a_stem_is_the_stem_without_its_binary_and_pid() {
        assert_eq!(utc_stamp(1789482330), "20260915T142530Z");
        assert!(
            report_stem(1789482330, "focusforge-cli", 4242).starts_with(&utc_stamp(1789482330))
        );
    }

    #[test]
    fn a_second_file_under_one_stem_is_numbered_rather_than_lost() {
        let dir = tempfile::tempdir().unwrap();
        let stem = "20260917T142530Z-focusforge-cli-7";

        let (mut first, first_path) = create_new_numbered(dir.path(), stem, "json").unwrap();
        first.write_all(b"first").unwrap();
        let (mut second, second_path) = create_new_numbered(dir.path(), stem, "json").unwrap();
        second.write_all(b"second").unwrap();
        let (_, third_path) = create_new_numbered(dir.path(), stem, "json").unwrap();

        assert_eq!(
            first_path.file_name().unwrap(),
            "20260917T142530Z-focusforge-cli-7.json"
        );
        assert_eq!(
            second_path.file_name().unwrap(),
            "20260917T142530Z-focusforge-cli-7-2.json"
        );
        assert_eq!(
            third_path.file_name().unwrap(),
            "20260917T142530Z-focusforge-cli-7-3.json"
        );
        assert_eq!(std::fs::read_to_string(&first_path).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(&second_path).unwrap(), "second");
    }

    #[test]
    fn a_stem_differing_only_in_pid_stays_unsuffixed() {
        let dir = tempfile::tempdir().unwrap();
        let (_, first) = create_new_numbered(
            dir.path(),
            &report_stem(1789482330, "focusforge-cli", 7),
            "json",
        )
        .unwrap();
        let (_, second) = create_new_numbered(
            dir.path(),
            &report_stem(1789482330, "focusforge-cli", 8),
            "json",
        )
        .unwrap();

        assert_eq!(
            first.file_name().unwrap(),
            "20260915T142530Z-focusforge-cli-7.json"
        );
        assert_eq!(
            second.file_name().unwrap(),
            "20260915T142530Z-focusforge-cli-8.json"
        );
    }

    #[test]
    fn the_body_timestamp_keeps_full_rfc_3339_precision() {
        assert_eq!(rfc3339(1789482330), "2026-09-15T14:25:30Z");
        assert_eq!(rfc3339(1709208000), "2024-02-29T12:00:00Z");
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn both_spellings_agree_from_year_1_to_year_9999() {
        for (seconds, stamp, body) in [
            (-62_135_596_800, "00010101T000000Z", "0001-01-01T00:00:00Z"),
            (-1, "19691231T235959Z", "1969-12-31T23:59:59Z"),
            (0, "19700101T000000Z", "1970-01-01T00:00:00Z"),
            (1_709_208_000, "20240229T120000Z", "2024-02-29T12:00:00Z"),
            (1_798_761_599, "20261231T235959Z", "2026-12-31T23:59:59Z"),
            (253_402_300_799, "99991231T235959Z", "9999-12-31T23:59:59Z"),
        ] {
            assert_eq!(utc_stamp(seconds), stamp);
            assert_eq!(rfc3339(seconds), body);
        }
    }

    #[test]
    fn a_second_outside_years_1_to_9999_prints_as_raw_seconds() {
        for seconds in [i64::MIN, -62_135_596_801, 253_402_300_800, i64::MAX] {
            assert_eq!(utc_stamp(seconds), seconds.to_string());
            assert_eq!(rfc3339(seconds), seconds.to_string());
        }
    }
}
