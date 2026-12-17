// SPDX-License-Identifier: GPL-3.0-only

//! The folders a start uses: the settings folder, the log and crash report
//! folders, and the work that waits for the next start (a settings move, a
//! log or crash report clear, late crash reports moving to a new folder).
//! Nothing is logged here, because the subscriber does not exist yet;
//! [`StartFolders::outcomes`] carries what went wrong.

use std::io;
use std::path::{Path, PathBuf};

use focusforge_diagnostics::bundle::is_log_name;
use focusforge_diagnostics::crash_notice::split_at;
use focusforge_diagnostics::folders::{self, DiagnosticFolders, SETTINGS_FILE};

use crate::storage_settings;

/// The entries that make up a settings folder.
const ENTRIES: [&str; 3] = [SETTINGS_FILE, "capture-profiles", "capture-drivers.toml"];

/// What a start resolves from.
pub struct StartInputs<'a> {
    /// The `--config-dir` folder; it wins over the pointer and runs no move.
    pub explicit_config: Option<&'a Path>,
    /// The default settings folder, where the pointer lives.
    pub default_config: Option<&'a Path>,
    pub data_dir: Option<&'a Path>,
    /// `FOCUSFORGE_DATA_DIR` is set: the `[storage]` log and crash keys are
    /// ignored.
    pub data_dir_pinned: bool,
    /// Reads a copied file back to compare it with its source.
    pub read_back: fn(&Path) -> io::Result<Vec<u8>>,
}

/// Something a start could not do as asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartOutcome {
    LogFolderUnavailable {
        folder: PathBuf,
        fallback: Option<PathBuf>,
    },
    CrashFolderUnavailable {
        folder: PathBuf,
        fallback: Option<PathBuf>,
    },
    SettingsNotMoved {
        folder: PathBuf,
        old: PathBuf,
    },
    SettingsNotFound {
        folder: PathBuf,
    },
    /// A clear or a move of late crash reports left files behind in `folder`.
    OldFilesNotDeleted {
        folder: PathBuf,
    },
}

/// The folders in use and what happened on the way to them.
#[derive(Debug)]
pub struct StartFolders {
    /// The folder holding `settings.toml`; `None` when a pointer names a
    /// missing folder and the window runs on defaults.
    pub settings_dir: Option<PathBuf>,
    pub default_dir: Option<PathBuf>,
    pub diagnostics: DiagnosticFolders,
    pub outcomes: Vec<StartOutcome>,
}

/// The file's bytes: the usual [`StartInputs::read_back`].
pub fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    std::fs::read(path)
}

/// The folder the rig profiles and the confirmed-drivers list live in:
/// `--capture-config-dir`, else the `FOCUSFORGE_CONFIG_DIR` folder when that
/// variable is set, else the settings folder.
pub fn rig_folder(
    flag: Option<&Path>,
    from_variable: Option<&Path>,
    settings_dir: Option<&Path>,
) -> Option<PathBuf> {
    flag.or(from_variable)
        .or(settings_dir)
        .map(Path::to_path_buf)
}

