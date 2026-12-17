// SPDX-License-Identifier: GPL-3.0-only

//! What a function chip and its flyout show, built from a registry entry, its
//! availability and its current values. Plain Rust, no `use slint::`.

use crate::function_registry::{Availability, ChipFace, EditorFunction, FunctionGroup, FunctionId};
use crate::input_map::{InputTable, key_caps};
use crate::param_texts;
use crate::settings_panel::{
    ParamDesc, ParamKind, ParamValue, ParamValues, RowKind, field_row_for, slider_fraction,
    step_decimals,
};
use crate::texts::{Text, TextKey};

/// The dot's diameter range in px, from the smallest to the largest brush.
const DOT_MIN: f32 = 2.0;
const DOT_MAX: f32 = 14.0;

/// One function's chip.
#[derive(Debug, Clone, PartialEq)]
pub struct ChipModel {
    pub id: FunctionId,
    pub label: TextKey,
    /// The glyph's name, for a function drawn with an icon.
    pub icon: Option<&'static str>,
    /// The dot's diameter in px, for a function drawn with a size dot.
    pub dot_diameter: Option<f32>,
    /// The size dot's colour; `None` draws it in the chip's own ink.
    pub dot_color: Option<[u8; 3]>,
    /// The quieter text beside the label.
    pub value_text: Option<String>,
    /// The (setting, variant) `value_text` names, when it is a choice.
    pub value_choice: Option<(&'static str, String)>,
    pub active: bool,
    pub muted: bool,
    pub open: bool,
    /// Opened from the search while unpinned; drawn with a dashed edge.
    pub temporary: bool,
}

/// One function's row in the search list.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchRow {
    pub id: FunctionId,
    pub label: TextKey,
    pub icon: Option<&'static str>,
    pub dot_diameter: Option<f32>,
    pub key_caps: Vec<String>,
    /// Why the function is unavailable, when it is.
    pub reason: Option<TextKey>,
    pub muted: bool,
    pub pinned: bool,
    /// Whether the row's pin button can be pressed: a pinned row can always
    /// be unpinned, an unpinned one only while the bar has room.
    pub pin_enabled: bool,
    /// The row the keyboard selection is on.
    pub highlighted: bool,
}

/// The most functions the bar pins, so its chips, the search field and the
/// fixed group fit the minimum window.
pub const PIN_LIMIT: usize = 3;

/// `pins` with `id` removed when pinned, or added when the bar has room;
/// `None` when `id` is unpinned and the bar is full.
pub fn toggle_pin<T: Copy + PartialEq>(pins: &[T], id: T) -> Option<Vec<T>> {
    if pins.contains(&id) {
        return Some(pins.iter().copied().filter(|&p| p != id).collect());
    }
    (pins.len() < PIN_LIMIT).then(|| [pins, &[id]].concat())
}

/// Whether pressing `id`'s pin button changes anything.
pub fn pin_enabled<T: Copy + PartialEq>(pins: &[T], id: T) -> bool {
    toggle_pin(pins, id).is_some()
}

/// The search list's footer: the pin count.
pub fn pin_footer(count: usize) -> Text {
    Text::new(TextKey::FunctionSearchPinned)
        .value(PIN_LIMIT.to_string())
        .count(count)
}

/// Whether the bar holds a temporary chip beside a full set of pins, the
/// one case where every chip drops its value text to fit.
pub fn full_bar(pinned: usize, temporary: bool) -> bool {
    pinned >= PIN_LIMIT && temporary
}

/// The search rows of one registry group, under its heading.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchGroup {
    pub label: TextKey,
    pub rows: Vec<SearchRow>,
}

/// Whether `label` contains `query` ignoring case; surrounding whitespace
/// in `query` is ignored and an empty query matches every label.
fn matches_query(label: &str, query: &str) -> bool {
    label.to_lowercase().contains(&query.trim().to_lowercase())
}

