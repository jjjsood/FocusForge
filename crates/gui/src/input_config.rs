// SPDX-License-Identifier: GPL-3.0-only

//! The input table's file format: the `[input]` table of
//! `<config_dir>/settings.toml`. Reads and writes that one file -- the
//! fourth file in the crate with a legitimate reason to touch storage
//! (`crates/gui/tests/it/shell.rs`'s `checkpoint_panel_touches_no_storage`
//! exclusion list). No `use slint::` anywhere in this file
//! (`input_modules_are_slint_free`).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toml::Spanned;

use crate::input_map::{Action, Binding, DEFAULT_BINDINGS, InputTable, Trigger};
use crate::settings;
use crate::texts::{Text, TextKey};

/// Where the active table came from, shown as the settings modal's one
/// section-level provenance line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Provenance {
    #[default]
    Defaults,
    File {
        path: PathBuf,
        overridden: usize,
    },
}

/// Every way loading or writing the config file can go wrong, each variant
/// naming the path and (where relevant) the line -- never a bare panic or a
/// stringly-typed error, following `CanvasError`'s idiom.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{path}: could not parse as TOML: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("{path}: could not be read: {source}")]
    CouldNotRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{path}:{line}: unknown trigger {spelling:?}")]
    UnknownTrigger {
        path: PathBuf,
        line: usize,
        spelling: String,
    },
    #[error("{path}:{line}: unknown action {spelling:?}")]
    UnknownAction {
        path: PathBuf,
        line: usize,
        spelling: String,
    },
    #[error(
        "{path}:{line}: trigger {trigger:?} duplicates the one already read at line {first_line}"
    )]
    DuplicateTrigger {
        path: PathBuf,
        line: usize,
        first_line: usize,
        trigger: String,
    },
    #[error("{path}: could not be saved: {source}")]
    CouldNotWrite {
        path: PathBuf,
        #[source]
        source: Box<settings::WriteError>,
    },
}

