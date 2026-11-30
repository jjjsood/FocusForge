// SPDX-License-Identifier: GPL-3.0-or-later

//! The `[editor]` table in `settings.toml`: one sub-table of saved values
//! per editor function that has settings.

use std::collections::BTreeMap;
use std::path::Path;

use crate::function_registry::FUNCTIONS;
use crate::settings::{self, WriteError};
use crate::settings_panel::{ParamDesc, ParamKind, ParamValue, ParamValues, check_for};

/// The saved values of every function with settings, by function id. Every
/// declared key of a block is present.
#[derive(Debug, Clone, PartialEq)]
pub struct EditorSettings {
    pub functions: BTreeMap<String, ParamValues>,
}

impl Default for EditorSettings {
    fn default() -> Self {
        Self {
            functions: FUNCTIONS
                .iter()
                .map(|f| (f.id.to_string(), f.settings()))
                .filter(|(_, set)| !set.is_empty())
                .map(|(id, set)| (id, defaults(&set)))
                .collect(),
        }
    }
}

fn defaults(set: &[ParamDesc]) -> ParamValues {
    set.iter()
        .map(|desc| (desc.id.clone(), desc.default.clone()))
        .collect()
}

/// A TOML value as a parameter value, accepted only when `desc` takes it.
/// An integer on a float descriptor is stored as the float.
fn read_value(desc: &ParamDesc, raw: &toml::Value) -> Option<ParamValue> {
    let value = match raw {
        toml::Value::Integer(i) => ParamValue::Int(*i),
        toml::Value::Float(f) => ParamValue::Float(*f),
        toml::Value::Boolean(b) => ParamValue::Bool(*b),
        toml::Value::String(s) => ParamValue::Enum(s.clone()),
        _ => return None,
    };
    check_for(desc, &value, None).ok()?;
    Some(match (&desc.kind, value) {
        (ParamKind::Float { .. }, ParamValue::Int(i)) => ParamValue::Float(i as f64),
        (_, value) => value,
    })
}

/// Every value falls back to its default on its own, so a file that lacks or
/// mangles one keeps the others. A rejected value or an undeclared key is
/// logged by name; nothing is written.
pub fn load(config_dir: &Path) -> EditorSettings {
    let mut loaded = EditorSettings::default();
    let (_, read) = settings::read(config_dir);
    let Ok(Some(src)) = read else {
        return loaded;
    };
    let Ok(table) = src.parse::<toml::Table>() else {
        return loaded;
    };
    let Some(editor) = table.get("editor").and_then(toml::Value::as_table) else {
        return loaded;
    };
    for function in &FUNCTIONS {
        let set = function.settings();
        let id = function.id.to_string();
        let Some(values) = loaded.functions.get_mut(&id) else {
            continue;
        };
        let block = editor.get(&id).and_then(toml::Value::as_table);
        if block.is_none() && editor.contains_key(&id) {
            tracing::warn!(function = %id, "the editor settings block is not a table; using its defaults");
        }
        for key in block.iter().flat_map(|b| b.keys()) {
            if !set.iter().any(|d| &d.id == key) {
                tracing::warn!(function = %id, key = %key, "unknown editor setting ignored");
            }
        }
        for desc in &set {
            // A block without `preview` falls back to a top-level `preview`.
            let raw = match block.and_then(|b| b.get(&desc.id)) {
                Some(raw) => Some(raw),
                None if desc.id == "preview" => editor.get("preview"),
                None => None,
            };
            let Some(raw) = raw else { continue };
            match read_value(desc, raw) {
                Some(value) => {
                    values.insert(desc.id.clone(), value);
                }
                None => tracing::warn!(
                    function = %id, key = %desc.id, value = %raw,
                    "invalid editor setting; using its default"
                ),
            }
        }
    }
    loaded
}

/// Writes every non-empty function block as `[editor.<id>]`, replacing the
/// whole `[editor]` table.
pub fn save(config_dir: &Path, settings_value: &EditorSettings) -> Result<(), WriteError> {
    let blocks: BTreeMap<_, _> = settings_value
        .functions
        .iter()
        .filter(|(_, values)| !values.is_empty())
        .collect();
    let mut table = settings::to_table(&blocks);
    table.set_implicit(true);
    settings::write_table(config_dir, "editor", table).map(|_| ())
}