/// Runs a pending settings move, resolves the three folders and performs the
/// clears and crash report moves waiting in `[storage]`. A crash report is late
/// when its stem time is at or after `crash_folder_since`.
pub fn start_folders(inputs: &StartInputs<'_>) -> StartFolders {
    let mut outcomes = Vec::new();
    if inputs.explicit_config.is_none()
        && let Some(default) = inputs.default_config
        && let Some(outcome) = run_pending_move(default, inputs.read_back)
    {
        outcomes.push(outcome);
    }

    let found = folders::settings_folder(inputs.explicit_config, inputs.default_config);
    if let Some(folder) = found.missing {
        outcomes.push(StartOutcome::SettingsNotFound { folder });
    }
    let settings_dir = found.dir;
    let table = settings_dir
        .as_deref()
        .map(folders::load)
        .unwrap_or_default();
    let diagnostics = folders::diagnostic_folders(inputs.data_dir, inputs.data_dir_pinned, &table);

    if let Some(folder) = diagnostics.refused_log.clone() {
        outcomes.push(StartOutcome::LogFolderUnavailable {
            folder,
            fallback: diagnostics.log_dir.clone(),
        });
    }
    if let Some(folder) = diagnostics.refused_crash.clone() {
        outcomes.push(StartOutcome::CrashFolderUnavailable {
            folder,
            fallback: diagnostics.crash_dir.clone(),
        });
    }

    if !inputs.data_dir_pinned {
        let in_use =
            |configured: &Option<PathBuf>, used: &Option<PathBuf>, refused: &Option<PathBuf>| {
                refused.is_none() && configured.is_some() && configured == used
            };
        if in_use(
            &table.log.folder,
            &diagnostics.log_dir,
            &diagnostics.refused_log,
        ) && let (Some(old), Some(new)) = (&table.log.clear, &diagnostics.log_dir)
            && !same_folder(old, new)
            && !remove_matching(old, is_log_name)
        {
            outcomes.push(StartOutcome::OldFilesNotDeleted {
                folder: old.clone(),
            });
        }
        if in_use(
            &table.crash.folder,
            &diagnostics.crash_dir,
            &diagnostics.refused_crash,
        ) && let (Some(old), Some(new), Some(since)) = (
            table.crash.clear.as_ref().or(table.crash_from.as_ref()),
            &diagnostics.crash_dir,
            table.crash_since,
        ) && !same_folder(old, new)
            && !carry_crash_reports(old, new, since, table.crash.clear.is_some())
        {
            outcomes.push(StartOutcome::OldFilesNotDeleted {
                folder: old.clone(),
            });
        }
        let spent = table.log.clear.is_some()
            || table.crash.clear.is_some()
            || table.crash_since.is_some()
            || table.crash_from.is_some();
        if spent && let Some(dir) = settings_dir.as_deref() {
            // A drop that fails leaves keys the next start runs again harmlessly.
            let _ = storage_settings::update(dir, |table| {
                table.log.clear = None;
                table.crash.clear = None;
                table.crash_since = None;
                table.crash_from = None;
            });
        }
    }

    StartFolders {
        settings_dir,
        default_dir: inputs.default_config.map(Path::to_path_buf),
        diagnostics,
        outcomes,
    }
}

