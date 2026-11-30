// SPDX-License-Identifier: GPL-3.0-or-later

//! The `[function-bar]` table in `settings.toml`: the functions pinned to
//! the editor bar. No `use slint::` in this file.

use std::path::Path;

use serde::Serialize;

use crate::function_bar::PIN_LIMIT;
use crate::function_registry::FunctionId;
use crate::settings::{self, WriteError};

const TABLE: &str = "function-bar";

#[derive(Serialize)]
struct PinsFile {
    pinned: Vec<String>,
}

/// The saved pins in file order. A missing file or table, one of the wrong
/// shape, or one that cannot be read gives every registered function; an
/// explicit empty list stays empty. Unknown ids, duplicates and entries past
/// [`PIN_LIMIT`] are dropped. Nothing is written.
pub fn load(config_dir: &Path) -> Vec<FunctionId> {
    let default = || FunctionId::ALL.to_vec();
    let (_, read) = settings::read(config_dir);
    let Ok(Some(src)) = read else {
        return default();
    };
    let Ok(file) = src.parse::<toml::Table>() else {
        return default();
    };
    let Some(table) = file.get(TABLE) else {
        return default();
    };
    let Some(entries) = table.get("pinned").and_then(toml::Value::as_array) else {
        tracing::warn!("the function bar settings hold no list of pinned ids; using the default");
        return default();
    };
    let mut pinned = Vec::new();
    for entry in entries {
        match entry.as_str().map(str::parse::<FunctionId>) {
            Some(Ok(id)) if !pinned.contains(&id) => pinned.push(id),
            Some(Ok(_)) => {}
            Some(Err(e)) => tracing::warn!(error = %e, "unknown pinned function ignored"),
            None => tracing::warn!(value = %entry, "pinned entry is not an id; ignored"),
        }
    }
    pinned.truncate(PIN_LIMIT);
    pinned
}

/// Writes `pinned` as `[function-bar]`, replacing only that table.
pub fn save(config_dir: &Path, pinned: &[FunctionId]) -> Result<(), WriteError> {
    let file = PinsFile {
        pinned: pinned.iter().map(ToString::to_string).collect(),
    };
    settings::write_table(config_dir, TABLE, settings::to_table(&file)).map(|_| ())
}