/// The rows whose shown name, which `words` gives per id, matches `query`,
/// grouped in order of each group's first row; a group with no matching row is
/// left out.
pub fn search_groups<'a>(
    rows: Vec<(FunctionGroup, SearchRow)>,
    query: &str,
    words: impl Fn(FunctionId) -> &'a str,
) -> Vec<SearchGroup> {
    let mut groups: Vec<(FunctionGroup, SearchGroup)> = Vec::new();
    for (group, row) in rows
        .into_iter()
        .filter(|(_, row)| matches_query(words(row.id), query))
    {
        match groups.iter_mut().find(|(g, _)| *g == group) {
            Some((_, found)) => found.rows.push(row),
            None => groups.push((
                group,
                SearchGroup {
                    label: group.label(),
                    rows: vec![row],
                },
            )),
        }
    }
    groups.into_iter().map(|(_, group)| group).collect()
}

/// One setting's row in a flyout, carrying what the row draws and nothing
/// of its descriptor.
#[derive(Debug, Clone, PartialEq)]
pub struct FlyoutRow {
    /// `"linear-float"`, `"log-float"` or `"int"` (a slider), `"enum"` (a
    /// button group) or `"bool"` (a switch).
    pub kind: &'static str,
    pub id: String,
    pub label: String,
    /// The setting's help sentence, the caption's tooltip.
    pub help: String,
    /// A slider's readout, an enum's selected label; empty for a switch.
    pub value_text: String,
    /// A slider's thumb position, `0.0..=1.0`.
    pub fraction: f32,
    pub choices: Vec<String>,
    pub choice_ids: Vec<String>,
    /// An enum's selected variant id.
    pub selected: String,
    /// A switch's state.
    pub on: bool,
    pub locked: bool,
}

/// One function's flyout.
#[derive(Debug, Clone, PartialEq)]
pub struct FlyoutModel {
    /// The schema the rows' texts are looked up in ([`crate::param_texts`]).
    pub schema: String,
    pub title: TextKey,
    pub key_caps: Vec<String>,
    pub how_to: Option<TextKey>,
    /// The reason a function is unavailable.
    pub notice: Option<TextKey>,
    pub rows: Vec<FlyoutRow>,
    /// Every row is dimmed and refuses edits.
    pub locked: bool,
}

fn value_of<'a>(desc: &'a ParamDesc, values: &'a ParamValues) -> &'a ParamValue {
    values.get(&desc.id).unwrap_or(&desc.default)
}

fn flyout_row(
    entry: &EditorFunction,
    desc: &ParamDesc,
    values: &ParamValues,
    locked: bool,
) -> FlyoutRow {
    let value = value_of(desc, values);
    let id = entry.id.to_string();
    let row = field_row_for(&param_texts::function(&id), &id, desc, value, false, None);
    let unit = entry.unit(&desc.id);
    let (kind, value_text) = match row.kind {
        RowKind::LogFloat => (
            "log-float",
            format!(
                "{:.*}{unit}",
                step_decimals(step_of(&desc.kind)),
                value.as_f64().unwrap_or_default()
            ),
        ),
        RowKind::LinearFloat => ("linear-float", format!("{}{unit}", row.value_text)),
        RowKind::Int => ("int", format!("{}{unit}", row.value_text)),
        RowKind::Enum => ("enum", row.value_text.clone()),
        RowKind::Bool => ("bool", String::new()),
        _ => unreachable!("field_row_for builds only control rows"),
    };
    FlyoutRow {
        kind,
        id: row.id,
        label: row.label,
        help: row.help,
        value_text,
        fraction: row.fraction,
        choices: row.choices,
        choice_ids: row.choice_ids,
        selected: if kind == "enum" {
            row.selected.clone()
        } else {
            String::new()
        },
        on: kind == "bool" && row.selected == "true",
        locked,
    }
}

/// The step a `Float` descriptor declares; `1` for any other shape.
fn step_of(kind: &ParamKind) -> f64 {
    if let &ParamKind::Float { step, .. } = kind {
        step
    } else {
        1.0
    }
}