fn same_folder(a: &Path, b: &Path) -> bool {
    match (std::path::absolute(a), std::path::absolute(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Deletes the regular files of `dir` whose name `matches`; whether none
/// remains. A folder that does not exist holds nothing.
fn remove_matching(dir: &Path, matches: impl Fn(&str) -> bool) -> bool {
    let read = match std::fs::read_dir(dir) {
        Ok(read) => read,
        Err(e) => return e.kind() == io::ErrorKind::NotFound,
    };
    let mut complete = true;
    for entry in read.flatten() {
        let named = entry.file_name().to_str().is_some_and(&matches);
        if named
            && entry.file_type().is_ok_and(|kind| kind.is_file())
            && std::fs::remove_file(entry.path()).is_err()
        {
            complete = false;
        }
    }
    complete
}

/// Moves the crash files of `old` from `since` on into `new`; with `delete`
/// the earlier ones (markers included) leave `old`. Whether everything went.
fn carry_crash_reports(old: &Path, new: &Path, since: i64, delete: bool) -> bool {
    let (late, early) = split_at(old, since);
    let mut complete = true;
    for path in late {
        let moved = path.file_name().is_some_and(|name| {
            let target = new.join(name);
            std::fs::rename(&path, &target).is_ok()
                || (std::fs::copy(&path, &target).is_ok() && std::fs::remove_file(&path).is_ok())
        });
        complete &= moved;
    }
    if delete {
        for path in early {
            complete &= std::fs::remove_file(path).is_ok();
        }
    }
    complete
}

/// The settings move recorded at the default location, if any. `None` when
/// none is pending or the move goes through.
fn run_pending_move(
    default: &Path,
    read_back: fn(&Path) -> io::Result<Vec<u8>>,
) -> Option<StartOutcome> {
    let pending = folders::load(default);
    let target = pending.move_settings_to?;
    // A pointer to a missing folder leaves nothing to move; the start
    // reports it and writes nothing.
    let source = folders::settings_folder(None, Some(default)).dir?;
    let moved = if same_folder(&source, &target) {
        Ok(())
    } else {
        move_settings(
            &source,
            &target,
            default,
            pending.move_settings_keep_mine,
            read_back,
        )
    };
    match moved {
        Ok(()) => None,
        Err(_) => {
            // The move is dropped so the next start does not retry it.
            let _ = storage_settings::update(default, |table| {
                table.move_settings_to = None;
                table.move_settings_keep_mine = false;
            });
            Some(StartOutcome::SettingsNotMoved {
                folder: target,
                old: source,
            })
        }
    }
}

/// Moves `source`'s settings entries to `target`, then leaves a pointer at
/// `default` (or none, when `target` is `default`). Nothing old is touched
/// before the copy has been read back.
fn move_settings(
    source: &Path,
    target: &Path,
    default: &Path,
    keep_mine: bool,
    read_back: fn(&Path) -> io::Result<Vec<u8>>,
) -> io::Result<()> {
    if !folders::writable(target) {
        return Err(io::Error::other("the folder cannot be written"));
    }
    let to_default = same_folder(target, default);
    let holds_settings = !to_default && target.join(SETTINGS_FILE).is_file();
    if holds_settings && !keep_mine {
        let mut carried = folders::load(source);
        carried.settings_folder = None;
        carried.move_settings_to = None;
        carried.move_settings_keep_mine = false;
        storage_settings::update(target, |table| *table = carried).map_err(io::Error::other)?;
    } else {
        for name in ENTRIES {
            replace_entry(&source.join(name), &target.join(name), read_back)?;
        }
        if target.join(SETTINGS_FILE).is_file() {
            storage_settings::update(target, |table| {
                table.settings_folder = None;
                table.move_settings_to = None;
                table.move_settings_keep_mine = false;
            })
            .map_err(io::Error::other)?;
        }
    }

    if !to_default {
        let pointer = folders::StorageTable {
            settings_folder: Some(target.to_path_buf()),
            ..Default::default()
        };
        let text = toml::to_string(&toml::Table::from_iter([(
            "storage".to_string(),
            toml::Value::Table(pointer.to_table()),
        )]))
        .map_err(io::Error::other)?;
        std::fs::create_dir_all(default)?;
        std::fs::write(default.join(SETTINGS_FILE), text)?;
    }
    // The move has happened; what remains of the old entries is harmless.
    let from_default = same_folder(source, default);
    for name in ENTRIES {
        if !(from_default && name == SETTINGS_FILE) {
            let _ = remove_entry(&source.join(name));
        }
    }
    Ok(())
}

fn remove_entry(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Replaces `to` with a copy of `from` (a file or a folder tree), reading
/// each file back. A missing `from` leaves no `to`.
fn replace_entry(
    from: &Path,
    to: &Path,
    read_back: fn(&Path) -> io::Result<Vec<u8>>,
) -> io::Result<()> {
    let meta = match std::fs::symlink_metadata(from) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return remove_entry(to),
        Err(e) => return Err(e),
    };
    if meta.is_dir() {
        remove_entry(to)?;
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            replace_entry(&entry.path(), &to.join(entry.file_name()), read_back)?;
        }
        return Ok(());
    }
    std::fs::copy(from, to)?;
    if read_back(to)? != std::fs::read(from)? {
        return Err(io::Error::other("the copy differs from its source"));
    }
    Ok(())
}
