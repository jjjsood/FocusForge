// SPDX-License-Identifier: GPL-3.0-or-later
//! Saved hardware profiles: one TOML file per name in a profile directory,
//! holding a backend id, that backend's own settings table (kept unread),
//! optional trigger and frame-source parts and the mechanics values keyed by
//! their parameter ids.

use std::fs;
use std::path::{Path, PathBuf};

use focusforge_core::params::{self, ParamDesc, ParamValues, ParamViolation};
use serde::{Deserialize, Serialize};

use crate::sequencer::SEQUENCER_PARAMS;
use crate::setup::JOG_PARAMS;

/// One profile file. The scalar field comes first: a bare key written after a
/// table header would land inside that table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Profile {
    pub backend: String,
    #[serde(default, skip_serializing_if = "toml::Table::is_empty")]
    pub backend_settings: toml::Table,
    /// Fires the camera instead of the backend's own trigger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Part>,
    /// Delivers the frames instead of the backend's own frame source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames: Option<Part>,
    #[serde(default, skip_serializing_if = "ParamValues::is_empty")]
    pub mechanics: ParamValues,
}

/// A trigger or frame-source backend of a profile with its own settings table,
/// kept unread like [`Profile::backend_settings`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Part {
    pub backend: String,
    #[serde(default, skip_serializing_if = "toml::Table::is_empty")]
    pub settings: toml::Table,
}

#[derive(Debug, thiserror::Error)]
pub enum ProfileError {
    #[error("{0:?} is not a profile name; use letters, digits, `-` and `_`")]
    InvalidName(String),
    #[error("no profile named {name:?}; existing profiles: {}", list_or_none(.existing))]
    NotFound { name: String, existing: Vec<String> },
    #[error("{}: {detail}", .path.display())]
    Parse { path: PathBuf, detail: String },
    #[error("{}: {}", .path.display(), join(.violations))]
    Mechanics {
        path: PathBuf,
        violations: Vec<ParamViolation>,
    },
    #[error("profile {name:?} has no frames part to hold {key}")]
    NoFramesPart { name: String, key: String },
    #[error("{}: {source}", .path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

fn list_or_none(names: &[String]) -> String {
    if names.is_empty() {
        "none".to_string()
    } else {
        names.join(", ")
    }
}

fn join(violations: &[ParamViolation]) -> String {
    violations
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// The parameters a profile's `[mechanics]` may hold: the sequencer's, then the jog's.
pub fn mechanics_schema() -> Vec<ParamDesc> {
    SEQUENCER_PARAMS
        .iter()
        .chain(JOG_PARAMS.iter())
        .cloned()
        .collect()
}

/// The values of `schema` from the profile's mechanics, validated against
/// `schema`, with `over` laid on top key by key: a value in `over` beats the
/// profile's.
pub fn layer_mechanics(
    profile: Option<&Profile>,
    schema: &[ParamDesc],
    over: ParamValues,
) -> Result<ParamValues, Vec<ParamViolation>> {
    let mut values: ParamValues = profile
        .into_iter()
        .flat_map(|p| &p.mechanics)
        .filter(|(key, _)| schema.iter().any(|d| d.id == key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    params::validate(schema, &values).map_err(|err| err.into_violations())?;
    values.extend(over);
    Ok(values)
}

/// Typed setting text as the TOML value it reads as (`115200` an integer,
/// `true` a boolean), else as text.
pub fn setting_value(text: &str) -> toml::Value {
    toml::from_str::<toml::Table>(&format!("v = {text}"))
        .ok()
        .filter(|table| table.len() == 1)
        .and_then(|mut table| table.remove("v"))
        .unwrap_or_else(|| toml::Value::String(text.to_string()))
}

/// The file of profile `name` in `dir`; refuses a name outside `[A-Za-z0-9_-]+`
/// before any file is touched.
pub fn path(dir: &Path, name: &str) -> Result<PathBuf, ProfileError> {
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if valid {
        Ok(dir.join(format!("{name}.toml")))
    } else {
        Err(ProfileError::InvalidName(name.to_string()))
    }
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> ProfileError + '_ {
    |source| ProfileError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn check_mechanics(path: &Path, profile: &Profile) -> Result<(), ProfileError> {
    params::validate(&mechanics_schema(), &profile.mechanics).map_err(|err| {
        ProfileError::Mechanics {
            path: path.to_path_buf(),
            violations: err.into_violations(),
        }
    })
}

/// Writes the profile, creating `dir` when needed; returns the file.
pub fn save(dir: &Path, name: &str, profile: &Profile) -> Result<PathBuf, ProfileError> {
    let file = path(dir, name)?;
    check_mechanics(&file, profile)?;
    let text = toml::to_string_pretty(profile).map_err(|err| ProfileError::Parse {
        path: file.clone(),
        detail: format!("serializing the profile: {err}"),
    })?;
    fs::create_dir_all(dir).map_err(io(dir))?;
    fs::write(&file, text).map_err(io(&file))?;
    Ok(file)
}

pub fn load(dir: &Path, name: &str) -> Result<Profile, ProfileError> {
    let file = path(dir, name)?;
    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ProfileError::NotFound {
                name: name.to_string(),
                existing: list(dir)?,
            });
        }
        Err(err) => return Err(io(&file)(err)),
    };
    let profile: Profile = toml::from_str(&text).map_err(|err| ProfileError::Parse {
        path: file.clone(),
        detail: err.to_string(),
    })?;
    check_mechanics(&file, &profile)?;
    Ok(profile)
}

/// Sets one key of profile `name`'s `frames` settings and saves it; every other
/// key and section stays as it was. A profile without a frames part is refused.
pub fn set_frames_setting(
    dir: &Path,
    name: &str,
    key: &str,
    value: toml::Value,
) -> Result<PathBuf, ProfileError> {
    let mut profile = load(dir, name)?;
    let part = profile
        .frames
        .as_mut()
        .ok_or_else(|| ProfileError::NoFramesPart {
            name: name.to_string(),
            key: key.to_string(),
        })?;
    part.settings.insert(key.to_string(), value);
    save(dir, name, &profile)
}

/// The names of the saved profiles, sorted; a directory that does not exist has none.
pub fn list(dir: &Path) -> Result<Vec<String>, ProfileError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io(dir)(err)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io(dir))?;
        let file = entry.path();
        if file.extension().is_some_and(|x| x == "toml")
            && let Some(stem) = file.file_stem().and_then(|s| s.to_str())
            && path(dir, stem).is_ok()
        {
            names.push(stem.to_string());
        }
    }
    names.sort();
    Ok(names)
}