impl ConfigError {
    /// The settings modal's line; `Display` words the same problem in English
    /// for the log.
    pub fn text(&self) -> Text {
        let at = |key, path: &Path| Text::new(key).value(path.display().to_string());
        match self {
            Self::Parse { path, source } => {
                at(TextKey::ShortcutsNotToml, path).value(source.to_string())
            }
            Self::CouldNotRead { path, source } => {
                at(TextKey::ShortcutsUnreadable, path).value(source.to_string())
            }
            Self::UnknownTrigger {
                path,
                line,
                spelling,
            } => at(TextKey::ShortcutsUnknownTrigger, path)
                .value(line.to_string())
                .value(format!("{spelling:?}")),
            Self::UnknownAction {
                path,
                line,
                spelling,
            } => at(TextKey::ShortcutsUnknownAction, path)
                .value(line.to_string())
                .value(format!("{spelling:?}")),
            Self::DuplicateTrigger {
                path,
                line,
                first_line,
                trigger,
            } => at(TextKey::ShortcutsDuplicate, path)
                .value(line.to_string())
                .value(format!("{trigger:?}"))
                .value(first_line.to_string()),
            Self::CouldNotWrite { path, source } => {
                at(TextKey::ShortcutsNotSaved, path).value(source.to_string())
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    bindings: Vec<Spanned<ConfigBinding>>,
}

#[derive(Debug, Deserialize)]
struct ConfigBinding {
    trigger: Spanned<String>,
    #[serde(default)]
    stacking: Option<Spanned<String>>,
    #[serde(default)]
    editor: Option<Spanned<String>>,
}

/// 1-indexed line of the byte offset `byte` within `src`.
fn line_of(src: &str, byte: usize) -> usize {
    src[..byte].matches('\n').count() + 1
}

/// The result of [`load`]. Never `Err` -- the application must start.
#[derive(Debug)]
pub struct Loaded {
    pub table: InputTable,
    pub provenance: Provenance,
    pub problems: Vec<ConfigError>,
}

fn defaults_with(problems: Vec<ConfigError>) -> Loaded {
    Loaded {
        table: InputTable::default(),
        provenance: Provenance::Defaults,
        problems,
    }
}

#[derive(Debug, Default, Deserialize)]
struct SettingsWrapper {
    #[serde(default)]
    input: Option<ConfigFile>,
}

/// Loads the input table from `settings.toml`'s `[input]` table. A missing
/// table is the normal case, not an error. Any problem at all -- a parse
/// error, an unknown trigger or action, a duplicate trigger -- refuses the
/// table **whole**: it falls back to [`InputTable::default`] wholesale,
/// never half-applied.
pub fn load(config_dir: &Path) -> Loaded {
    let (path, read_result) = settings::read(config_dir);
    let src = match read_result {
        Ok(text) => text.unwrap_or_default(),
        // The file exists but could not be read (permissions, non-UTF-8
        // bytes, a directory in its place) -- refused like an unparseable
        // file.
        Err(source) => return defaults_with(vec![ConfigError::CouldNotRead { path, source }]),
    };

    let wrapper: SettingsWrapper = match toml::from_str(&src) {
        Ok(wrapper) => wrapper,
        Err(source) => return defaults_with(vec![ConfigError::Parse { path, source }]),
    };

    match wrapper.input {
        Some(parsed) => validate(parsed, &src, path),
        None => defaults_with(Vec::new()),
    }
}

/// One `[[input.bindings]]` row that parsed.
struct ReadRow {
    trigger: Trigger,
    spelling: String,
    stacking: Option<Action>,
    editor: Option<Action>,
    line: usize,
    trigger_line: usize,
}

impl ReadRow {
    fn pair(&self) -> (Option<Action>, Option<Action>) {
        (self.stacking, self.editor)
    }

    fn is_key(&self) -> bool {
        matches!(self.trigger, Trigger::Key { .. })
    }
}

fn pair_of(binding: &Binding) -> (Option<Action>, Option<Action>) {
    (binding.stacking, binding.editor)
}

/// How many rows of `table` differ from the shipped defaults.
pub(crate) fn count_overridden(table: &InputTable) -> usize {
    table
        .bindings
        .iter()
        .zip(InputTable::default().bindings.iter())
        .filter(|(a, b)| a != b)
        .count()
}

/// The validation rules the `[input]` table of `settings.toml` must pass.
/// `path` is the file every [`ConfigError`] and the success [`Provenance`]
/// report.
///
/// Each row replaces one default row, placed in four passes so a rebound key
/// loads back: equal to a default; a keyboard row on no default's trigger, by
/// its actions; a row on a default's trigger; a leftover keyboard row, by its
/// actions. A row no pass places is a duplicate of the row that took its
/// default, or an unknown trigger.
fn validate(parsed: ConfigFile, src: &str, path: PathBuf) -> Loaded {
    let mut problems = Vec::new();
    let mut rows: Vec<ReadRow> = Vec::new();

    for row in parsed.bindings.iter() {
        let inner = row.get_ref();
        let trigger_line = line_of(src, inner.trigger.span().start);
        let Ok(trigger) = inner.trigger.get_ref().parse::<Trigger>() else {
            problems.push(ConfigError::UnknownTrigger {
                path: path.clone(),
                line: trigger_line,
                spelling: inner.trigger.get_ref().clone(),
            });
            continue;
        };

        let mut resolve_action = |spanned: &Option<Spanned<String>>| -> Result<Option<Action>, ()> {
            match spanned {
                None => Ok(None),
                Some(s) => match s.get_ref().parse::<Action>() {
                    Ok(action) => Ok(Some(action)),
                    Err(_) => {
                        problems.push(ConfigError::UnknownAction {
                            path: path.clone(),
                            line: line_of(src, s.span().start),
                            spelling: s.get_ref().clone(),
                        });
                        Err(())
                    }
                },
            }
        };
        let Ok(stacking) = resolve_action(&inner.stacking) else {
            continue;
        };
        let Ok(editor) = resolve_action(&inner.editor) else {
            continue;
        };
        rows.push(ReadRow {
            trigger,
            spelling: inner.trigger.get_ref().clone(),
            stacking,
            editor,
            line: line_of(src, row.span().start),
            trigger_line,
        });
    }

    let key_default_with_pair = |default: &Binding, row: &ReadRow| {
        row.is_key()
            && matches!(default.trigger, Trigger::Key { .. })
            && pair_of(default) == row.pair()
    };
    let on_default_trigger =
        |row: &ReadRow| DEFAULT_BINDINGS.iter().any(|d| d.trigger == row.trigger);
    let mut taken_by: Vec<Option<usize>> = vec![None; DEFAULT_BINDINGS.len()];
    let mut placed: Vec<Option<usize>> = vec![None; rows.len()];
    for pass in 0..4 {
        for (r, row) in rows.iter().enumerate() {
            if placed[r].is_some() {
                continue;
            }
            let default = DEFAULT_BINDINGS
                .iter()
                .enumerate()
                .position(|(d, default)| {
                    taken_by[d].is_none()
                        && match pass {
                            0 => default.trigger == row.trigger && pair_of(default) == row.pair(),
                            1 => !on_default_trigger(row) && key_default_with_pair(default, row),
                            2 => default.trigger == row.trigger,
                            _ => key_default_with_pair(default, row),
                        }
                });
            if let Some(d) = default {
                taken_by[d] = Some(r);
                placed[r] = Some(d);
            }
        }
    }

    for (r, row) in rows
        .iter()
        .enumerate()
        .filter(|(r, _)| placed[*r].is_none())
    {
        let first = DEFAULT_BINDINGS
            .iter()
            .zip(&taken_by)
            .filter(|(default, _)| {
                default.trigger == row.trigger || key_default_with_pair(default, row)
            })
            .find_map(|(_, taker)| *taker);
        problems.push(match first {
            Some(first) => ConfigError::DuplicateTrigger {
                path: path.clone(),
                line: rows[r].line,
                first_line: rows[first].line,
                trigger: row.spelling.clone(),
            },
            None => ConfigError::UnknownTrigger {
                path: path.clone(),
                line: row.trigger_line,
                spelling: row.spelling.clone(),
            },
        });
    }

    let mut bindings = InputTable::default().bindings;
    let mut read: Vec<(&ReadRow, Binding)> = Vec::new();
    for (row, default) in rows.iter().zip(&placed) {
        let Some(default) = *default else { continue };
        let binding = Binding {
            trigger: row.trigger,
            stacking: row.stacking,
            editor: row.editor,
        };
        bindings[default] = binding;
        read.push((row, binding));
    }

    // Two rows may share a trigger only when they have no mode in common.
    for (i, (row, binding)) in read.iter().enumerate() {
        if let Some((first, _)) = read[..i]
            .iter()
            .find(|(other, b)| other.trigger == row.trigger && b.shares_a_mode_with(binding))
        {
            problems.push(ConfigError::DuplicateTrigger {
                path: path.clone(),
                line: row.line,
                first_line: first.line,
                trigger: row.spelling.clone(),
            });
        }
    }

    if !problems.is_empty() {
        return defaults_with(problems);
    }

    let table = InputTable { bindings };
    let overridden = count_overridden(&table);
    Loaded {
        table,
        provenance: Provenance::File { path, overridden },
        problems: Vec::new(),
    }
}

#[derive(Debug, Serialize)]
struct SerializedConfig {
    bindings: Vec<SerializedBinding>,
}

#[derive(Debug, Serialize)]
struct SerializedBinding {
    trigger: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    stacking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    editor: Option<String>,
}

impl SerializedConfig {
    fn from_table(table: &InputTable) -> Self {
        SerializedConfig {
            bindings: table
                .bindings
                .iter()
                .map(|b| SerializedBinding {
                    trigger: b.trigger.to_string(),
                    stacking: b.stacking.map(|a| a.to_string()),
                    editor: b.editor.map(|a| a.to_string()),
                })
                .collect(),
        }
    }
}

const HEADER: &str = "\
# FocusForge input map.
#
# Each row is one trigger and the action it fires in stacking and in editor
# mode. Change a row's actions to rebind them. A keyboard row's `trigger` may
# name another key (`ctrl+`, `shift+` or `alt+` before one character, or
# `arrow-left`, `arrow-right`, `esc`, `f8`) if its actions stay the same; any
# other trigger this table does not list is refused. `ctrl` is Command on
# macOS. Two rows may share a trigger only when they have no mode in common.
#
# Accepted actions: zoom-at-cursor, step-source-frame, pan-horizontal, pan,
# brush-size, brush-softness, undo, redo, pick-source-under-pointer, paint,
# brush-mode-normal, brush-mode-lighten, brush-mode-darken, brush-mode-detail,
# toggle-brush-preview, open-function-search, jog-back, jog-forward,
# jog-back-fine, jog-forward-fine, stop-motion, toggle-overlay,
# cycle-overlay-mode.
#
# Omit `stacking` or `editor` to leave that mode with no binding.
";

/// Writes `table` as `settings.toml`'s `[input]` table, creating `config_dir`
/// if needed and leaving every other table of the file as it was. An I/O
/// failure is **not** fatal to the caller -- it returns `Err` so the caller
/// can report one [`ConfigError::CouldNotWrite`] and keep running on the
/// table it has.
pub fn save(config_dir: &Path, table: &InputTable) -> Result<PathBuf, ConfigError> {
    let mut toml = settings::to_table(&SerializedConfig::from_table(table));
    toml.decor_mut().set_prefix(HEADER);
    settings::write_table(config_dir, "input", toml).map_err(|source| ConfigError::CouldNotWrite {
        path: config_dir.join(settings::FILE_NAME),
        source: Box::new(source),
    })
}

/// Writes the shipped defaults with [`save`].
pub fn write_defaults(config_dir: &Path) -> Result<PathBuf, ConfigError> {
    save(config_dir, &InputTable::default())
}

/// Where `settings.toml` lives without `--config-dir`: the portable
/// configuration folder when there is a `focusforge-data` folder beside the
/// executable, else `$XDG_CONFIG_HOME/focusforge` on Linux and the platform
/// equivalent elsewhere. `FOCUSFORGE_CONFIG_DIR` does not move it.
pub fn default_config_dir() -> Option<PathBuf> {
    focusforge_diagnostics::config_dir_in(None, focusforge_diagnostics::portable_root().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texts::english;

    #[test]
    fn every_config_problem_reads_the_same_in_the_window_and_the_log() {
        let path = || PathBuf::from("/c/{1} \u{dc}bersicht/settings.toml");
        let io = || std::io::Error::new(std::io::ErrorKind::PermissionDenied, "{0} denied");
        let spelling = || "{1}-drag".to_string();
        for problem in [
            ConfigError::Parse {
                path: path(),
                source: toml::from_str::<toml::Value>("[x").expect_err("not TOML"),
            },
            ConfigError::CouldNotRead {
                path: path(),
                source: io(),
            },
            ConfigError::UnknownTrigger {
                path: path(),
                line: 3,
                spelling: spelling(),
            },
            ConfigError::UnknownAction {
                path: path(),
                line: 4,
                spelling: spelling(),
            },
            ConfigError::DuplicateTrigger {
                path: path(),
                line: 9,
                first_line: 2,
                trigger: spelling(),
            },
            ConfigError::CouldNotWrite {
                path: path(),
                source: Box::new(settings::WriteError::Write {
                    path: path(),
                    source: io(),
                }),
            },
        ] {
            assert_eq!(english(&problem.text()), problem.to_string(), "{problem:?}");
        }
    }
}
