// SPDX-License-Identifier: GPL-3.0-only

//! The `[performance]` table of `settings.toml` -- GPU processing on or off
//! and an optional ceiling on the host-memory and device budgets -- and the
//! pure view the Performance tab shows. A cap is kept as size text, in the
//! syntax of `--max-host-memory` and `--max-vram`
//! ([`focusforge_core::bytes::parse_byte_size`]); it can only lower a budget.
//! No `use slint::` anywhere in this file.

use std::num::NonZeroU64;
use std::path::Path;

use focusforge_core::bytes::parse_byte_size;
pub use focusforge_core::host::limit_allocator_retention;
use serde::Serialize;

use crate::settings::{self, WriteError};
use crate::texts::{Text, TextKey};

/// A budget ceiling: the text as typed and the byte count it parses to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cap {
    pub text: String,
    pub bytes: NonZeroU64,
}

/// What the Performance tab edits. `None` for a cap means no cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerformanceSettings {
    pub gpu: bool,
    pub max_host_memory: Option<Cap>,
    pub max_vram: Option<Cap>,
}

impl Default for PerformanceSettings {
    fn default() -> Self {
        PerformanceSettings {
            gpu: true,
            max_host_memory: None,
            max_vram: None,
        }
    }
}

impl PerformanceSettings {
    pub fn max_host_memory_bytes(&self) -> Option<u64> {
        self.max_host_memory.as_ref().map(|cap| cap.bytes.get())
    }

    pub fn max_vram_bytes(&self) -> Option<u64> {
        self.max_vram.as_ref().map(|cap| cap.bytes.get())
    }
}

/// Parses a cap field: empty (or blank) is no cap, anything else must be a
/// size [`parse_byte_size`] accepts and at least one byte.
pub fn parse_cap(text: &str) -> Result<Option<Cap>, String> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    let bytes = parse_byte_size(text)?;
    let bytes = NonZeroU64::new(bytes)
        .ok_or_else(|| format!("{text:?} is zero; a cap needs at least one byte"))?;
    Ok(Some(Cap {
        text: text.to_string(),
        bytes,
    }))
}

/// Loads `[performance]`. A file or table that is absent, unreadable or not
/// parsing reads as the defaults; an entry that is the wrong type or not a
/// valid cap falls back alone. Every fallback is logged.
pub fn load(config_dir: &Path) -> PerformanceSettings {
    let (settings, problems) = read_settings(config_dir);
    for problem in problems {
        tracing::warn!("{problem}");
    }
    settings
}

/// [`load`] without the logging: the settings and one line per fallback.
fn read_settings(config_dir: &Path) -> (PerformanceSettings, Vec<String>) {
    let defaults = PerformanceSettings::default();
    let (path, read) = settings::read(config_dir);
    let whole_file_problem = |what: &dyn std::fmt::Display| {
        (
            PerformanceSettings::default(),
            vec![format!(
                "{}: {what}, using the default performance settings",
                path.display()
            )],
        )
    };
    let src = match read {
        Ok(Some(src)) => src,
        Ok(None) => return (defaults, vec![]),
        Err(e) => return whole_file_problem(&format!("unreadable ({e})")),
    };
    let whole = match src.parse::<toml::Table>() {
        Ok(whole) => whole,
        Err(e) => return whole_file_problem(&format!("not valid TOML ({e})")),
    };
    let table = match whole.get("performance") {
        None => return (defaults, vec![]),
        Some(toml::Value::Table(table)) => table,
        Some(_) => return whole_file_problem(&"[performance] is not a table"),
    };

    let mut problems = Vec::new();
    let gpu = match table.get("gpu") {
        None => defaults.gpu,
        Some(toml::Value::Boolean(on)) => *on,
        Some(other) => {
            problems.push(format!(
                "[performance] gpu must be true or false, got {other}"
            ));
            defaults.gpu
        }
    };
    let mut cap_entry = |key: &str| match table.get(key) {
        None => None,
        Some(toml::Value::String(text)) => parse_cap(text).unwrap_or_else(|e| {
            problems.push(format!("[performance] {key}: {e}"));
            None
        }),
        Some(other) => {
            problems.push(format!(
                "[performance] {key} must be a size string, got {other}"
            ));
            None
        }
    };
    let max_host_memory = cap_entry("max-host-memory");
    let max_vram = cap_entry("max-vram");
    (
        PerformanceSettings {
            gpu,
            max_host_memory,
            max_vram,
        },
        problems,
    )
}