pub fn remove(dir: &Path, name: &str) -> Result<(), ProfileError> {
    let file = path(dir, name)?;
    match fs::remove_file(&file) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(ProfileError::NotFound {
            name: name.to_string(),
            existing: list(dir)?,
        }),
        Err(err) => Err(io(&file)(err)),
    }
}

#[cfg(test)]
mod tests {
    use focusforge_core::params::ParamValue;

    use super::*;

    /// The one sequencer parameter the connection test reads.
    fn timeout_schema() -> Vec<ParamDesc> {
        SEQUENCER_PARAMS
            .iter()
            .filter(|desc| desc.id == "frame_timeout_s")
            .cloned()
            .collect()
    }

    fn profile_with(mechanics: &[(&str, f64)]) -> Profile {
        Profile {
            backend: "simulator".to_string(),
            backend_settings: toml::Table::new(),
            trigger: None,
            frames: None,
            mechanics: mechanics
                .iter()
                .map(|(key, value)| (key.to_string(), ParamValue::Float(*value)))
                .collect(),
        }
    }

    #[test]
    fn layer_mechanics_drops_keys_outside_the_schema() {
        let profile = profile_with(&[("frame_timeout_s", 12.0), ("jog_step_um", 50.0)]);
        let values = layer_mechanics(Some(&profile), &timeout_schema(), ParamValues::new())
            .expect("the profile's timeout is in bounds");
        assert_eq!(
            values,
            ParamValues::from([("frame_timeout_s".to_string(), ParamValue::Float(12.0))])
        );
        assert_eq!(
            layer_mechanics(None, &timeout_schema(), ParamValues::new()),
            Ok(ParamValues::new())
        );
    }

    #[test]
    fn layer_mechanics_refuses_a_profile_value_out_of_bounds() {
        let profile = profile_with(&[("frame_timeout_s", 0.01)]);
        let violations = layer_mechanics(Some(&profile), &timeout_schema(), ParamValues::new())
            .expect_err("0.01 s is below the timeout's bounds");
        assert_eq!(violations.len(), 1);
        assert!(
            violations[0].to_string().contains("frame_timeout_s"),
            "{}",
            violations[0]
        );
    }

    #[test]
    fn setting_value_reads_typed_text_as_the_toml_it_is_else_as_text() {
        assert_eq!(setting_value("115200"), toml::Value::Integer(115_200));
        assert_eq!(setting_value("0.5"), toml::Value::Float(0.5));
        assert_eq!(setting_value("true"), toml::Value::Boolean(true));
        assert_eq!(
            setting_value("\"fixtures/frames\""),
            toml::Value::String("fixtures/frames".into())
        );
        assert_eq!(
            setting_value("fixtures/frames"),
            toml::Value::String("fixtures/frames".into())
        );
        assert_eq!(
            setting_value("1\nx = 2"),
            toml::Value::String("1\nx = 2".into())
        );
    }

    #[test]
    fn a_layered_value_beats_the_profile() {
        let profile = profile_with(&[("frame_timeout_s", 12.0)]);
        let over = ParamValues::from([("frame_timeout_s".to_string(), ParamValue::Float(4.0))]);
        assert_eq!(
            layer_mechanics(Some(&profile), &timeout_schema(), over.clone()),
            Ok(over)
        );
    }
}
