// SPDX-License-Identifier: GPL-3.0-or-later

//! The editor's functions as data: id, label, group, bound key and
//! availability. Plain Rust, no `use slint::`.

use std::fmt;
use std::str::FromStr;

use crate::input_map::{Action, InputTable, Trigger};
use crate::settings_panel::{EnumVariant, ParamDesc, ParamKind, ParamValue};

/// Why a function is unavailable while no finished stack is open.
const NEEDS_FINISHED_STACK: &str = "Needs a finished stack";

/// What an unavailable function asks the user to do.
const FUSE_FIRST: &str = "Fuse the stack to get a result image, then retouch it here.";

/// A stable function identity; its spelling round-trips through `Display`
/// and `FromStr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionId {
    Brush,
    Pipette,
}

impl FunctionId {
    pub const ALL: [FunctionId; 2] = [FunctionId::Brush, FunctionId::Pipette];

    /// `Brush` under a name the controller's source scan does not mistake
    /// for the Slint type of the same spelling.
    pub const BRUSH: FunctionId = FunctionId::Brush;

    /// This id's registry entry.
    pub fn entry(self) -> &'static EditorFunction {
        FUNCTIONS
            .iter()
            .find(|f| f.id == self)
            .expect("every id has a registry entry")
    }
}

/// An id spelling `FunctionId::from_str` refused, by name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown editor function {spelling:?} -- accepted ids: brush, pipette")]
pub struct FunctionIdParseError {
    pub spelling: String,
}

impl FromStr for FunctionId {
    type Err = FunctionIdParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|id| id.spelling() == s)
            .ok_or_else(|| FunctionIdParseError {
                spelling: s.to_string(),
            })
    }
}

impl FunctionId {
    fn spelling(self) -> &'static str {
        match self {
            FunctionId::Brush => "brush",
            FunctionId::Pipette => "pipette",
        }
    }
}

impl fmt::Display for FunctionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.spelling())
    }
}

/// The group a function is listed under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionGroup {
    Retouch,
}

impl FunctionGroup {
    /// The heading the group is listed under.
    pub fn label(self) -> &'static str {
        match self {
            FunctionGroup::Retouch => "Retouch",
        }
    }
}

/// What a function's chip shows ahead of its label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChipFace {
    /// A glyph from the icon set, by name.
    Icon(&'static str),
    /// A dot whose diameter follows the named setting.
    SizeDot { setting: &'static str },
}

/// One registry entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorFunction {
    pub id: FunctionId,
    pub label: &'static str,
    pub group: FunctionGroup,
    /// The action whose editor-column trigger is this function's key.
    pub key_action: Option<Action>,
    pub face: ChipFace,
    /// The setting whose current value the chip shows beside the label.
    pub value_setting: Option<&'static str>,
    /// One line of instruction for a function whose flyout has no settings.
    pub how_to: Option<&'static str>,
}

/// Every editor function, in the order the bar lists them.
pub const FUNCTIONS: [EditorFunction; 2] = [
    EditorFunction {
        id: FunctionId::Brush,
        label: "Brush",
        group: FunctionGroup::Retouch,
        key_action: None,
        face: ChipFace::SizeDot { setting: "size" },
        value_setting: Some("mode"),
        how_to: None,
    },
    EditorFunction {
        id: FunctionId::Pipette,
        label: "Pipette",
        group: FunctionGroup::Retouch,
        key_action: Some(Action::PickSourceUnderPointer),
        face: ChipFace::Icon("pipette"),
        value_setting: None,
        how_to: Some(
            "Use the gesture above on the result image to select the frame that pixel came from.",
        ),
    },
];

/// What availability is computed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorState {
    pub can_edit: bool,
}

/// Whether a function can be selected now, and if not, why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Available,
    Unavailable {
        reason: &'static str,
        remedy: &'static str,
    },
}

impl EditorFunction {
    /// The trigger bound to this function's action in the editor column of
    /// `table`, or `None` when it has no action or the action is unbound.
    pub fn key(&self, table: &InputTable) -> Option<Trigger> {
        table.editor_trigger(self.key_action?)
    }

    pub fn availability(&self, state: &EditorState) -> Availability {
        if state.can_edit {
            Availability::Available
        } else {
            Availability::Unavailable {
                reason: NEEDS_FINISHED_STACK,
                remedy: FUSE_FIRST,
            }
        }
    }

