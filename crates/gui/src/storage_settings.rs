// SPDX-License-Identifier: GPL-3.0-only

//! The `[storage]` table in `settings.toml`. Every save goes through
//! [`update`], which reads the whole table, edits it and writes every key
//! back, so one row's save never drops another row's keys.

use std::path::Path;

pub use focusforge_diagnostics::folders::{FolderSetting, StorageTable};

use crate::settings::{self, WriteError};

/// The `[storage]` table of `<config_dir>/settings.toml`; each key falls
/// back to unset on its own.
pub fn load(config_dir: &Path) -> StorageTable {
    focusforge_diagnostics::folders::load(config_dir)
}

/// Reads the table, applies `edit` and writes it back; an unset key is left
/// out.
pub fn update(config_dir: &Path, edit: impl FnOnce(&mut StorageTable)) -> Result<(), WriteError> {
    let mut table = load(config_dir);
    edit(&mut table);
    settings::write_table(config_dir, "storage", settings::to_table(&table.to_table())).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_from(source: &str) -> FolderSetting {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(settings::FILE_NAME), source).unwrap();
        load(dir.path()).working
    }

    fn quoted(path: &Path) -> String {
        toml::Value::String(path.display().to_string()).to_string()
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn absolute_keys_load_and_each_other_value_is_unset_on_its_own() {
        let base = tempfile::tempdir().unwrap();
        let (folder, clear) = (base.path().join("work"), base.path().join("old"));
        let both = format!(
            "[storage]\nworking_folder = {}\nclear_working_folder = {}\n",
            quoted(&folder),
            quoted(&clear)
        );
        assert_eq!(
            load_from(&both),
            FolderSetting {
                folder: Some(folder.clone()),
                clear: Some(clear.clone()),
            }
        );
        for bad in ["\"\"", "\"relative/dir\"", "3", "[1]"] {
            let bad_clear = format!(
                "[storage]\nworking_folder = {}\nclear_working_folder = {bad}\n",
                quoted(&folder)
            );
            assert_eq!(
                load_from(&bad_clear),
                FolderSetting {
                    folder: Some(folder.clone()),
                    clear: None,
                },
                "clear {bad}"
            );
            let bad_folder = format!(
                "[storage]\nworking_folder = {bad}\nclear_working_folder = {}\n",
                quoted(&clear)
            );
            assert_eq!(
                load_from(&bad_folder),
                FolderSetting {
                    folder: None,
                    clear: Some(clear.clone()),
                },
                "folder {bad}"
            );
        }
        for source in ["", "[storage]\n", "storage = 3\n", "[appearance]\n"] {
            assert_eq!(load_from(source), FolderSetting::default(), "{source:?}");
        }
        let absent = tempfile::tempdir().unwrap();
        assert_eq!(load(absent.path()), StorageTable::default());
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn save_round_trips_each_shape_beside_the_appearance_table() {
        let base = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(settings::FILE_NAME),
            "[appearance]\nreduce_motion = true\n",
        )
        .unwrap();
        let (folder, clear) = (base.path().join("work"), base.path().join("old"));
        for setting in [
            FolderSetting {
                folder: Some(folder.clone()),
                clear: Some(clear),
            },
            FolderSetting {
                folder: Some(folder),
                clear: None,
            },
            FolderSetting::default(),
        ] {
            update(dir.path(), |table| table.working = setting.clone()).unwrap();
            assert_eq!(load(dir.path()).working, setting);
            let text = std::fs::read_to_string(dir.path().join(settings::FILE_NAME)).unwrap();
            assert!(text.contains("reduce_motion = true"), "{text}");
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn update_of_one_row_keeps_every_other_key_and_table() {
        let base = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(settings::FILE_NAME),
            "[appearance]\nreduce_motion = true\n",
        )
        .unwrap();
        let at = |name: &str| base.path().join(name);
        let full = StorageTable {
            working: FolderSetting {
                folder: Some(at("w")),
                clear: Some(at("w-old")),
            },
            log: FolderSetting {
                folder: Some(at("l")),
                clear: Some(at("l-old")),
            },
            crash: FolderSetting {
                folder: Some(at("c")),
                clear: None,
            },
            crash_since: Some(7),
            crash_from: Some(at("c-from")),
            settings_folder: Some(at("s")),
            move_settings_to: Some(at("m")),
            move_settings_keep_mine: true,
        };
        update(dir.path(), |table| *table = full.clone()).unwrap();
        assert_eq!(load(dir.path()), full);

        let mut expected = full.clone();
        update(dir.path(), |table| table.working.folder = None).unwrap();
        expected.working.folder = None;
        assert_eq!(load(dir.path()), expected);

        update(dir.path(), |table| table.log = FolderSetting::default()).unwrap();
        expected.log = FolderSetting::default();
        assert_eq!(load(dir.path()), expected);

        update(dir.path(), |table| {
            table.crash_since = None;
            table.move_settings_keep_mine = false;
        })
        .unwrap();
        expected.crash_since = None;
        expected.move_settings_keep_mine = false;
        assert_eq!(load(dir.path()), expected);
        let text = std::fs::read_to_string(dir.path().join(settings::FILE_NAME)).unwrap();
        assert!(text.contains("reduce_motion = true"), "{text}");
    }
}