/// The chip for `entry`: `selected` is the tool in use, `open` whether its
/// flyout is showing. A muted chip is never active.
pub fn chip_model(
    entry: &EditorFunction,
    availability: Availability,
    values: &ParamValues,
    selected: FunctionId,
    open: bool,
) -> ChipModel {
    let set = entry.settings();
    let muted = availability != Availability::Available;
    let dot_diameter = match entry.face {
        ChipFace::SizeDot { setting } => set.iter().find(|d| d.id == setting).map(|desc| {
            let fraction = slider_fraction(
                value_of(desc, values).as_f64().unwrap_or_default(),
                &desc.kind,
            );
            DOT_MIN + (DOT_MAX - DOT_MIN) * fraction
        }),
        ChipFace::Icon(_) => None,
    };
    let shown = entry.value_setting.and_then(|setting| {
        let desc = set.iter().find(|d| d.id == setting)?;
        Some((setting, flyout_row(entry, desc, values, muted)))
    });
    let value_choice = shown
        .as_ref()
        .filter(|(_, row)| row.kind == "enum")
        .map(|(setting, row)| (*setting, row.selected.clone()));
    let value_text = shown.map(|(_, row)| row.value_text);
    ChipModel {
        id: entry.id,
        label: entry.label,
        icon: match entry.face {
            ChipFace::Icon(name) => Some(name),
            ChipFace::SizeDot { .. } => None,
        },
        dot_diameter,
        dot_color: None,
        value_text,
        value_choice,
        active: !muted && entry.id == selected,
        muted,
        open,
        temporary: false,
    }
}