    /// The suffix a setting's value carries on screen (`%`), empty for none.
    pub fn unit(&self, setting: &str) -> &'static str {
        match (self.id, setting) {
            (FunctionId::Brush, "softness" | "opacity") => "%",
            _ => "",
        }
    }

    /// The function's settings, one descriptor per saved value; empty when
    /// it has none.
    pub fn settings(&self) -> Vec<ParamDesc> {
        match self.id {
            FunctionId::Brush => vec![
                setting(
                    "size",
                    "Size",
                    "Brush diameter in pixels.",
                    ParamKind::Float {
                        min: 1.0,
                        max: 16384.0,
                        step: 1.0,
                        logarithmic: true,
                    },
                    ParamValue::Float(64.0),
                ),
                setting(
                    "softness",
                    "Softness",
                    "Width of the soft edge, in percent of the radius.",
                    percent(0.0),
                    ParamValue::Float(30.0),
                ),
                setting(
                    "opacity",
                    "Opacity",
                    "How strongly a stroke covers the result, in percent.",
                    percent(1.0),
                    ParamValue::Float(100.0),
                ),
                setting(
                    "mode",
                    "Mode",
                    "How a stroke blends into the result.",
                    ParamKind::Enum {
                        variants: ["Normal", "Lighten", "Darken", "Detail"]
                            .map(|label| EnumVariant {
                                id: label.to_lowercase(),
                                label: label.to_string(),
                            })
                            .to_vec(),
                    },
                    ParamValue::Enum("normal".to_string()),
                ),
                setting(
                    "preview",
                    "Preview",
                    "Show the stroke's result inside the brush circle before painting.",
                    ParamKind::Bool,
                    ParamValue::Bool(false),
                ),
            ],
            FunctionId::Pipette => Vec::new(),
        }
    }
}

fn percent(min: f64) -> ParamKind {
    ParamKind::Float {
        min,
        max: 100.0,
        step: 1.0,
        logarithmic: false,
    }
}

