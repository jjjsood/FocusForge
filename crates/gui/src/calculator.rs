// SPDX-License-Identifier: GPL-3.0-only

//! The step calculator's state: the entered values, the plan computed from
//! the last valid ones, and the views the overlay shows.

use std::collections::BTreeMap;

use focusforge_core::host;
use focusforge_core::params::{
    self, ParamDesc, ParamKind, ParamValue, ParamValues, ParamViolation,
};
use focusforge_core::step_plan::{Optics, PLAN_PARAMS, StepPlan, plan};

use crate::param_texts;
use crate::settings_panel::{field_row, violation_text};
use crate::texts::{Text, TextKey};

/// Focus planes the illustration draws, however many frames the plan needs.
const MAX_PLANES: u64 = 30;

/// Entered fields in layout order, per optics; `None` is a slot the optics
/// does not use.
const LENS_SLOTS: [Option<&str>; 5] = [
    Some("frame_seconds"),
    Some("magnification"),
    Some("aperture"),
    Some("overlap"),
    Some("range_mm"),
];
const OBJECTIVE_SLOTS: [Option<&str>; 5] = [
    Some("frame_seconds"),
    None,
    Some("na"),
    Some("overlap"),
    Some("range_mm"),
];

/// One entered field as the overlay shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldView {
    pub label: String,
    /// The parameter's help sentence, the caption's tooltip.
    pub help: String,
    /// The text as typed, or the formatted value while none was typed.
    pub text: String,
    /// The violation line under the field; `None` while the entry is valid.
    pub error: Option<Text>,
}

/// A parameter as (schema, id), what [`crate::param_texts`] looks its texts
/// up by.
pub type ParamKey = (&'static str, &'static str);

/// Everything the overlay shows for the current entries.
#[derive(Debug, Clone, PartialEq)]
pub struct CalculatorView {
    pub optics_labels: Vec<String>,
    pub optics_ids: Vec<String>,
    /// The selected optics' variant id.
    pub optics_selected: String,
    /// The optics parameter's help sentence, the caption's tooltip.
    pub optics_help: String,
    pub objective: bool,
    /// The five field slots; `None` hides a slot.
    pub fields: Vec<Option<FieldView>>,
    /// The parameter each of `fields` shows.
    pub field_params: Vec<Option<ParamKey>>,
    /// SUMMARY ENTERED then CALCULATED, as (caption, value).
    pub entered: Vec<(String, String)>,
    /// The parameter each of `entered` shows.
    pub entered_params: Vec<ParamKey>,
    pub calculated: Vec<(Text, String)>,
    pub step: String,
    pub depth_of_field: String,
    pub frames: String,
    pub duration: String,
    pub planes: usize,
    pub overlap: f32,
}

pub struct Calculator {
    explicit: ParamValues,
    typed: BTreeMap<String, String>,
    errors: BTreeMap<String, ParamViolation>,
    values: ParamValues,
    plan: StepPlan,
}

impl Default for Calculator {
    fn default() -> Self {
        Self::new()
    }
}

fn desc(id: &str) -> &'static ParamDesc {
    PLAN_PARAMS
        .iter()
        .find(|d| d.id == id)
        .expect("the calculator reads ids declared in PLAN_PARAMS")
}

fn resolve(explicit: &ParamValues) -> ParamValues {
    let resolved = params::resolve_in(&PLAN_PARAMS, explicit, None, &host::snapshot())
        .expect("entries parsed against PLAN_PARAMS resolve");
    params::resolved_values(&resolved)
}

/// A number with at most two decimals and no trailing zeros, as
/// `focusforge-cli step-plan` prints it.
pub(crate) fn trimmed(value: f64) -> String {
    ((value * 100.0).round() / 100.0).to_string()
}

/// A duration in seconds below a minute (`13.5 s`), in whole minutes and
/// seconds from a minute up (`20 min 50 s`).
pub(crate) fn duration(seconds: f64) -> String {
    let whole = seconds.round();
    if whole < 60.0 {
        format!("{} s", trimmed(seconds))
    } else {
        format!("{} min {} s", (whole / 60.0).floor(), whole % 60.0)
    }
}

/// `text` with a single comma read as the decimal point.
pub(crate) fn decimal_point(text: &str) -> String {
    if text.matches(',').count() == 1 {
        text.replace(',', ".")
    } else {
        text.to_string()
    }
}

/// A label without the unit in its parentheses.
pub(crate) fn caption(label: &str) -> String {
    label
        .split_once(" (")
        .map_or(label, |(head, _)| head)
        .to_string()
}

/// The unit a summary value carries after its number.
fn unit(id: &str) -> &'static str {
    match id {
        "magnification" => "\u{00D7}",
        "overlap" => " %",
        "range_mm" => " mm",
        "frame_seconds" => " s",
        _ => "",
    }
}

impl Calculator {
    pub fn new() -> Self {
        let explicit = ParamValues::new();
        let values = resolve(&explicit);
        let plan = plan(&values);
        Self {
            explicit,
            typed: BTreeMap::new(),
            errors: BTreeMap::new(),
            values,
            plan,
        }
    }

    /// The plan over the last valid entries.
    pub fn plan(&self) -> &StepPlan {
        &self.plan
    }

    /// Time per frame in seconds, from the last valid entries.
    pub fn frame_seconds(&self) -> f64 {
        self.values["frame_seconds"]
            .as_f64()
            .expect("frame_seconds is a float parameter")
    }

    /// Depth range in millimetres, from the last valid entries.
    pub fn range_mm(&self) -> f64 {
        self.values["range_mm"]
            .as_f64()
            .expect("range_mm is a float parameter")
    }