/// Writes `settings` as `settings.toml`'s `[performance]` table, only the
/// caps that are set; every other table is left as it was.
pub fn save(config_dir: &Path, settings: &PerformanceSettings) -> Result<(), WriteError> {
    #[derive(Serialize)]
    struct File<'a> {
        gpu: bool,
        #[serde(rename = "max-host-memory", skip_serializing_if = "Option::is_none")]
        max_host_memory: Option<&'a str>,
        #[serde(rename = "max-vram", skip_serializing_if = "Option::is_none")]
        max_vram: Option<&'a str>,
    }
    fn text(cap: &Option<Cap>) -> Option<&str> {
        cap.as_ref().map(|cap| cap.text.as_str())
    }
    let table = settings::to_table(&File {
        gpu: settings.gpu,
        max_host_memory: text(&settings.max_host_memory),
        max_vram: text(&settings.max_vram),
    });
    settings::write_table(config_dir, "performance", table).map(|_| ())
}

/// The device budget as far as this session has learned it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceState {
    /// No run has tried the GPU yet.
    NotProbed,
    /// The most a VRAM cap can name, in bytes; `None` on an integrated adapter,
    /// whose budget is fixed and a cap can only lower.
    Ready(Option<u64>),
    /// A run tried the GPU and found no usable adapter.
    NoAdapter,
}

impl DeviceState {
    /// The most a VRAM cap can name; unknown before a probe.
    pub fn maximum(self) -> Option<u64> {
        match self {
            DeviceState::Ready(bytes) => bytes,
            DeviceState::NotProbed | DeviceState::NoAdapter => None,
        }
    }
}

/// The unit of a cap row's number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapUnit {
    Mib,
    Gib,
}

impl CapUnit {
    pub const fn label(self) -> &'static str {
        match self {
            CapUnit::Mib => "MiB",
            CapUnit::Gib => "GiB",
        }
    }

    pub fn from_label(label: &str) -> Option<CapUnit> {
        [CapUnit::Mib, CapUnit::Gib]
            .into_iter()
            .find(|unit| unit.label() == label)
    }

    const fn bytes(self) -> u64 {
        match self {
            CapUnit::Mib => 1 << 20,
            CapUnit::Gib => 1 << 30,
        }
    }
}

/// What a cap row shows beyond its stored cap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapNotes {
    /// Size text the user confirmed that is not a cap. The stored cap stays as
    /// it was; the row shows this text in the failure tone.
    pub rejected: Option<String>,
    /// The line under the row naming the maximum a confirmed number exceeded.
    pub limit: Option<Text>,
    /// The unit picked while the row had no number to keep it in.
    pub unit: Option<CapUnit>,
}

/// One cap row as the tab draws it: a number, a unit and the line under it.
#[derive(Debug, Clone, PartialEq)]
pub struct CapField {
    /// The number shown; empty while the placeholder shows.
    pub text: String,
    /// Shown while `text` is empty.
    pub placeholder: Text,
    pub unit: CapUnit,
    /// The number does not make a cap.
    pub invalid: bool,
    /// False when the row is unavailable: one disabled box.
    pub enabled: bool,
    /// The error line under the row; empty when there is none.
    pub limit: Text,
    pub unit_open: bool,
}

/// Everything the Performance tab shows, as texts and flags.
#[derive(Debug, Clone, PartialEq)]
pub struct PerformanceView {
    pub gpu: bool,
    /// False once a run found no adapter: the switch then shows the stored
    /// value, disabled.
    pub gpu_enabled: bool,
    /// The last run's backend account without its `fusion backend: ` prefix;
    /// empty before any run.
    pub backend: Text,
    pub host_cap: CapField,
    pub vram_cap: CapField,
    /// The VRAM cap changed after this session's budget settled; empty
    /// otherwise.
    pub note: Text,
}

/// The start of every `job::resolve_backend` line.
const BACKEND_PREFIX: &str = "fusion backend: ";

/// Builds the tab's view. `host_budget` is the uncapped derived host budget in
/// bytes, the default the host row shows and the most it takes;
/// `backend_line` is the last run's `job::resolve_backend` line.
pub fn view(
    settings: &PerformanceSettings,
    host_notes: &CapNotes,
    vram_notes: &CapNotes,
    host_budget: u64,
    device: DeviceState,
    backend_line: Option<&str>,
    vram_pending: bool,
) -> PerformanceView {
    let field =
        |stored: &Option<Cap>, notes: &CapNotes, default: Option<u64>, placeholder: Text| {
            let (text, unit) = if let Some(rejected) = &notes.rejected {
                split_labelled(rejected).unwrap_or_else(|| (rejected.clone(), CapUnit::Gib))
            } else if let Some(cap) = stored {
                split_cap(cap)
            } else if let Some(bytes) = default {
                let (number, unit) = floor_to_unit(bytes);
                (number.to_string(), unit)
            } else {
                (String::new(), notes.unit.unwrap_or(CapUnit::Gib))
            };
            CapField {
                text,
                placeholder,
                unit,
                invalid: notes.rejected.is_some(),
                enabled: true,
                limit: notes.limit.clone().unwrap_or_else(|| Text::plain("")),
                unit_open: false,
            }
        };
    let vram_cap = match device {
        DeviceState::NoAdapter => CapField {
            text: String::new(),
            placeholder: Text::new(TextKey::VramUnavailable),
            unit: CapUnit::Gib,
            invalid: false,
            enabled: false,
            limit: Text::plain(""),
            unit_open: false,
        },
        DeviceState::NotProbed => field(
            &settings.max_vram,
            vram_notes,
            None,
            Text::new(TextKey::VramNotProbed),
        ),
        DeviceState::Ready(bytes) => field(&settings.max_vram, vram_notes, bytes, Text::plain("")),
    };
    PerformanceView {
        gpu: settings.gpu,
        gpu_enabled: device != DeviceState::NoAdapter,
        backend: backend_line.map_or_else(|| Text::plain(""), backend_text),
        host_cap: field(
            &settings.max_host_memory,
            host_notes,
            Some(host_budget),
            Text::plain(""),
        ),
        vram_cap,
        note: if vram_pending {
            Text::new(TextKey::VramAfterRestart)
        } else {
            Text::plain("")
        },
    }
}

