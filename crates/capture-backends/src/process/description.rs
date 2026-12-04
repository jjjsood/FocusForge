// SPDX-License-Identifier: GPL-3.0-or-later
//! The description file a driver ships beside its program: its readable name
//! and the settings it takes, as the parameter objects `focusforge-cli
//! algorithms --json` prints. Reading it never runs the driver.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use focusforge_core::params::{self, ParamDesc, ParamValue, ParamValues};
use serde::Deserialize;

use super::KEYS;
use super::confirm::resolve_path;
use crate::OpenError;

/// What a driver says about itself.
#[derive(Debug, Deserialize)]
pub(crate) struct DriverDescription {
    #[serde(default)]
    pub name: String,
    pub settings: Vec<ParamDesc>,
}

fn fail(path: &Path, what: impl std::fmt::Display) -> OpenError {
    OpenError::Settings {
        key: "description".to_string(),
        detail: format!("{}: {what}", path.display()),
    }
}

/// The file `<program>.settings.json` beside the program `command` resolves
/// to, or `named` (relative to `working_dir`) when set. A file that is not
/// there is `None`; one that is there and unusable is an error naming it.
pub(crate) fn read(
    command: &str,
    working_dir: Option<&Path>,
    named: Option<&Path>,
    search_path: Option<&OsStr>,
) -> Result<Option<DriverDescription>, OpenError> {
    let path = match named {
        Some(named) => match working_dir {
            Some(dir) => dir.join(named),
            None => named.to_path_buf(),
        },
        None => match resolve_path(command, working_dir, search_path) {
            Ok(program) => {
                let mut name = program.into_os_string();
                name.push(".settings.json");
                PathBuf::from(name)
            }
            Err(_) => return Ok(None),
        },
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(fail(&path, e)),
    };
    let file: DriverDescription = serde_json::from_slice(&bytes).map_err(|e| fail(&path, e))?;
    let mut seen = Vec::new();
    for row in &file.settings {
        if KEYS.contains(&row.id.as_str()) {
            return Err(fail(
                &path,
                format!("`{}` is a setting of the backend itself", row.id),
            ));
        }
        if seen.contains(&row.id) {
            return Err(fail(&path, format!("`{}` is described twice", row.id)));
        }
        seen.push(row.id.clone());
        let default = ParamValues::from([(row.id.clone(), row.default.clone())]);
        params::validate(std::slice::from_ref(row), &default)
            .map_err(|e| fail(&path, format!("the default of `{}`: {e}", row.id)))?;
    }
    Ok(Some(file))
}

/// The parameter value a `driver` entry stands for.
fn value_of(value: &toml::Value) -> Option<ParamValue> {
    match value {
        toml::Value::String(s) => Some(ParamValue::Text(s.clone())),
        toml::Value::Integer(i) => Some(ParamValue::Int(*i)),
        toml::Value::Float(f) => Some(ParamValue::Float(*f)),
        toml::Value::Boolean(b) => Some(ParamValue::Bool(*b)),
        _ => None,
    }
}

