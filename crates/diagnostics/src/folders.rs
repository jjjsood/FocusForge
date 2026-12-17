// SPDX-License-Identifier: GPL-3.0-only

//! The `[storage]` table of `settings.toml`: the folders the window and the
//! command line use for settings, logs, crash reports and working files, and
//! the choices that wait for the next start. Every key loads on its own; a
//! value that is not an absolute path (or a number or flag, where the key
//! holds one) is unset.

use std::path::{Path, PathBuf};

/// The settings file's name inside a settings folder.
pub const SETTINGS_FILE: &str = "settings.toml";

const WORKING: [&str; 2] = ["working_folder", "clear_working_folder"];
const LOG: [&str; 2] = ["log_folder", "clear_log_folder"];
const CRASH: [&str; 2] = ["crash_folder", "clear_crash_folder"];
const CRASH_SINCE: &str = "crash_folder_since";
const CRASH_FROM: &str = "crash_folder_from";
const SETTINGS_POINTER: &str = "settings_folder";
const MOVE_TO: &str = "move_settings_to";
const MOVE_KEEP_MINE: &str = "move_settings_keep_mine";

/// A folder setting and its pending clear. Both are absolute when set.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FolderSetting {
    pub folder: Option<PathBuf>,
    /// The folder whose FocusForge files the next start deletes.
    pub clear: Option<PathBuf>,
}

/// Everything `[storage]` holds.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StorageTable {
    pub working: FolderSetting,
    pub log: FolderSetting,
    pub crash: FolderSetting,
    /// UTC unix seconds of the crash folder's confirmation: reports older
    /// than this belong to the old folder.
    pub crash_since: Option<i64>,
    /// The crash folder in use at the confirmation: reports it receives
    /// afterwards move to the new folder.
    pub crash_from: Option<PathBuf>,
    /// At the default location: the folder the settings files live in.
    pub settings_folder: Option<PathBuf>,
    /// At the default location: the folder the next start moves them to.
    pub move_settings_to: Option<PathBuf>,
    /// Whether the move keeps the current settings over the target's own.
    pub move_settings_keep_mine: bool,
}

fn absolute_path(table: &toml::Table, key: &str) -> Option<PathBuf> {
    let path = PathBuf::from(table.get(key)?.as_str()?);
    (path.is_absolute() && !path.as_os_str().is_empty()).then_some(path)
}

fn setting(table: &toml::Table, keys: [&str; 2]) -> FolderSetting {
    FolderSetting {
        folder: absolute_path(table, keys[0]),
        clear: absolute_path(table, keys[1]),
    }
}

impl StorageTable {
    /// The table as it is written under `[storage]`; an unset key is left
    /// out.
    pub fn to_table(&self) -> toml::Table {
        let mut table = toml::Table::new();
        let mut put = |key: &str, value: Option<toml::Value>| {
            if let Some(value) = value {
                table.insert(key.to_string(), value);
            }
        };
        let path = |p: &Option<PathBuf>| {
            p.as_deref()
                .and_then(Path::to_str)
                .map(|text| toml::Value::String(text.to_string()))
        };
        for (keys, setting) in [
            (WORKING, &self.working),
            (LOG, &self.log),
            (CRASH, &self.crash),
        ] {
            put(keys[0], path(&setting.folder));
            put(keys[1], path(&setting.clear));
        }
        put(CRASH_SINCE, self.crash_since.map(toml::Value::Integer));
        put(CRASH_FROM, path(&self.crash_from));
        put(SETTINGS_POINTER, path(&self.settings_folder));
        put(MOVE_TO, path(&self.move_settings_to));
        put(
            MOVE_KEEP_MINE,
            self.move_settings_keep_mine
                .then_some(toml::Value::Boolean(true)),
        );
        table
    }
}

/// The `[storage]` table of a settings file's text; text that does not parse
/// holds nothing.
pub fn parse(text: &str) -> StorageTable {
    let Some(toml::Value::Table(table)) = text
        .parse::<toml::Table>()
        .ok()
        .and_then(|mut file| file.remove("storage"))
    else {
        return StorageTable::default();
    };
    StorageTable {
        working: setting(&table, WORKING),
        log: setting(&table, LOG),
        crash: setting(&table, CRASH),
        crash_since: table.get(CRASH_SINCE).and_then(toml::Value::as_integer),
        crash_from: absolute_path(&table, CRASH_FROM),
        settings_folder: absolute_path(&table, SETTINGS_POINTER),
        move_settings_to: absolute_path(&table, MOVE_TO),
        move_settings_keep_mine: table
            .get(MOVE_KEEP_MINE)
            .and_then(toml::Value::as_bool)
            .unwrap_or(false),
    }
}