/// The flyout for `entry` over the settings `descs`, with the key its
/// action has in `table`.
pub fn flyout_model(
    entry: &EditorFunction,
    availability: Availability,
    table: &InputTable,
    descs: &[ParamDesc],
    values: &ParamValues,
) -> FlyoutModel {
    let notice = match availability {
        Availability::Available => None,
        Availability::Unavailable { reason } => Some(reason),
    };
    let locked = notice.is_some();
    FlyoutModel {
        schema: param_texts::function(&entry.id.to_string()),
        title: entry.label,
        key_caps: entry.key(table).map(|t| key_caps(&t)).unwrap_or_default(),
        how_to: entry.how_to,
        notice,
        rows: descs
            .iter()
            .map(|desc| flyout_row(entry, desc, values, locked))
            .collect(),
        locked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: FunctionId) -> (FunctionGroup, SearchRow) {
        let entry = id.entry();
        (
            entry.group,
            SearchRow {
                id,
                label: entry.label,
                icon: None,
                dot_diameter: None,
                key_caps: Vec::new(),
                reason: None,
                muted: false,
                pinned: true,
                pin_enabled: true,
                highlighted: false,
            },
        )
    }

    fn registry_rows() -> Vec<(FunctionGroup, SearchRow)> {
        FunctionId::ALL.into_iter().map(row).collect()
    }

    /// Words unlike the English labels, as another language shows them.
    fn words(id: FunctionId) -> &'static str {
        match id {
            FunctionId::Brush => "Pinsel",
            FunctionId::Pipette => "Farbw\u{e4}hler",
        }
    }

    fn found(query: &str) -> Vec<FunctionId> {
        search_groups(registry_rows(), query, words)
            .into_iter()
            .flat_map(|g| g.rows)
            .map(|r| r.id)
            .collect()
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn function_search_filter_matches_a_case_insensitive_substring_of_the_shown_words() {
        for query in ["farb", "FARB", "Farbw\u{e4}hler", "W\u{c4}HLER"] {
            assert_eq!(found(query), [FunctionId::Pipette], "query {query:?}");
        }
        assert_eq!(found("pins"), [FunctionId::BRUSH]);
        for english in ["pipette", "brush", "preview", "fuse"] {
            assert!(found(english).is_empty(), "query {english:?}");
        }
        assert!(found("zzz").is_empty(), "no match, no group");
    }

    #[test]
    fn function_search_filter_ignores_surrounding_whitespace() {
        assert_eq!(found(" pinsel "), [FunctionId::BRUSH]);
        assert_eq!(found("\tfarb\n"), [FunctionId::Pipette]);
        assert!(found("pin sel").is_empty(), "an inner space is searched");
        for blank in ["", " ", " \t\n"] {
            assert_eq!(found(blank), FunctionId::ALL, "query {blank:?} lists all");
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn function_search_filter_matches_a_row_without_words_only_when_blank() {
        let unworded = |query| search_groups(registry_rows(), query, |_| "");
        assert!(unworded("p").is_empty());
        assert_eq!(unworded(" ")[0].rows.len(), FunctionId::ALL.len());
    }

    #[test]
    fn function_search_filter_groups_by_first_appearance_and_drops_empty_groups() {
        let groups = search_groups(registry_rows(), "", words);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].label, FunctionGroup::Retouch.label());
        let ids: Vec<_> = groups[0].rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, FunctionId::ALL, "registry order inside the group");

        let reversed: Vec<_> = registry_rows().into_iter().rev().collect();
        let groups = search_groups(reversed, "", words);
        let ids: Vec<_> = groups[0].rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, [FunctionId::Pipette, FunctionId::BRUSH], "input order");
    }

    #[test]
    fn function_search_filter_survives_unusual_queries() {
        for query in ["\u{130}", "\u{df}", "\u{1f600}", "e\u{301}", "\u{0}"] {
            assert!(found(query).is_empty(), "query {query:?}");
        }
        let long = "pinsel".repeat(10_000 / 6 + 1);
        assert!(found(&long).is_empty());
        assert!(!matches_query("\u{130}stanbul", "x"));
        assert!(matches_query("\u{df}", "\u{df}"));
    }

    #[test]
    fn function_search_filter_labels_the_group() {
        assert_eq!(
            FunctionGroup::Retouch.label(),
            TextKey::FunctionHeadingRetouch
        );
    }

    /// Every pin set of zero to three ids drawn from `ids`, in every order.
    fn pin_sets<T: Copy + PartialEq>(ids: &[T]) -> Vec<Vec<T>> {
        fn extend<T: Copy + PartialEq>(ids: &[T], at: &mut Vec<T>, out: &mut Vec<Vec<T>>) {
            out.push(at.clone());
            if at.len() == PIN_LIMIT {
                return;
            }
            for &id in ids {
                if !at.contains(&id) {
                    at.push(id);
                    extend(ids, at, out);
                    at.pop();
                }
            }
        }
        let mut out = Vec::new();
        extend(ids, &mut Vec::new(), &mut out);
        out
    }

    #[test]
    fn pin_rules_toggle_removes_a_pinned_id_and_adds_an_unpinned_one_under_the_limit() {
        let ids = ["a", "b", "c", "d"];
        let mut checked = 0;
        for pins in pin_sets(&ids) {
            for id in ids {
                let toggled = toggle_pin(&pins, id);
                if pins.contains(&id) {
                    let expected: Vec<_> = pins.iter().copied().filter(|&p| p != id).collect();
                    assert_eq!(toggled, Some(expected), "unpin {id} from {pins:?}");
                } else if pins.len() < PIN_LIMIT {
                    let mut expected = pins.clone();
                    expected.push(id);
                    assert_eq!(toggled, Some(expected), "pin {id} to {pins:?}");
                } else {
                    assert_eq!(toggled, None, "a fourth pin is refused at {pins:?}");
                }
                checked += 1;
            }
        }
        assert!(checked > 100, "{checked} cases");
    }

    #[test]
    fn pin_rules_a_full_set_enables_only_its_own_pins() {
        let full = ["a", "b", "c"];
        assert_eq!(toggle_pin(&full, "d"), None);
        for id in full {
            assert!(pin_enabled(&full, id), "{id} can be unpinned");
        }
        assert!(!pin_enabled(&full, "d"));

        for pins in [&[][..], &["a"], &["a", "b"]] {
            for id in ["a", "b", "c", "d"] {
                assert!(pin_enabled(pins, id), "{id} beside {pins:?}");
            }
        }
    }

    #[test]
    fn pin_rules_hold_over_registered_ids() {
        let both = FunctionId::ALL;
        assert_eq!(
            toggle_pin(&both, FunctionId::BRUSH),
            Some(vec![FunctionId::Pipette])
        );
        assert_eq!(
            toggle_pin(&[FunctionId::Pipette], FunctionId::BRUSH),
            Some(vec![FunctionId::Pipette, FunctionId::BRUSH])
        );
        assert!(pin_enabled(&[], FunctionId::BRUSH));
    }

    #[test]
    fn pin_rules_footer_counts_the_pins() {
        for count in 0..=PIN_LIMIT {
            assert_eq!(
                pin_footer(count),
                Text::new(TextKey::FunctionSearchPinned)
                    .value("3")
                    .count(count)
            );
        }
    }

    #[test]
    fn pin_rules_bar_is_full_only_with_three_pins_and_a_temporary_chip() {
        for pinned in 0..=PIN_LIMIT {
            for temporary in [false, true] {
                assert_eq!(
                    full_bar(pinned, temporary),
                    pinned == PIN_LIMIT && temporary,
                    "{pinned} pinned, temporary {temporary}"
                );
            }
        }
    }
}