/// Checks each `driver` entry against its row, refusing under the entry's id.
pub(crate) fn check_driver(
    description: &DriverDescription,
    driver: &toml::Table,
) -> Result<(), OpenError> {
    for (id, value) in driver {
        let bad = |detail: String| OpenError::Settings {
            key: id.clone(),
            detail,
        };
        let Some(row) = description.settings.iter().find(|row| &row.id == id) else {
            let known: Vec<_> = description.settings.iter().map(|r| r.id.as_str()).collect();
            return Err(bad(format!(
                "unknown driver setting; known: {}",
                known.join(", ")
            )));
        };
        let value = value_of(value)
            .ok_or_else(|| bad("expected text, a number or true or false".into()))?;
        params::validate(
            std::slice::from_ref(row),
            &ParamValues::from([(id.clone(), value)]),
        )
        .map_err(|e| bad(e.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use focusforge_core::params::ParamKind;

    use super::super::{check_in, launch_args, parse_settings, settings_in};
    use crate::OpenError;
    use crate::rows::KindSettings;

    const FILE: &str = r#"{
        "name": "Test rail",
        "settings": [
            { "id": "gain", "label": "Gain", "help": "The gain.",
              "kind": { "kind": "float", "min": 0.0, "max": 10.0, "step": 0.1, "logarithmic": false },
              "default": 1.0, "advanced": false },
            { "id": "tag", "label": "Tag", "help": "A tag.",
              "kind": { "kind": "text", "required": false },
              "default": "", "advanced": true }
        ]
    }"#;

    fn table(text: &str) -> toml::Table {
        text.parse().expect("test settings parse")
    }

    /// A folder holding a non-executable driver file `drv`, never run.
    fn driver_folder() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("drv"), b"not a program").unwrap();
        dir
    }

    fn ids(kind: &KindSettings) -> Vec<&str> {
        kind.settings.iter().map(|r| r.id.as_str()).collect()
    }

    fn command_in(dir: &Path) -> String {
        format!("command = {:?}\n", dir.join("drv").display().to_string())
    }

    #[test]
    fn settings_description_defaults_are_the_parsers_starting_values() {
        let kind = settings_in(&toml::Table::new(), None);
        crate::rows::assert_defaults_match(&kind, &toml::Table::new(), parse_settings);
    }

    #[test]
    fn description_rows_come_from_the_file_beside_the_command() {
        let dir = driver_folder();
        std::fs::write(dir.path().join("drv.settings.json"), FILE).unwrap();
        let kind = settings_in(&table(&command_in(dir.path())), None);
        assert!(kind.problem.is_none(), "{:?}", kind.problem);
        assert_eq!(kind.name, "Test rail");
        assert_eq!(&ids(&kind)[ids(&kind).len() - 2..], ["gain", "tag"]);
        assert!(ids(&kind).contains(&"command"));
        let tag = kind.settings.last().unwrap();
        assert_eq!(tag.kind, ParamKind::Text { required: false });
    }

    #[test]
    fn description_key_names_the_file_for_a_command_found_on_the_path() {
        let dir = driver_folder();
        std::fs::write(dir.path().join("other.json"), FILE).unwrap();
        let current = table(&format!(
            "command = \"drv\"\ndescription = {:?}",
            dir.path().join("other.json").display().to_string()
        ));
        let kind = settings_in(&current, Some(dir.path().as_os_str()));
        assert!(kind.problem.is_none(), "{:?}", kind.problem);
        assert!(ids(&kind).contains(&"gain"));
        // Found beside the program a bare name resolves to, with no key.
        std::fs::write(dir.path().join("drv.settings.json"), FILE).unwrap();
        let kind = settings_in(&table("command = \"drv\""), Some(dir.path().as_os_str()));
        assert!(ids(&kind).contains(&"tag"));
    }

    #[test]
    fn a_missing_description_file_leaves_only_the_own_rows() {
        let dir = driver_folder();
        let kind = settings_in(&table(&command_in(dir.path())), None);
        assert!(kind.problem.is_none());
        assert_eq!(kind.name, "External driver");
        assert!(!ids(&kind).contains(&"gain"));
        assert!(ids(&kind).contains(&"command"));
    }

    #[test]
    fn a_bad_description_file_is_one_error_under_description_and_keeps_the_own_rows() {
        let row = |id: &str, default: &str| {
            format!(
                r#"{{ "id": "{id}", "label": "L", "help": "h",
                    "kind": {{ "kind": "int", "min": 0, "max": 5 }}, "default": {default} }}"#
            )
        };
        let wrap = |rows: &str| format!(r#"{{ "settings": [{rows}] }}"#);
        let cases = [
            ("malformed JSON", "{ not json".to_string(), "line 1"),
            (
                "duplicate id",
                wrap(&format!("{}, {}", row("a", "1"), row("a", "2"))),
                "`a` is described twice",
            ),
            (
                "an id of the backend",
                wrap(&row("command", "1")),
                "`command` is a setting of the backend itself",
            ),
            (
                "a default out of range",
                wrap(&row("a", "9")),
                "the default of `a`",
            ),
        ];
        for (what, body, message) in cases {
            let dir = driver_folder();
            let file = dir.path().join("drv.settings.json");
            std::fs::write(&file, body).unwrap();
            let current = table(&command_in(dir.path()));
            let kind = settings_in(&current, None);
            match &kind.problem {
                Some(OpenError::Settings { key, detail }) => {
                    assert_eq!(key, "description", "{what}");
                    assert!(detail.contains("drv.settings.json"), "{what}: {detail}");
                    assert!(detail.contains(message), "{what}: {detail}");
                }
                other => panic!("{what}: {other:?}"),
            }
            assert!(ids(&kind).contains(&"command"), "{what}");
            assert!(
                matches!(check_in(&current, None), Err(OpenError::Settings { key, .. }) if key == "description"),
                "{what}"
            );
        }
    }

    #[test]
    fn description_rows_refuse_a_driver_value_outside_their_range_under_its_id() {
        let dir = driver_folder();
        std::fs::write(dir.path().join("drv.settings.json"), FILE).unwrap();
        let with = |driver: &str| table(&format!("{}[driver]\n{driver}", command_in(dir.path())));
        check_in(&with("gain = 2.5\ntag = \"x\""), None).expect("values inside their rows pass");
        for (driver, key) in [
            ("gain = 99.0", "gain"),
            ("gain = \"loud\"", "gain"),
            ("nonesuch = 1", "nonesuch"),
        ] {
            match check_in(&with(driver), None) {
                Err(OpenError::Settings { key: named, .. }) => assert_eq!(named, key, "{driver}"),
                other => panic!("{driver}: {other:?}"),
            }
        }
    }

    #[test]
    fn open_refuses_a_driver_value_the_description_rejects_before_starting_anything() {
        let dir = driver_folder();
        std::fs::write(dir.path().join("drv.settings.json"), FILE).unwrap();
        let settings = table(&format!("{}[driver]\ngain = 99.0", command_in(dir.path())));
        let out = tempfile::tempdir().unwrap();
        let ctx = crate::OpenContext {
            out_dir: out.path(),
            span_nm: None,
            confirmed_drivers: None,
        };
        match super::super::open(&settings, &ctx) {
            Err(OpenError::Settings { key, .. }) => assert_eq!(key, "gain"),
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("opened"),
        }
    }

    #[test]
    fn description_driver_values_follow_args_as_double_dash_arguments_sorted_by_id() {
        let config = parse_settings(&table(
            "command = \"drv\"\nargs = [\"-v\"]\n[driver]\nspeed = 2\nlabel = \"fast\"",
        ))
        .unwrap();
        assert_eq!(launch_args(&config), ["-v", "--label=fast", "--speed=2"]);
    }
}