    fn objective(&self) -> bool {
        self.values.get("optics").and_then(ParamValue::as_enum) == Some("objective")
    }

    fn slots(&self) -> &'static [Option<&'static str>; 5] {
        if self.objective() {
            &OBJECTIVE_SLOTS
        } else {
            &LENS_SLOTS
        }
    }

    fn replan(&mut self) {
        self.values = resolve(&self.explicit);
        self.plan = plan(&self.values);
    }

    /// Selects the optics variant `variant_id`; an unknown id changes nothing.
    pub fn set_optics(&mut self, variant_id: &str) {
        let optics = desc("optics");
        let ParamKind::Enum { variants } = &optics.kind else {
            unreachable!("optics is an enum parameter");
        };
        let Some(variant) = variants.iter().find(|v| v.id == variant_id) else {
            return;
        };
        let value = ParamValue::parse(optics, &variant.id).expect("a declared variant parses");
        self.explicit.insert("optics".to_string(), value);
        self.replan();
    }

    /// Takes `text` typed into field slot `slot`: a valid entry re-plans, an
    /// invalid one records its violation and keeps the last plan.
    pub fn edit(&mut self, slot: usize, text: &str) {
        let Some(Some(id)) = self.slots().get(slot).copied() else {
            return;
        };
        // The echoed text carries the point.
        let text = decimal_point(text);
        self.typed.insert(id.to_string(), text.clone());
        match ParamValue::parse(desc(id), &text) {
            Ok(value) => {
                self.errors.remove(id);
                self.explicit.insert(id.to_string(), value);
                self.replan();
            }
            Err(err) => {
                let violation = err
                    .into_violations()
                    .into_iter()
                    .next()
                    .expect("ParamValue::parse returns exactly one violation");
                self.errors.insert(id.to_string(), violation);
            }
        }
    }

    pub fn view(&self) -> CalculatorView {
        let optics = desc("optics");
        let ParamKind::Enum { variants } = &optics.kind else {
            unreachable!("optics is an enum parameter");
        };
        let optics_selected = self
            .values
            .get("optics")
            .and_then(ParamValue::as_enum)
            .unwrap_or_default()
            .to_string();

        let row = |id: &str| {
            field_row(
                param_texts::STEP_PLAN,
                "calculator",
                desc(id),
                &self.values[id],
                false,
            )
        };
        // Floats read as the plain number, not at the slider's step decimals.
        let plain = |id: &str| match &self.values[id] {
            ParamValue::Float(f) => f.to_string(),
            _ => row(id).value_text.to_string(),
        };
        let key = |id| (param_texts::STEP_PLAN, id);
        let fields = self
            .slots()
            .iter()
            .map(|slot| {
                slot.map(|id| FieldView {
                    label: desc(id).label.clone(),
                    help: desc(id).help.clone(),
                    text: self.typed.get(id).cloned().unwrap_or_else(|| plain(id)),
                    error: self.errors.get(id).map(violation_text),
                })
            })
            .collect();

        let optics_value = if self.objective() { "NA" } else { "f-stop" };
        let mut entered = vec![(caption(&optics.label), optics_value.to_string())];
        let mut entered_params = vec![key("optics")];
        let order = [
            "magnification",
            "aperture",
            "na",
            "overlap",
            "range_mm",
            "frame_seconds",
        ];
        for id in order {
            if self.slots().contains(&Some(id)) {
                let value = format!("{}{}", plain(id), unit(id));
                entered.push((caption(&desc(id).label), value));
                entered_params.push(key(id));
            }
        }

        let plan = &self.plan;
        let step = format!("{} \u{00B5}m", trimmed(plan.step_nm as f64 / 1000.0));
        let depth_of_field = format!("{} \u{00B5}m", trimmed(plan.dof_um));
        let frames = plan.frames.to_string();
        let duration = duration(plan.duration_s);
        let mut calculated = Vec::new();
        if matches!(plan.optics, Optics::Lens { .. }) {
            let na = Text::plain(caption(&desc("na").label));
            calculated.push((na, format!("{:.3}", plan.na)));
        }
        for (key, value) in [
            (TextKey::CalculatorDepthOfField, &depth_of_field),
            (TextKey::CalculatorStep, &step),
            (TextKey::Frames, &frames),
            (TextKey::CalculatorDuration, &duration),
        ] {
            calculated.push((Text::new(key), value.clone()));
        }

        CalculatorView {
            optics_labels: variants.iter().map(|v| v.label.clone()).collect(),
            optics_ids: variants.iter().map(|v| v.id.clone()).collect(),
            optics_selected,
            optics_help: optics.help.clone(),
            objective: self.objective(),
            fields,
            field_params: self.slots().iter().map(|slot| slot.map(key)).collect(),
            entered,
            entered_params,
            calculated,
            step,
            depth_of_field,
            frames,
            duration,
            planes: plan.frames.min(MAX_PLANES) as usize,
            overlap: (self.values["overlap"].as_f64().unwrap_or_default() / 100.0) as f32,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_names_the_aperture_by_the_selected_optics() {
        let mut calculator = Calculator::new();
        let view = calculator.view();
        assert_eq!(
            view.entered[0],
            ("Optics".to_string(), "f-stop".to_string())
        );
        assert_eq!(view.entered[2].0, "f-stop");

        calculator.set_optics("objective");
        let view = calculator.view();
        assert_eq!(view.entered[0], ("Optics".to_string(), "NA".to_string()));
        assert_eq!(view.entered[1].0, "Numerical aperture");
    }
}
