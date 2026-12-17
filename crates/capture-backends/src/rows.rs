// SPDX-License-Identifier: GPL-3.0-only
//! Row builders for the settings each backend describes beside its parser.

#![allow(
    dead_code,
    reason = "each backend feature builds its rows from a different subset of these"
)]

use std::time::Duration;

use focusforge_core::params::{EnumVariant, ParamDesc, ParamKind, ParamValue};

use crate::OpenError;

/// What one backend kind offers to set: its readable name and its rows, in
/// the app's parameter system.
#[derive(Debug)]
pub struct KindSettings {
    /// The kind's readable name.
    pub name: String,
    /// Keys that serve both the trigger and the frame source of a part kind.
    pub shared: Vec<ParamDesc>,
    /// The kind's own keys.
    pub settings: Vec<ParamDesc>,
    /// The rail's own trigger keys.
    pub trigger: Vec<ParamDesc>,
    /// Why the description is incomplete, when the kind could not read all of
    /// its rows; the rows it could read stay.
    pub problem: Option<OpenError>,
}

impl KindSettings {
    pub(crate) fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            shared: Vec::new(),
            settings: Vec::new(),
            trigger: Vec::new(),
            problem: None,
        }
    }
}

/// Readers for the values of a settings table, so a refusal reads the same in
/// every backend that shares it.
pub(crate) mod parse {
    use std::time::Duration;

    use crate::OpenError;

    pub(crate) fn bad(key: &str, detail: impl Into<String>) -> OpenError {
        OpenError::Settings {
            key: key.to_string(),
            detail: detail.into(),
        }
    }

    pub(crate) fn text<'a>(key: &str, value: &'a toml::Value) -> Result<&'a str, OpenError> {
        value
            .as_str()
            .ok_or_else(|| bad(key, format!("expected text, found {}", value.type_str())))
    }

    pub(crate) fn seconds(key: &str, value: &toml::Value) -> Result<Duration, OpenError> {
        value
            .as_float()
            .or_else(|| value.as_integer().map(|i| i as f64))
            .filter(|n| *n > 0.0)
            .and_then(|n| Duration::try_from_secs_f64(n).ok())
            .ok_or_else(|| bad(key, "expected a finite number of seconds above zero"))
    }

    /// A switch, refused with the value found.
    pub(crate) fn flag_by_value(key: &str, value: &toml::Value) -> Result<bool, OpenError> {
        value
            .as_bool()
            .ok_or_else(|| bad(key, format!("expected true or false, found {value}")))
    }

    /// A switch, refused with the type found.
    pub(crate) fn flag_by_type(key: &str, value: &toml::Value) -> Result<bool, OpenError> {
        value.as_bool().ok_or_else(|| {
            bad(
                key,
                format!("expected true or false, found {}", value.type_str()),
            )
        })
    }
}

fn row(id: &str, label: &str, help: &str, kind: ParamKind, default: ParamValue) -> ParamDesc {
    ParamDesc {
        id: id.to_string(),
        label: label.to_string(),
        help: help.to_string(),
        kind,
        default,
        advanced: false,
        auto: None,
        host_default: None,
        enabled_by: None,
        stack_max: None,
    }
}

/// A row holding a folder path; an empty `default` means the key is left out.
pub(crate) fn folder(
    id: &str,
    label: &str,
    help: &str,
    required: bool,
    default: &str,
) -> ParamDesc {
    row(
        id,
        label,
        help,
        ParamKind::Folder { required },
        ParamValue::Text(default.to_string()),
    )
}

/// A row naming a device a front end can search for. With `auto`, the key is
/// left out to let the backend pick the one device; without it the key is
/// required.
pub(crate) fn device(id: &str, label: &str, help: &str, auto: bool) -> ParamDesc {
    row(
        id,
        label,
        help,
        ParamKind::Device { auto },
        ParamValue::Text(String::new()),
    )
}

/// A text row; an empty `default` means the key is left out.
pub(crate) fn text(id: &str, label: &str, help: &str, required: bool, default: &str) -> ParamDesc {
    row(
        id,
        label,
        help,
        ParamKind::Text { required },
        ParamValue::Text(default.to_string()),
    )
}

pub(crate) fn whole(
    id: &str,
    label: &str,
    help: &str,
    range: (i64, i64),
    default: i64,
) -> ParamDesc {
    row(
        id,
        label,
        help,
        ParamKind::Int {
            min: range.0,
            max: range.1,
        },
        ParamValue::Int(default),
    )
}