/// The Backend row's words for a `job::resolve_backend` line: which
/// processor the last run used and, for the CPU, why.
fn backend_text(line: &str) -> Text {
    let account = line.strip_prefix(BACKEND_PREFIX).unwrap_or(line);
    if let Some(gpu) = account.strip_prefix("gpu") {
        return match gpu.split_once("adapter selected: ") {
            Some((_, adapter)) => {
                let name = adapter.split(" (backend=").next().unwrap_or(adapter);
                Text::new(TextKey::BackendGpuAdapter).value(name)
            }
            None => Text::new(TextKey::BackendGpu),
        };
    }
    let Some(reason) = account.strip_prefix("cpu — ") else {
        return Text::plain(account);
    };
    if reason == "GPU processing is off" {
        Text::new(TextKey::BackendCpuOff)
    } else if reason.starts_with("the GPU device was lost") {
        Text::new(TextKey::BackendCpuLost)
    } else if let Some(id) = reason.strip_suffix(" has no GPU implementation") {
        Text::new(TextKey::BackendCpuAlgorithm).method(id, crate::checkpoints::algorithm_label(id))
    } else if reason.contains("measured CPU") {
        Text::new(TextKey::BackendCpuFaster)
    } else if reason.starts_with("only a software adapter") || reason.starts_with("no usable GPU") {
        Text::new(TextKey::BackendCpuNoGpu)
    } else {
        Text::new(TextKey::BackendCpu)
    }
}

/// What a confirmed number and unit store, and the line to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FittedCap {
    /// `None`: no cap, the row returns to its default.
    pub cap: Option<Cap>,
    /// Names the maximum when the number was above it.
    pub limit: Option<Text>,
}

/// Turns a confirmed `number` in `unit` into the cap to store. An empty
/// number, or a size at or above `max` (`None` when it is not known), is no
/// cap; a size above `max` also yields the line naming it. A number that is
/// zero or too large for a byte count is refused.
pub fn fit_cap(number: &str, unit: CapUnit, max: Option<u64>) -> Result<FittedCap, String> {
    let number = number.trim();
    if number.is_empty() {
        return Ok(FittedCap {
            cap: None,
            limit: None,
        });
    }
    let cap = parse_cap(&format!("{number}{}", unit.label()))?
        .expect("a non-empty size text parses to a cap");
    match max {
        Some(max) if cap.bytes.get() >= max => Ok(FittedCap {
            cap: None,
            limit: (cap.bytes.get() > max)
                .then(|| Text::new(TextKey::MemoryMaxPossible).value(format_bytes(max))),
        }),
        _ => Ok(FittedCap {
            cap: Some(cap),
            limit: None,
        }),
    }
}

/// `text` as digits followed by a MiB or GiB suffix, in the number and unit a
/// row shows.
fn split_labelled(text: &str) -> Option<(String, CapUnit)> {
    let lower = text.trim().to_ascii_lowercase();
    [CapUnit::Mib, CapUnit::Gib].into_iter().find_map(|unit| {
        let number = lower
            .strip_suffix(&unit.label().to_ascii_lowercase())?
            .trim_end();
        let digits = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| (number.to_string(), unit))
    })
}

/// A stored cap as a row's number and unit: its own MiB or GiB suffix, else
/// GiB when it is a whole number of them, else MiB floored.
fn split_cap(cap: &Cap) -> (String, CapUnit) {
    split_labelled(&cap.text).unwrap_or_else(|| {
        let bytes = cap.bytes.get();
        let unit = if bytes.is_multiple_of(CapUnit::Gib.bytes()) {
            CapUnit::Gib
        } else {
            CapUnit::Mib
        };
        ((bytes / unit.bytes()).to_string(), unit)
    })
}

/// A budget as a whole number: GiB from a gibibyte up and MiB below, floored.
fn floor_to_unit(bytes: u64) -> (u64, CapUnit) {
    let unit = if bytes >= CapUnit::Gib.bytes() {
        CapUnit::Gib
    } else {
        CapUnit::Mib
    };
    (bytes / unit.bytes(), unit)
}