fn setting(id: &str, label: &str, help: &str, kind: ParamKind, default: ParamValue) -> ParamDesc {
    ParamDesc {
        id: id.to_string(),
        label: label.to_string(),
        help: help.to_string(),
        kind,
        default,
        advanced: false,
        auto: None,
        host_default: None,
        stack_max: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_map::{Button, Modifiers};

    const ALT: Modifiers = Modifiers {
        alt: true,
        ..Modifiers::NONE
    };

    fn pipette() -> &'static EditorFunction {
        &FUNCTIONS[1]
    }

    fn alt_click() -> Trigger {
        Trigger::Click {
            button: Button::Left,
            mods: ALT,
        }
    }

    fn key_p() -> Trigger {
        Trigger::Key {
            key: 'p',
            mods: Modifiers::NONE,
        }
    }

    fn alt_click_row(table: &mut InputTable) -> &mut crate::input_map::Binding {
        table
            .bindings
            .iter_mut()
            .find(|b| b.trigger == alt_click())
            .expect("the default table has the Alt+click row")
    }

    #[test]
    fn function_registry_lists_brush_then_pipette_in_retouch() {
        let ids: Vec<_> = FUNCTIONS.iter().map(|f| f.id).collect();
        assert_eq!(ids, [FunctionId::Brush, FunctionId::Pipette]);
        assert_eq!(ids, FunctionId::ALL, "ALL follows the table order");
        let labels: Vec<_> = FUNCTIONS.iter().map(|f| f.label).collect();
        assert_eq!(labels, ["Brush", "Pipette"]);
        assert!(FUNCTIONS.iter().all(|f| f.group == FunctionGroup::Retouch));
        assert_eq!(FUNCTIONS[0].key_action, None);
        assert_eq!(
            FUNCTIONS[1].key_action,
            Some(Action::PickSourceUnderPointer)
        );
    }

    #[test]
    fn function_registry_availability_follows_can_edit() {
        for f in &FUNCTIONS {
            assert_eq!(
                f.availability(&EditorState { can_edit: true }),
                Availability::Available,
                "{}",
                f.id
            );
            assert_eq!(
                f.availability(&EditorState { can_edit: false }),
                Availability::Unavailable {
                    reason: "Needs a finished stack",
                    remedy: "Fuse the stack to get a result image, then retouch it here."
                },
                "{}",
                f.id
            );
        }
    }

    #[test]
    fn function_registry_chip_data_follows_the_entry() {
        let (brush, pipette) = (&FUNCTIONS[0], &FUNCTIONS[1]);
        assert_eq!(brush.face, ChipFace::SizeDot { setting: "size" });
        assert_eq!(pipette.face, ChipFace::Icon("pipette"));
        assert_eq!(brush.value_setting, Some("mode"));
        assert_eq!(pipette.value_setting, None);
        assert_eq!(brush.how_to, None);
        assert_eq!(
            pipette.how_to,
            Some(
                "Use the gesture above on the result image to select the frame that pixel came from."
            )
        );
        let units: Vec<_> = ["size", "softness", "opacity", "mode", "preview"]
            .map(|id| brush.unit(id))
            .to_vec();
        assert_eq!(units, ["", "%", "%", "", ""]);
        for f in &FUNCTIONS {
            if let Some(v) = f.value_setting {
                assert!(f.settings().iter().any(|d| d.id == v), "{}", f.id);
            }
        }
    }

    #[test]
    fn function_registry_key_is_the_editor_trigger_of_its_action() {
        let table = InputTable::default();
        assert_eq!(pipette().key(&table), Some(alt_click()));
        assert_eq!(FUNCTIONS[0].key(&table), None, "Brush has no key action");
    }

    #[test]
    fn function_registry_key_follows_a_rebound_action() {
        let mut table = InputTable::default();
        alt_click_row(&mut table).editor = None;
        let p_row = table
            .bindings
            .iter_mut()
            .find(|b| b.trigger == key_p())
            .expect("the default table has the P row");
        p_row.editor = Some(Action::PickSourceUnderPointer);
        assert_eq!(pipette().key(&table), Some(key_p()));
    }

    #[test]
    fn function_registry_key_is_none_when_the_action_is_cleared() {
        let mut table = InputTable::default();
        alt_click_row(&mut table).editor = None;
        assert_eq!(pipette().key(&table), None);
    }

    #[test]
    fn function_registry_key_ignores_the_stacking_column() {
        let mut table = InputTable::default();
        let row = alt_click_row(&mut table);
        row.editor = None;
        assert_eq!(row.stacking, Some(Action::PickSourceUnderPointer));
        assert_eq!(pipette().key(&table), None);
    }

    #[test]
    fn function_registry_key_takes_the_first_row_for_a_twice_bound_action() {
        let table = InputTable::default();
        let rows: Vec<_> = table
            .bindings
            .iter()
            .filter(|b| b.editor == Some(Action::Pan))
            .map(|b| b.trigger)
            .collect();
        assert_eq!(rows.len(), 2, "Pan sits in two editor rows");
        assert_eq!(table.editor_trigger(Action::Pan), Some(rows[0]));
    }

    #[test]
    fn editor_function_settings_sets_match_the_registry() {
        use crate::settings_panel::{ParamKind, ParamValue, validate};

        let brush = FUNCTIONS[0].settings();
        let ids: Vec<_> = brush.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["size", "softness", "opacity", "mode", "preview"]);
        let kinds: Vec<_> = brush.iter().map(|d| d.kind.clone()).collect();
        assert_eq!(
            kinds[0],
            ParamKind::Float {
                min: 1.0,
                max: 16384.0,
                step: 1.0,
                logarithmic: true
            }
        );
        assert_eq!(
            kinds[1],
            ParamKind::Float {
                min: 0.0,
                max: 100.0,
                step: 1.0,
                logarithmic: false
            }
        );
        assert_eq!(
            kinds[2],
            ParamKind::Float {
                min: 1.0,
                max: 100.0,
                step: 1.0,
                logarithmic: false
            }
        );
        assert_eq!(kinds[4], ParamKind::Bool);
        assert_eq!(brush[4].default, ParamValue::Bool(false));

        let ParamKind::Enum { variants } = &kinds[3] else {
            panic!("mode is an enum: {:?}", kinds[3]);
        };
        let modes = [
            crate::job::BrushMode::Normal,
            crate::job::BrushMode::Lighten,
            crate::job::BrushMode::Darken,
            crate::job::BrushMode::Detail,
        ];
        let variant_ids: Vec<_> = variants.iter().map(|v| v.id.clone()).collect();
        let serde_ids: Vec<_> = modes
            .iter()
            .map(|m| {
                serde_json::to_value(m)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(variant_ids, serde_ids);
        let labels: Vec<_> = variants.iter().map(|v| v.label.as_str()).collect();
        assert_eq!(labels, ["Normal", "Lighten", "Darken", "Detail"]);

        assert!(FUNCTIONS[1].settings().is_empty(), "Pipette has no set");
        for f in &FUNCTIONS {
            let set = f.settings();
            let defaults = set.iter().map(|d| (d.id.clone(), d.default.clone()));
            validate(&set, &defaults.collect())
                .unwrap_or_else(|e| panic!("{}: defaults fail validate: {e:?}", f.id));
        }
    }

    #[test]
    fn function_registry_ids_round_trip_and_refuse_other_spellings() {
        for id in FunctionId::ALL {
            assert_eq!(id.to_string().parse::<FunctionId>(), Ok(id));
        }
        assert_eq!("brush".parse::<FunctionId>(), Ok(FunctionId::Brush));
        assert_eq!("pipette".parse::<FunctionId>(), Ok(FunctionId::Pipette));
        for bad in ["Brush", "preview", "heal", ""] {
            let err = bad.parse::<FunctionId>().expect_err(bad);
            assert_eq!(err.spelling, bad);
            let text = err.to_string();
            assert!(text.contains("brush") && text.contains("pipette"), "{text}");
        }
    }
}