pub(crate) fn real(
    id: &str,
    label: &str,
    help: &str,
    range: (f64, f64, f64),
    default: f64,
) -> ParamDesc {
    row(
        id,
        label,
        help,
        ParamKind::Float {
            min: range.0,
            max: range.1,
            step: range.2,
            logarithmic: false,
        },
        ParamValue::Float(default),
    )
}

/// A duration in seconds, labelled with its unit.
pub(crate) fn seconds(id: &str, label: &str, help: &str, default: Duration) -> ParamDesc {
    real(
        id,
        &format!("{label} (s)"),
        help,
        (0.001, 3600.0, 0.1),
        default.as_secs_f64(),
    )
}

pub(crate) fn flag(id: &str, label: &str, help: &str, default: bool) -> ParamDesc {
    row(id, label, help, ParamKind::Bool, ParamValue::Bool(default))
}

pub(crate) fn choice(
    id: &str,
    label: &str,
    help: &str,
    variants: &[(&str, &str)],
    default: &str,
) -> ParamDesc {
    let variants = variants
        .iter()
        .map(|(id, label)| EnumVariant {
            id: id.to_string(),
            label: label.to_string(),
        })
        .collect();
    row(
        id,
        label,
        help,
        ParamKind::Enum { variants },
        ParamValue::Enum(default.to_string()),
    )
}

/// Marks `row` as one a front end may keep out of its first view.
pub(crate) fn advanced(mut row: ParamDesc) -> ParamDesc {
    row.advanced = true;
    row
}

/// Whether `current` holds `key` as the text `value`.
pub(crate) fn names(current: &toml::Table, key: &str, value: &str) -> bool {
    current.get(key).and_then(toml::Value::as_str) == Some(value)
}

#[cfg(test)]
#[cfg_attr(
    not(any(
        feature = "simulator",
        feature = "wemacro",
        feature = "grbl",
        feature = "process",
        feature = "ccapi"
    )),
    allow(unused_imports)
)]
pub(crate) use testing::{assert_defaults_match, defaults};

#[cfg(test)]
mod testing {
    use focusforge_core::params::{ParamKind, ParamValue};

    use super::*;

    fn toml_value(value: &ParamValue) -> toml::Value {
        match value {
            ParamValue::Int(i) => toml::Value::Integer(*i),
            ParamValue::Float(f) => toml::Value::Float(*f),
            ParamValue::Bool(b) => toml::Value::Boolean(*b),
            ParamValue::Enum(s) | ParamValue::Text(s) => toml::Value::String(s.clone()),
        }
    }

    /// The described defaults as a table: a required key set to `filler`, an
    /// empty optional text left out.
    pub(crate) fn defaults(kind: &KindSettings, filler: &str) -> toml::Table {
        let mut out = toml::Table::new();
        for row in [&kind.shared, &kind.settings, &kind.trigger]
            .into_iter()
            .flatten()
        {
            match (&row.kind, &row.default) {
                (kind, _) if kind.is_required_text() => {
                    out.insert(row.id.clone(), filler.into());
                }
                (
                    ParamKind::Text { .. } | ParamKind::Folder { .. } | ParamKind::Device { .. },
                    ParamValue::Text(t),
                ) if t.is_empty() => {}
                (_, default) => {
                    out.insert(row.id.clone(), toml_value(default));
                }
            }
        }
        out
    }

    /// Setting every described default parses to what the required keys alone
    /// parse to, so each default is the value the parser starts from. The
    /// `current` keys that select the described branch are set in both.
    pub(crate) fn assert_defaults_match<T: std::fmt::Debug>(
        kind: &KindSettings,
        current: &toml::Table,
        parse: impl Fn(&toml::Table) -> Result<T, OpenError>,
    ) {
        let mut all = defaults(kind, "x");
        all.extend(current.clone());
        let mut required = current.clone();
        for row in [&kind.shared, &kind.settings, &kind.trigger]
            .into_iter()
            .flatten()
            .filter(|row| row.kind.is_required_text())
        {
            required.insert(row.id.clone(), "x".into());
        }
        let described = parse(&all).expect("the described defaults parse");
        let started = parse(&required).expect("the required keys parse");
        assert_eq!(format!("{described:?}"), format!("{started:?}"));
    }
}