/// One decimal, GiB from a gibibyte up and MiB below.
fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = (1u64 << 20) as f64;
    const GIB: f64 = (1u64 << 30) as f64;
    let bytes = bytes as f64;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes / GIB)
    } else {
        format!("{:.1} MiB", bytes / MIB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings;
    use crate::texts::{Text, TextKey, english, render};
    use std::fs;

    const CAPS: [&str; 4] = ["", "1", "2GiB", "18446744073709551615"];

    fn cap(text: &str) -> Option<Cap> {
        parse_cap(text).unwrap()
    }

    fn write_settings(dir: &Path, text: &str) {
        fs::write(dir.join(settings::FILE_NAME), text).unwrap();
    }

    fn stored(dir: &Path) -> String {
        settings::read(dir).1.unwrap().unwrap()
    }

    #[test]
    fn parse_cap_reads_the_cli_size_syntax() {
        assert_eq!(parse_cap(""), Ok(None));
        assert_eq!(parse_cap("  "), Ok(None));
        let two_gib = parse_cap("2GiB").unwrap().unwrap();
        assert_eq!(two_gib.text, "2GiB");
        assert_eq!(two_gib.bytes.get(), 2 << 30);
        assert_eq!(cap("1 MB").unwrap().bytes.get(), 1_000_000);
        for bad in ["0", "0GiB", "8G", "1.5GiB", "-1", "abc"] {
            assert!(parse_cap(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn performance_settings_default_is_gpu_on_without_caps() {
        let defaults = PerformanceSettings::default();
        assert!(defaults.gpu);
        assert_eq!(defaults.max_host_memory_bytes(), None);
        assert_eq!(defaults.max_vram_bytes(), None);
    }

    #[test]
    fn performance_settings_round_trip_every_combination() {
        for gpu in [true, false] {
            for host in CAPS {
                for vram in CAPS {
                    let dir = tempfile::tempdir().unwrap();
                    let original = PerformanceSettings {
                        gpu,
                        max_host_memory: cap(host),
                        max_vram: cap(vram),
                    };
                    save(dir.path(), &original).unwrap();
                    assert_eq!(load(dir.path()), original, "{gpu} {host:?} {vram:?}");
                }
            }
        }
    }

    #[test]
    fn performance_settings_save_writes_only_the_set_caps() {
        let dir = tempfile::tempdir().unwrap();
        save(
            dir.path(),
            &PerformanceSettings {
                gpu: false,
                max_host_memory: cap("2GiB"),
                max_vram: None,
            },
        )
        .unwrap();
        assert_eq!(
            stored(dir.path()),
            "[performance]\ngpu = false\nmax-host-memory = \"2GiB\"\n"
        );
    }

    #[test]
    fn performance_settings_save_leaves_hand_edited_siblings_byte_identical() {
        let before = "# my notes\n[recent]\nentries = [] # none yet\n\n";
        let input = "[input]\nzoom = 1\n\n";
        let export = "# export by hand\n[export]\nformat = \"png\"\n";
        let changed = PerformanceSettings {
            gpu: false,
            max_host_memory: cap("512MiB"),
            max_vram: cap("1"),
        };

        let dir = tempfile::tempdir().unwrap();
        let original = format!("{before}{input}{export}");
        write_settings(dir.path(), &original);
        save(dir.path(), &changed).unwrap();
        assert!(stored(dir.path()).starts_with(&original));
        assert_eq!(load(dir.path()), changed);

        let dir = tempfile::tempdir().unwrap();
        write_settings(
            dir.path(),
            &format!("{before}[performance]\ngpu = true\n\n{input}{export}"),
        );
        save(dir.path(), &changed).unwrap();
        let text = stored(dir.path());
        for sibling in [before, input, export] {
            assert!(text.contains(sibling), "{sibling:?} changed in {text:?}");
        }
        assert_eq!(load(dir.path()), changed);
    }

    #[test]
    fn performance_settings_save_refuses_an_unparseable_file() {
        let dir = tempfile::tempdir().unwrap();
        let broken = "[performance\ngpu = ";
        write_settings(dir.path(), broken);
        assert!(matches!(
            save(dir.path(), &PerformanceSettings::default()),
            Err(WriteError::Parse { .. })
        ));
        assert_eq!(stored(dir.path()), broken);
    }

    #[test]
    fn performance_settings_missing_file_and_table_load_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            read_settings(dir.path()),
            (PerformanceSettings::default(), vec![])
        );
        write_settings(dir.path(), "[recent]\nentries = []\n");
        assert_eq!(
            read_settings(dir.path()),
            (PerformanceSettings::default(), vec![])
        );
    }

    /// `[performance]` with `body`, loaded: the settings and the problems.
    fn load_body(body: &str) -> (PerformanceSettings, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        write_settings(dir.path(), &format!("[performance]\n{body}"));
        read_settings(dir.path())
    }

    #[test]
    fn performance_settings_fallback_malformed_table() {
        for text in ["[performance\ngpu = false\n", "performance = 3\n"] {
            let dir = tempfile::tempdir().unwrap();
            write_settings(dir.path(), text);
            let (settings, problems) = read_settings(dir.path());
            assert_eq!(settings, PerformanceSettings::default(), "{text:?}");
            assert_eq!(problems.len(), 1, "{text:?}: {problems:?}");
        }
    }

    #[test]
    fn performance_settings_fallback_wrong_types() {
        let (settings, problems) =
            load_body("gpu = \"yes\"\nmax-vram = 8\nmax-host-memory = \"1GiB\"\n");
        assert_eq!(
            settings,
            PerformanceSettings {
                gpu: true,
                max_host_memory: cap("1GiB"),
                max_vram: None,
            }
        );
        assert_eq!(problems.len(), 2, "{problems:?}");
    }

    #[test]
    fn performance_settings_fallback_zero_cap() {
        for zero in ["0", "0GiB"] {
            let (settings, problems) = load_body(&format!(
                "gpu = false\nmax-vram = \"{zero}\"\nmax-host-memory = \"1GiB\"\n"
            ));
            assert_eq!(
                settings,
                PerformanceSettings {
                    gpu: false,
                    max_host_memory: cap("1GiB"),
                    max_vram: None,
                },
                "{zero}"
            );
            assert_eq!(problems.len(), 1, "{zero}: {problems:?}");
        }
    }

    #[test]
    fn performance_settings_fallback_unparseable_cap() {
        for bad in ["8G", "1.5GiB", "-1"] {
            let (settings, problems) = load_body(&format!(
                "gpu = false\nmax-host-memory = \"{bad}\"\nmax-vram = \"2GiB\"\n"
            ));
            assert_eq!(
                settings,
                PerformanceSettings {
                    gpu: false,
                    max_host_memory: None,
                    max_vram: cap("2GiB"),
                },
                "{bad}"
            );
            assert_eq!(problems.len(), 1, "{bad}: {problems:?}");
        }
    }

    #[test]
    fn performance_settings_fallback_unreadable_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(settings::FILE_NAME)).unwrap();
        let (settings, problems) = read_settings(dir.path());
        assert_eq!(settings, PerformanceSettings::default());
        assert_eq!(problems.len(), 1, "{problems:?}");
    }

    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;

    /// An empty line.
    fn none() -> Text {
        Text::plain("")
    }

    fn max_line(size: &str) -> Text {
        Text::new(TextKey::MemoryMaxPossible).value(size)
    }

    fn view_of(
        settings: &PerformanceSettings,
        notes: &CapNotes,
        host_budget: u64,
        device: DeviceState,
    ) -> PerformanceView {
        view(settings, notes, notes, host_budget, device, None, false)
    }

    fn default_view(device: DeviceState) -> PerformanceView {
        view_of(
            &PerformanceSettings::default(),
            &CapNotes::default(),
            48 * GIB,
            device,
        )
    }

    /// The host row for a stored cap (or none) under a host budget.
    fn host_row(stored: Option<&str>, host_budget: u64) -> CapField {
        let settings = PerformanceSettings {
            max_host_memory: stored.and_then(cap),
            ..PerformanceSettings::default()
        };
        view_of(
            &settings,
            &CapNotes::default(),
            host_budget,
            DeviceState::NotProbed,
        )
        .host_cap
    }

    fn shown(field: &CapField) -> (&str, CapUnit) {
        (field.text.as_str(), field.unit)
    }

    #[test]
    fn cap_row_splits_stored_text_into_number_and_unit() {
        use CapUnit::{Gib, Mib};
        for (stored, expected) in [
            ("8GiB", ("8", Gib)),
            ("512MiB", ("512", Mib)),
            ("1 GiB", ("1", Gib)),
            ("512mib", ("512", Mib)),
            // Another suffix: whole GiB show as GiB, anything else in MiB floored.
            ("2TiB", ("2048", Gib)),
            ("1073741824", ("1", Gib)),
            ("1500MB", ("1430", Mib)),
            ("1048576", ("1", Mib)),
            ("1 MB", ("0", Mib)),
            ("4096", ("0", Mib)),
        ] {
            let field = host_row(Some(stored), 48 * GIB);
            assert_eq!(shown(&field), expected, "{stored:?}");
            assert!(!field.invalid, "{stored:?}");
            assert_eq!(field.limit, none(), "{stored:?}");
        }
    }

    #[test]
    fn cap_row_keeps_a_stored_cap_above_the_current_budget() {
        let field = host_row(Some("8GiB"), 4 * GIB);
        assert_eq!(shown(&field), ("8", CapUnit::Gib));
        assert_eq!(field.limit, none(), "the line follows a commit only");
    }

    #[test]
    fn cap_row_shows_the_default_budget_without_a_cap() {
        use CapUnit::{Gib, Mib};
        for (budget, expected) in [
            (48 * GIB + GIB * 2 / 5, ("48", Gib)),
            (GIB, ("1", Gib)),
            (GIB - 1, ("1023", Mib)),
            (300 * MIB, ("300", Mib)),
        ] {
            let host = host_row(None, budget);
            assert_eq!(shown(&host), expected, "host {budget}");
            assert!(host.enabled && !host.invalid);
            assert_eq!(host.limit, none());
            let vram = default_view(DeviceState::Ready(Some(budget))).vram_cap;
            assert_eq!(shown(&vram), expected, "vram {budget}");
            assert!(vram.enabled && !vram.invalid);
            assert_eq!(vram.limit, none());
        }
    }

    #[test]
    fn cap_row_without_a_known_budget_shows_the_placeholder_and_the_picked_unit() {
        let field = default_view(DeviceState::NotProbed).vram_cap;
        assert_eq!(shown(&field), ("", CapUnit::Gib));
        assert_eq!(field.placeholder, Text::new(TextKey::VramNotProbed));
        assert_eq!(english(&field.placeholder), "Not known yet");
        assert!(field.enabled);

        let notes = CapNotes {
            unit: Some(CapUnit::Mib),
            ..CapNotes::default()
        };
        let picked = view_of(
            &PerformanceSettings::default(),
            &notes,
            GIB,
            DeviceState::NotProbed,
        )
        .vram_cap;
        assert_eq!(shown(&picked), ("", CapUnit::Mib));
    }

    #[test]
    fn cap_row_shows_refused_text_in_the_failure_tone_and_the_limit_line() {
        let settings = PerformanceSettings {
            max_host_memory: cap("2GiB"),
            ..PerformanceSettings::default()
        };
        for (refused, expected) in [
            ("0MiB", ("0", CapUnit::Mib)),
            (
                "99999999999999999999GiB",
                ("99999999999999999999", CapUnit::Gib),
            ),
            ("8G", ("8G", CapUnit::Gib)),
        ] {
            let notes = CapNotes {
                rejected: Some(refused.to_string()),
                ..CapNotes::default()
            };
            let field = view_of(&settings, &notes, 48 * GIB, DeviceState::NotProbed).host_cap;
            assert_eq!(shown(&field), expected, "{refused:?}");
            assert!(field.invalid, "{refused:?}");
        }

        let notes = CapNotes {
            limit: Some(max_line("48.0 GiB")),
            ..CapNotes::default()
        };
        let field = view_of(&settings, &notes, 48 * GIB, DeviceState::NotProbed).host_cap;
        assert_eq!(field.limit, max_line("48.0 GiB"));
        assert!(!field.invalid);
    }

    #[test]
    fn fit_cap_clamps_above_the_maximum_and_names_it() {
        use CapUnit::{Gib, Mib};
        let fit = |number, unit, max| fit_cap(number, unit, max).unwrap();
        let stores = |text: &str| FittedCap {
            cap: cap(text),
            limit: None,
        };
        let no_cap_with = |size: &str| FittedCap {
            cap: None,
            limit: Some(max_line(size)),
        };
        let ten = Some(10 * GIB);

        assert_eq!(fit("9", Gib, ten), stores("9GiB"));
        assert_eq!(fit("10239", Mib, ten), stores("10239MiB"));
        assert_eq!(fit("12", Gib, ten), no_cap_with("10.0 GiB"));
        assert_eq!(fit("10241", Mib, ten), no_cap_with("10.0 GiB"));
        assert_eq!(fit("800", Mib, Some(700 * MIB)), no_cap_with("700.0 MiB"));
        for (number, unit, max, line) in [
            ("12", Gib, ten, "Max 10.0 GiB possible."),
            ("800", Mib, Some(700 * MIB), "Max 700.0 MiB possible."),
        ] {
            let limit = fit(number, unit, max).limit.unwrap();
            assert_eq!(english(&limit), line);
        }
        assert_eq!(
            fit("10", Gib, ten),
            FittedCap {
                cap: None,
                limit: None
            },
            "exactly the maximum is no cap and needs no line"
        );
        assert_eq!(fit("12", Gib, None), stores("12GiB"), "no maximum known");
        assert_eq!(
            fit("1000000", Gib, None),
            stores("1000000GiB"),
            "no maximum known"
        );
    }

    #[test]
    fn fit_cap_empty_number_is_no_cap_and_unusable_numbers_are_refused() {
        for blank in ["", "  "] {
            assert_eq!(
                fit_cap(blank, CapUnit::Gib, Some(GIB)),
                Ok(FittedCap {
                    cap: None,
                    limit: None
                })
            );
        }
        let zero = fit_cap("0", CapUnit::Mib, Some(GIB)).unwrap_err();
        assert!(zero.contains("zero"), "{zero}");
        let huge = fit_cap("18446744073709551615", CapUnit::Gib, None).unwrap_err();
        assert!(huge.contains("overflow"), "{huge}");
    }

    #[test]
    fn performance_settings_view_before_any_run() {
        let v = default_view(DeviceState::NotProbed);
        assert!(v.gpu && v.gpu_enabled);
        assert_eq!(v.backend, none());
        assert_eq!(english(&v.backend), "");
        assert_eq!(shown(&v.host_cap), ("48", CapUnit::Gib));
        assert_eq!(shown(&v.vram_cap), ("", CapUnit::Gib));
        assert_eq!(v.vram_cap.placeholder, Text::new(TextKey::VramNotProbed));
        for field in [&v.host_cap, &v.vram_cap] {
            assert!(field.enabled && !field.invalid && !field.unit_open);
            assert_eq!(field.limit, none());
        }
        assert_eq!(v.note, none());
    }

    #[test]
    fn performance_settings_view_without_an_adapter() {
        let settings = PerformanceSettings {
            gpu: false,
            max_vram: cap("2GiB"),
            ..PerformanceSettings::default()
        };
        let v = view_of(
            &settings,
            &CapNotes::default(),
            48 * GIB,
            DeviceState::NoAdapter,
        );
        assert!(!v.gpu, "the switch keeps the stored value");
        assert!(!v.gpu_enabled);
        assert_eq!(
            v.vram_cap,
            CapField {
                text: String::new(),
                placeholder: Text::new(TextKey::VramUnavailable),
                unit: CapUnit::Gib,
                invalid: false,
                enabled: false,
                limit: none(),
                unit_open: false,
            },
            "one disabled box, the stored cap not shown"
        );
        assert_eq!(english(&v.vram_cap.placeholder), "Unavailable");
        assert!(v.host_cap.enabled, "the host cap row is unchanged");
    }

    #[test]
    fn the_backend_row_words_the_line_the_observer_keeps_after_a_verdict() {
        use focusforge_core::pipeline::StageObserver;
        use focusforge_gpu::device_choice::{MARGIN, choose, verdict};

        let resolved = "fusion backend: gpu — adapter selected: Radeon RX 7600 \
                        (backend=Vulkan, driver=radv, driver_info=Mesa); using the GPU path";
        let row = |integrated: bool, cpu: f64, gpu: f64| {
            let observer = crate::job::GuiObserver::new();
            observer.set_backend_line(resolved.to_string());
            let chosen = if integrated {
                verdict(cpu, gpu, MARGIN)
            } else {
                choose(
                    false,
                    "key",
                    None,
                    || Err("never sampled".into()),
                    |_| Err("never measured".into()),
                )
            };
            observer.device_choice(chosen.device, &chosen.reason);
            let line = observer.backend_line().expect("the observer keeps a line");
            (english(&backend_text(&line)), line)
        };
        let (discrete, line) = row(false, 0.0, 0.0);
        assert_eq!(discrete, "Graphics card (Radeon RX 7600)", "{line}");
        let (gpu, line) = row(true, 10.0, 25.0);
        assert_eq!(gpu, "Graphics card (Radeon RX 7600)", "{line}");
        assert!(line.contains("CPU 10.00 Mpx/s, GPU 25.00"), "{line}");
        let (cpu, line) = row(true, 25.0, 10.0);
        assert_eq!(
            cpu, "Processor (faster than the graphics card here)",
            "{line}"
        );
        assert!(line.contains("CPU 25.00 Mpx/s, GPU 10.00"), "{line}");
        let measured_again = line.replacen(
            "measured CPU",
            "the CPU path's real rate fell to 80.00 from 100.00 Mpx·frames/s over 3 runs; measured CPU",
            1,
        );
        assert_ne!(measured_again, line);
        assert_eq!(english(&backend_text(&measured_again)), cpu);
    }

    #[test]
    fn performance_settings_view_shows_the_stored_caps() {
        let settings = PerformanceSettings {
            max_host_memory: cap("2GiB"),
            max_vram: cap("512MiB"),
            ..PerformanceSettings::default()
        };
        let v = view_of(
            &settings,
            &CapNotes::default(),
            48 * GIB,
            DeviceState::Ready(Some(8 * GIB)),
        );
        assert_eq!(shown(&v.host_cap), ("2", CapUnit::Gib));
        assert_eq!(shown(&v.vram_cap), ("512", CapUnit::Mib));
    }

    fn backend(line: Option<&str>) -> Text {
        view(
            &PerformanceSettings::default(),
            &CapNotes::default(),
            &CapNotes::default(),
            GIB,
            DeviceState::NotProbed,
            line,
            false,
        )
        .backend
    }

    #[test]
    fn performance_settings_view_words_the_backend_line() {
        let key = Text::new;
        for (line, text, words) in [
            (
                "fusion backend: cpu — GPU processing is off",
                key(TextKey::BackendCpuOff),
                "Processor (graphics card off)",
            ),
            (
                "fusion backend: cpu — the GPU device was lost earlier in this session",
                key(TextKey::BackendCpuLost),
                "Processor (graphics card stopped responding)",
            ),
            (
                "fusion backend: gpu — adapter selected: Radeon RX 7600 (backend=Vulkan, \
                 driver=radv, driver_info=Mesa); using the GPU path",
                key(TextKey::BackendGpuAdapter).value("Radeon RX 7600"),
                "Graphics card (Radeon RX 7600)",
            ),
            (
                "fusion backend: gpu — ready",
                key(TextKey::BackendGpu),
                "Graphics card",
            ),
            (
                "fusion backend: cpu — only a software adapter (llvmpipe) is available; \
                 continuing on the CPU path",
                key(TextKey::BackendCpuNoGpu),
                "Processor (no graphics card found)",
            ),
            (
                "fusion backend: cpu — no usable GPU adapter; continuing on the CPU path",
                key(TextKey::BackendCpuNoGpu),
                "Processor (no graphics card found)",
            ),
            (
                "fusion backend: cpu — depth-map has no GPU implementation",
                key(TextKey::BackendCpuAlgorithm).method("depth-map", "Focus map"),
                "Processor (Focus map runs on it only)",
            ),
            (
                "fusion backend: cpu — readback failed; continuing on the CPU path",
                key(TextKey::BackendCpu),
                "Processor",
            ),
            (
                "fusion backend: something else",
                Text::plain("something else"),
                "something else",
            ),
        ] {
            let shown = backend(Some(line));
            assert_eq!(shown, text, "{line}");
            assert_eq!(english(&shown), words, "{line}");
        }
        assert_eq!(backend(None), none());
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn the_cpu_fallback_line_names_the_method_in_the_window_language() {
        crate::window_language::init_test_window();
        let app = crate::AppWindow::new().expect("the testing backend creates a window");
        let line = backend(Some(
            "fusion backend: cpu — weighted-average has no GPU implementation",
        ));
        assert_eq!(
            render(&app, &line),
            "Processor (Soft transitions runs on it only)"
        );

        crate::window_language::apply(Some("qps"));
        let shown = render(&app, &line);
        assert!(!shown.contains("Soft transitions"), "{shown:?}");
        assert!(!shown.contains("Processor"), "{shown:?}");
    }

    #[test]
    fn an_adapter_name_holding_placeholder_syntax_is_shown_literally() {
        let name = "{0} \u{dc}";
        let shown = backend(Some(&format!(
            "fusion backend: gpu — adapter selected: {name} (backend=Vulkan)"
        )));
        crate::window_language::init_test_window();
        let app = crate::AppWindow::new().expect("the testing backend creates a window");
        let plain = render(&app, &shown);
        assert_eq!(plain, format!("Graphics card ({name})"));
        crate::window_language::apply(Some("qps"));
        let pseudo = render(&app, &shown);
        assert_ne!(pseudo, plain);
        assert_eq!(pseudo.matches(name).count(), 1, "{pseudo:?}");
        assert_eq!(pseudo.matches("{0}").count(), 1, "{pseudo:?}");
    }

    #[test]
    fn performance_settings_view_notes_a_pending_vram_cap() {
        let v = view(
            &PerformanceSettings::default(),
            &CapNotes::default(),
            &CapNotes::default(),
            GIB,
            DeviceState::Ready(Some(GIB)),
            None,
            true,
        );
        assert_eq!(v.note, Text::new(TextKey::VramAfterRestart));
        assert_eq!(english(&v.note), "Applies after restart.");
    }

    #[test]
    fn a_ready_device_without_a_maximum_names_none_in_the_cap_row() {
        let vram = default_view(DeviceState::Ready(None)).vram_cap;
        assert_eq!(shown(&vram), ("", CapUnit::Gib));
        assert!(vram.enabled && !vram.invalid);

        let settings = PerformanceSettings {
            max_vram: cap("6GiB"),
            ..PerformanceSettings::default()
        };
        let stored = view_of(
            &settings,
            &CapNotes::default(),
            48 * GIB,
            DeviceState::Ready(None),
        )
        .vram_cap;
        assert_eq!(
            shown(&stored),
            ("6", CapUnit::Gib),
            "a cap is shown as stored"
        );
    }

    #[test]
    fn device_state_maximum_is_known_only_after_a_probe() {
        assert_eq!(DeviceState::Ready(Some(GIB)).maximum(), Some(GIB));
        assert_eq!(DeviceState::Ready(None).maximum(), None);
        assert_eq!(DeviceState::NotProbed.maximum(), None);
        assert_eq!(DeviceState::NoAdapter.maximum(), None);
    }
}