/// The `[storage]` table of `<config_dir>/settings.toml`; a missing or
/// unreadable file holds nothing.
pub fn load(config_dir: &Path) -> StorageTable {
    std::fs::read_to_string(config_dir.join(SETTINGS_FILE))
        .map(|text| parse(&text))
        .unwrap_or_default()
}

/// Whether `dir` can be created and written; the check creates it.
pub fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".write-test-{}", std::process::id()));
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&probe, []))
        .and_then(|()| std::fs::remove_file(&probe))
        .is_ok()
}

/// The settings folder a start uses.
#[derive(Debug, PartialEq, Eq)]
pub struct SettingsFolder {
    /// The folder in use; `None` when the pointer names a missing folder.
    pub dir: Option<PathBuf>,
    /// The pointer's folder when it does not exist.
    pub missing: Option<PathBuf>,
}

/// `explicit` when given, with no pointer read; otherwise the folder the
/// default location's `[storage] settings_folder` names, or the default
/// itself without a pointer. A pointer to a missing folder leaves no folder.
pub fn settings_folder(explicit: Option<&Path>, default: Option<&Path>) -> SettingsFolder {
    if let Some(explicit) = explicit {
        return SettingsFolder {
            dir: Some(explicit.to_path_buf()),
            missing: None,
        };
    }
    let Some(default) = default else {
        return SettingsFolder {
            dir: None,
            missing: None,
        };
    };
    match load(default).settings_folder {
        Some(pointer) if pointer.is_dir() => SettingsFolder {
            dir: Some(pointer),
            missing: None,
        },
        Some(pointer) => SettingsFolder {
            dir: None,
            missing: Some(pointer),
        },
        None => SettingsFolder {
            dir: Some(default.to_path_buf()),
            missing: None,
        },
    }
}

/// The log and crash report folders a start uses, and the configured ones it
/// refused.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DiagnosticFolders {
    pub log_dir: Option<PathBuf>,
    pub crash_dir: Option<PathBuf>,
    pub refused_log: Option<PathBuf>,
    pub refused_crash: Option<PathBuf>,
}

/// Each folder is its `[storage]` key when that folder can be created and
/// written, else the one under `data_dir`. A pinned data directory ignores
/// the keys.
pub fn diagnostic_folders(
    data_dir: Option<&Path>,
    data_dir_pinned: bool,
    table: &StorageTable,
) -> DiagnosticFolders {
    let pick = |configured: &Option<PathBuf>, under: fn(&Path) -> PathBuf| {
        let fallback = data_dir.map(under);
        match configured.as_deref().filter(|_| !data_dir_pinned) {
            Some(dir) if writable(dir) => (Some(dir.to_path_buf()), None),
            Some(dir) => (fallback, Some(dir.to_path_buf())),
            None => (fallback, None),
        }
    };
    let (log_dir, refused_log) = pick(&table.log.folder, crate::log_dir);
    let (crash_dir, refused_crash) = pick(&table.crash.folder, crate::crash_dir);
    DiagnosticFolders {
        log_dir,
        crash_dir,
        refused_log,
        refused_crash,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    fn quoted(path: &Path) -> String {
        toml::Value::String(path.display().to_string()).to_string()
    }

    fn abs(name: &str) -> PathBuf {
        std::env::temp_dir().join("focusforge-folders").join(name)
    }

    // tier: synthetic; layer: core unit
    #[test]
    fn every_key_loads_on_its_own_and_other_values_are_unset() {
        type Read = fn(&StorageTable) -> Option<PathBuf>;
        let keys: [(&str, Read); 9] = [
            ("working_folder", |t| t.working.folder.clone()),
            ("clear_working_folder", |t| t.working.clear.clone()),
            ("log_folder", |t| t.log.folder.clone()),
            ("clear_log_folder", |t| t.log.clear.clone()),
            ("crash_folder", |t| t.crash.folder.clone()),
            ("clear_crash_folder", |t| t.crash.clear.clone()),
            ("settings_folder", |t| t.settings_folder.clone()),
            ("move_settings_to", |t| t.move_settings_to.clone()),
            ("crash_folder_from", |t| t.crash_from.clone()),
        ];
        let good = abs("good");
        for (key, read) in keys {
            let text = format!("[storage]\n{key} = {}\n", quoted(&good));
            let table = parse(&text);
            assert_eq!(read(&table), Some(good.clone()), "{key}");
            // Every other path key stays unset.
            for (other, other_read) in keys {
                if other != key {
                    assert_eq!(other_read(&table), None, "{key} sets {other}");
                }
            }
            for bad in ["\"\"", "\"relative/dir\"", "3", "[1]", "true"] {
                let table = parse(&format!("[storage]\n{key} = {bad}\n"));
                assert_eq!(read(&table), None, "{key} = {bad}");
            }
        }
        let table =
            parse("[storage]\ncrash_folder_since = 1700000000\nmove_settings_keep_mine = true\n");
        assert_eq!(table.crash_since, Some(1_700_000_000));
        assert!(table.move_settings_keep_mine);
        for bad in ["\"x\"", "[1]", "1.5", "true"] {
            let table = parse(&format!(
                "[storage]\ncrash_folder_since = {bad}\nmove_settings_keep_mine = {bad}\n"
            ));
            assert_eq!(table.crash_since, None, "since {bad}");
            assert_eq!(table.move_settings_keep_mine, bad == "true", "keep {bad}");
        }
        for source in [
            "",
            "[storage]\n",
            "storage = 3\n",
            "[appearance]\n",
            "[storage",
        ] {
            assert_eq!(parse(source), StorageTable::default(), "{source:?}");
        }
    }

    // tier: synthetic; layer: core unit
    #[test]
    fn a_table_written_with_to_table_loads_back_equal() {
        let full = StorageTable {
            working: FolderSetting {
                folder: Some(abs("w")),
                clear: Some(abs("w-old")),
            },
            log: FolderSetting {
                folder: Some(abs("l")),
                clear: None,
            },
            crash: FolderSetting {
                folder: None,
                clear: Some(abs("c-old")),
            },
            crash_since: Some(42),
            crash_from: Some(abs("c-from")),
            settings_folder: Some(abs("s")),
            move_settings_to: Some(abs("m")),
            move_settings_keep_mine: true,
        };
        for table in [full, StorageTable::default()] {
            let text = toml::to_string(&toml::Table::from_iter([(
                "storage".to_string(),
                toml::Value::Table(table.to_table()),
            )]))
            .unwrap();
            assert_eq!(parse(&text), table);
        }
    }

    // tier: synthetic; layer: core unit
    #[test]
    fn the_settings_folder_follows_a_pointer_to_an_existing_folder_only() {
        let default = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let write = |pointer: &str| {
            std::fs::write(
                default.path().join(SETTINGS_FILE),
                format!("[storage]\nsettings_folder = {pointer}\n"),
            )
            .unwrap();
        };
        let none = settings_folder(None, Some(default.path()));
        assert_eq!(none.dir.as_deref(), Some(default.path()));
        assert_eq!(none.missing, None);

        write(&quoted(target.path()));
        let followed = settings_folder(None, Some(default.path()));
        assert_eq!(followed.dir.as_deref(), Some(target.path()));

        let gone = target.path().join("gone");
        write(&quoted(&gone));
        let missing = settings_folder(None, Some(default.path()));
        assert_eq!((missing.dir, missing.missing), (None, Some(gone)));

        for bad in ["\"relative\"", "3", "\"\""] {
            write(bad);
            let found = settings_folder(None, Some(default.path()));
            assert_eq!(found.dir.as_deref(), Some(default.path()), "{bad}");
        }

        write(&quoted(target.path()));
        let explicit = tempfile::tempdir().unwrap();
        let wins = settings_folder(Some(explicit.path()), Some(default.path()));
        assert_eq!(wins.dir.as_deref(), Some(explicit.path()));
        assert_eq!(settings_folder(None, None).dir, None);
    }

    // tier: synthetic; layer: core unit
    #[test]
    fn diagnostic_folders_use_writable_keys_and_fall_back_otherwise() {
        let data = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let blocker = base.path().join("file");
        std::fs::write(&blocker, b"x").unwrap();
        let table = StorageTable {
            log: FolderSetting {
                folder: Some(base.path().join("new-logs")),
                clear: None,
            },
            crash: FolderSetting {
                folder: Some(blocker.join("crashes")),
                clear: None,
            },
            ..StorageTable::default()
        };

        let none = diagnostic_folders(Some(data.path()), false, &StorageTable::default());
        assert_eq!(none.log_dir, Some(crate::log_dir(data.path())));
        assert_eq!(none.crash_dir, Some(crate::crash_dir(data.path())));
        assert_eq!((none.refused_log, none.refused_crash), (None, None));

        let used = diagnostic_folders(Some(data.path()), false, &table);
        assert_eq!(used.log_dir, Some(base.path().join("new-logs")));
        assert!(
            base.path().join("new-logs").is_dir(),
            "the probe creates it"
        );
        assert_eq!(used.refused_log, None);
        assert_eq!(used.crash_dir, Some(crate::crash_dir(data.path())));
        assert_eq!(used.refused_crash, Some(blocker.join("crashes")));

        let pinned = diagnostic_folders(Some(data.path()), true, &table);
        assert_eq!(pinned.log_dir, Some(crate::log_dir(data.path())));
        assert_eq!((pinned.refused_log, pinned.refused_crash), (None, None));

        let no_data = diagnostic_folders(None, false, &StorageTable::default());
        assert_eq!((no_data.log_dir, no_data.crash_dir), (None, None));
    }
}
