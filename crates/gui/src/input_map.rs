// SPDX-License-Identifier: GPL-3.0-only

//! The input table as data: one `Trigger` -> `Action` lookup, shared by
//! stacking and editor mode. No
//! `use slint::` and no `use wgpu::` anywhere in this file --
//! `crates/gui/tests/it/input_map.rs`'s `input_modules_are_slint_free` scans it
//! the same way `controller_api_is_slint_free` scans `controller.rs`.

use std::fmt;
use std::str::FromStr;

use crate::controller::ShellMode;

/// The controller-tracked pseudo-modifier `space` sits beside the three
/// real keyboard modifiers Slint reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub space: bool,
}

impl Modifiers {
    pub const NONE: Self = Self {
        ctrl: false,
        shift: false,
        alt: false,
        space: false,
    };

    /// `self` with `shift` forced on -- the horizontal-wheel axis
    /// normalisation.
    pub fn with_shift(self) -> Self {
        Self {
            shift: true,
            ..self
        }
    }
}

/// Mapped from `slint::platform::PointerEventButton` in `bridge.rs`, never
/// here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
    Other,
}

fn button_token(button: Button) -> &'static str {
    match button {
        Button::Left => "left",
        Button::Middle => "middle",
        Button::Right => "right",
        Button::Other => "other",
    }
}

/// One gesture the window can dispatch, carrying the modifiers active when
/// it fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Wheel(Modifiers),
    Drag { button: Button, mods: Modifiers },
    Click { button: Button, mods: Modifiers },
    Key { key: char, mods: Modifiers },
}

/// The keys spelled and drawn by name: Slint's character, the table's
/// spelling, the cap.
const NAMED_KEYS: [(char, &str, &str); 4] = [
    ('\u{F702}', "arrow-left", "\u{2190}"),
    ('\u{F703}', "arrow-right", "\u{2192}"),
    ('\u{1B}', "esc", "Esc"),
    ('\u{F70B}', "f8", "F8"),
];

/// A trigger spelling `Trigger::from_str` refused, by name -- names the
/// accepted device tokens so the message is self-documenting.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "unknown trigger {spelling:?} -- accepted device tokens: wheel, left-drag, middle-drag, \
     right-drag, left-click, middle-click, right-click, arrow-left, arrow-right, esc, f8, or a \
     single character, each optionally prefixed by ctrl+/shift+/alt+/space+ in that order"
)]
pub struct TriggerParseError {
    pub spelling: String,
}

fn modifier_prefix(rest: &str) -> (Modifiers, &str) {
    let mut mods = Modifiers::NONE;
    let mut rest = rest;
    loop {
        if let Some(r) = rest.strip_prefix("ctrl+") {
            mods.ctrl = true;
            rest = r;
        } else if let Some(r) = rest.strip_prefix("shift+") {
            mods.shift = true;
            rest = r;
        } else if let Some(r) = rest.strip_prefix("alt+") {
            mods.alt = true;
            rest = r;
        } else if let Some(r) = rest.strip_prefix("space+") {
            mods.space = true;
            rest = r;
        } else {
            break;
        }
    }
    (mods, rest)
}

impl FromStr for Trigger {
    type Err = TriggerParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (mods, device) = modifier_prefix(s);
        let err = || TriggerParseError {
            spelling: s.to_string(),
        };
        match device {
            "wheel" => Ok(Trigger::Wheel(mods)),
            "left-drag" => Ok(Trigger::Drag {
                button: Button::Left,
                mods,
            }),
            "middle-drag" => Ok(Trigger::Drag {
                button: Button::Middle,
                mods,
            }),
            "right-drag" => Ok(Trigger::Drag {
                button: Button::Right,
                mods,
            }),
            "left-click" => Ok(Trigger::Click {
                button: Button::Left,
                mods,
            }),
            "middle-click" => Ok(Trigger::Click {
                button: Button::Middle,
                mods,
            }),
            "right-click" => Ok(Trigger::Click {
                button: Button::Right,
                mods,
            }),
            "" => Err(err()),
            _ if let Some(&(key, ..)) = NAMED_KEYS.iter().find(|(_, name, _)| *name == device) => {
                Ok(Trigger::Key { key, mods })
            }
            _ => {
                let mut chars = device.chars();
                match (chars.next(), chars.next()) {
                    (Some(key), None) => Ok(Trigger::Key { key, mods }),
                    _ => Err(err()),
                }
            }
        }
    }
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mods = match self {
            Trigger::Wheel(m) | Trigger::Key { mods: m, .. } => *m,
            Trigger::Drag { mods, .. } | Trigger::Click { mods, .. } => *mods,
        };
        if mods.ctrl {
            write!(f, "ctrl+")?;
        }
        if mods.shift {
            write!(f, "shift+")?;
        }
        if mods.alt {
            write!(f, "alt+")?;
        }
        if mods.space {
            write!(f, "space+")?;
        }
        match self {
            Trigger::Wheel(_) => write!(f, "wheel"),
            Trigger::Drag { button, .. } => write!(f, "{}-drag", button_token(*button)),
            Trigger::Click { button, .. } => write!(f, "{}-click", button_token(*button)),
            Trigger::Key { key, .. } => match NAMED_KEYS.iter().find(|(c, ..)| c == key) {
                Some((_, name, _)) => write!(f, "{name}"),
                None => write!(f, "{key}"),
            },
        }
    }
}

/// The caps a trigger is drawn as: modifiers in `Ctrl`, `Shift`, `Alt`,
/// `Space` order, then the key upper-cased (a named key as its cap) or
/// `Click`, `Drag` or `Wheel`, with `Middle` or `Right` ahead of a non-left button.
pub fn key_caps(trigger: &Trigger) -> Vec<String> {
    let (mods, device) = match trigger {
        Trigger::Wheel(mods) => (*mods, "Wheel".to_string()),
        Trigger::Drag { button, mods } => (*mods, button_cap(*button, "Drag")),
        Trigger::Click { button, mods } => (*mods, button_cap(*button, "Click")),
        Trigger::Key { key, mods } => {
            let cap = NAMED_KEYS
                .iter()
                .find(|(c, ..)| c == key)
                .map_or_else(|| key.to_uppercase().to_string(), |&(.., cap)| cap.into());
            (*mods, cap)
        }
    };
    [
        (mods.ctrl, "Ctrl"),
        (mods.shift, "Shift"),
        (mods.alt, "Alt"),
        (mods.space, "Space"),
    ]
    .into_iter()
    .filter(|(held, _)| *held)
    .map(|(_, cap)| cap.to_string())
    .chain([device])
    .collect()
}

fn button_cap(button: Button, gesture: &str) -> String {
    match button {
        Button::Left => gesture.to_string(),
        Button::Middle => format!("Middle {gesture}"),
        Button::Right => format!("Right {gesture}"),
        Button::Other => format!("Other {gesture}"),
    }
}

/// The actions the table can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    ZoomAtCursor,
    StepSourceFrame,
    PanHorizontal,
    Pan,
    BrushSize,
    BrushSoftness,
    Undo,
    Redo,
    PickSourceUnderPointer,
    Paint,
    BrushModeNormal,
    BrushModeLighten,
    BrushModeDarken,
    BrushModeDetail,
    ToggleBrushPreview,
    OpenFunctionSearch,
    JogBack,
    JogForward,
    JogBackFine,
    JogForwardFine,
    StopMotion,
    ToggleOverlay,
    CycleOverlayMode,
}

impl Action {
    pub const ALL: [Action; 23] = [
        Action::ZoomAtCursor,
        Action::StepSourceFrame,
        Action::PanHorizontal,
        Action::Pan,
        Action::BrushSize,
        Action::BrushSoftness,
        Action::Undo,
        Action::Redo,
        Action::PickSourceUnderPointer,
        Action::Paint,
        Action::BrushModeNormal,
        Action::BrushModeLighten,
        Action::BrushModeDarken,
        Action::BrushModeDetail,
        Action::ToggleBrushPreview,
        Action::OpenFunctionSearch,
        Action::JogBack,
        Action::JogForward,
        Action::JogBackFine,
        Action::JogForwardFine,
        Action::StopMotion,
        Action::ToggleOverlay,
        Action::CycleOverlayMode,
    ];
}

/// An action spelling `Action::from_str` refused, by name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "unknown action {spelling:?} -- accepted actions: zoom-at-cursor, step-source-frame, \
     pan-horizontal, pan, brush-size, brush-softness, undo, redo, \
     pick-source-under-pointer, paint, brush-mode-normal, brush-mode-lighten, \
     brush-mode-darken, brush-mode-detail, toggle-brush-preview, open-function-search, \
     jog-back, jog-forward, jog-back-fine, jog-forward-fine, stop-motion, toggle-overlay, \
     cycle-overlay-mode"
)]
pub struct ActionParseError {
    pub spelling: String,
}

impl FromStr for Action {
    type Err = ActionParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "zoom-at-cursor" => Ok(Action::ZoomAtCursor),
            "step-source-frame" => Ok(Action::StepSourceFrame),
            "pan-horizontal" => Ok(Action::PanHorizontal),
            "pan" => Ok(Action::Pan),
            "brush-size" => Ok(Action::BrushSize),
            "brush-softness" => Ok(Action::BrushSoftness),
            "undo" => Ok(Action::Undo),
            "redo" => Ok(Action::Redo),
            "pick-source-under-pointer" => Ok(Action::PickSourceUnderPointer),
            "paint" => Ok(Action::Paint),
            "brush-mode-normal" => Ok(Action::BrushModeNormal),
            "brush-mode-lighten" => Ok(Action::BrushModeLighten),
            "brush-mode-darken" => Ok(Action::BrushModeDarken),
            "brush-mode-detail" => Ok(Action::BrushModeDetail),
            "toggle-brush-preview" => Ok(Action::ToggleBrushPreview),
            "open-function-search" => Ok(Action::OpenFunctionSearch),
            "jog-back" => Ok(Action::JogBack),
            "jog-forward" => Ok(Action::JogForward),
            "jog-back-fine" => Ok(Action::JogBackFine),
            "jog-forward-fine" => Ok(Action::JogForwardFine),
            "stop-motion" => Ok(Action::StopMotion),
            "toggle-overlay" => Ok(Action::ToggleOverlay),
            "cycle-overlay-mode" => Ok(Action::CycleOverlayMode),
            _ => Err(ActionParseError {
                spelling: s.to_string(),
            }),
        }
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Action::ZoomAtCursor => "zoom-at-cursor",
            Action::StepSourceFrame => "step-source-frame",
            Action::PanHorizontal => "pan-horizontal",
            Action::Pan => "pan",
            Action::BrushSize => "brush-size",
            Action::BrushSoftness => "brush-softness",
            Action::Undo => "undo",
            Action::Redo => "redo",
            Action::PickSourceUnderPointer => "pick-source-under-pointer",
            Action::Paint => "paint",
            Action::BrushModeNormal => "brush-mode-normal",
            Action::BrushModeLighten => "brush-mode-lighten",
            Action::BrushModeDarken => "brush-mode-darken",
            Action::BrushModeDetail => "brush-mode-detail",
            Action::ToggleBrushPreview => "toggle-brush-preview",
            Action::OpenFunctionSearch => "open-function-search",
            Action::JogBack => "jog-back",
            Action::JogForward => "jog-forward",
            Action::JogBackFine => "jog-back-fine",
            Action::JogForwardFine => "jog-forward-fine",
            Action::StopMotion => "stop-motion",
            Action::ToggleOverlay => "toggle-overlay",
            Action::CycleOverlayMode => "cycle-overlay-mode",
        };
        write!(f, "{s}")
    }
}

impl Action {
    /// The name the settings table shows; [`Display`](fmt::Display) gives
    /// the id the settings file stores.
    pub fn label(self) -> &'static str {
        match self {
            Action::ZoomAtCursor => "Zoom",
            Action::StepSourceFrame => "Step through frames",
            Action::PanHorizontal => "Pan sideways",
            Action::Pan => "Pan",
            Action::BrushSize => "Brush size",
            Action::BrushSoftness => "Brush softness",
            Action::Undo => "Undo",
            Action::Redo => "Redo",
            Action::PickSourceUnderPointer => "Show source frame",
            Action::Paint => "Paint",
            Action::BrushModeNormal => "Brush: Normal",
            Action::BrushModeLighten => "Brush: Lighten",
            Action::BrushModeDarken => "Brush: Darken",
            Action::BrushModeDetail => "Brush: Detail",
            Action::ToggleBrushPreview => "Brush preview",
            Action::OpenFunctionSearch => "Search tools",
            Action::JogBack => "Jog back",
            Action::JogForward => "Jog forward",
            Action::JogBackFine => "Jog back (fine)",
            Action::JogForwardFine => "Jog forward (fine)",
            Action::StopMotion => "Stop motion",
            Action::ToggleOverlay => "Overlay",
            Action::CycleOverlayMode => "Overlay mode",
        }
    }
}

/// One row of the flat, trigger-keyed table. `None` is an explicit `—`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    pub trigger: Trigger,
    pub stacking: Option<Action>,
    pub editor: Option<Action>,
}

const M: Modifiers = Modifiers::NONE;

/// Trigger-keyed entries, presented as display rows -- the ninth (`Paint`'s
/// drag) is a hidden row, absent from `DISPLAY_ROWS`, and the fifteenth
/// (`ctrl+k`) is listed only while the function search is available.
/// `defaults_match_the_settled_table` asserts the mapping row for row.
pub const DEFAULT_BINDINGS: [Binding; 22] = [
    Binding {
        trigger: Trigger::Wheel(M),
        stacking: Some(Action::ZoomAtCursor),
        editor: Some(Action::ZoomAtCursor),
    },
    Binding {
        trigger: Trigger::Wheel(Modifiers { ctrl: true, ..M }),
        stacking: Some(Action::StepSourceFrame),
        editor: Some(Action::StepSourceFrame),
    },
    Binding {
        trigger: Trigger::Wheel(Modifiers { shift: true, ..M }),
        stacking: Some(Action::PanHorizontal),
        editor: Some(Action::BrushSize),
    },
    Binding {
        trigger: Trigger::Drag {
            button: Button::Middle,
            mods: M,
        },
        stacking: Some(Action::Pan),
        editor: Some(Action::Pan),
    },
    Binding {
        trigger: Trigger::Drag {
            button: Button::Left,
            mods: Modifiers { space: true, ..M },
        },
        stacking: Some(Action::Pan),
        editor: Some(Action::Pan),
    },
    Binding {
        trigger: Trigger::Key {
            key: 'z',
            mods: Modifiers { ctrl: true, ..M },
        },
        stacking: None,
        editor: Some(Action::Undo),
    },
    Binding {
        trigger: Trigger::Key {
            key: 'z',
            mods: Modifiers {
                ctrl: true,
                shift: true,
                ..M
            },
        },
        stacking: None,
        editor: Some(Action::Redo),
    },
    Binding {
        trigger: Trigger::Click {
            button: Button::Left,
            mods: Modifiers { alt: true, ..M },
        },
        stacking: Some(Action::PickSourceUnderPointer),
        editor: Some(Action::PickSourceUnderPointer),
    },
    Binding {
        trigger: Trigger::Drag {
            button: Button::Left,
            mods: M,
        },
        stacking: None,
        editor: Some(Action::Paint),
    },
    Binding {
        trigger: Trigger::Key { key: '1', mods: M },
        stacking: None,
        editor: Some(Action::BrushModeNormal),
    },
    Binding {
        trigger: Trigger::Key { key: '2', mods: M },
        stacking: None,
        editor: Some(Action::BrushModeLighten),
    },
    Binding {
        trigger: Trigger::Key { key: '3', mods: M },
        stacking: None,
        editor: Some(Action::BrushModeDarken),
    },
    Binding {
        trigger: Trigger::Key { key: '4', mods: M },
        stacking: None,
        editor: Some(Action::BrushModeDetail),
    },
    Binding {
        trigger: Trigger::Key { key: 'p', mods: M },
        stacking: None,
        editor: Some(Action::ToggleBrushPreview),
    },
    Binding {
        trigger: Trigger::Key {
            key: 'k',
            mods: Modifiers { ctrl: true, ..M },
        },
        stacking: None,
        editor: Some(Action::OpenFunctionSearch),
    },
    Binding {
        trigger: Trigger::Key {
            key: '\u{F702}',
            mods: M,
        },
        stacking: Some(Action::JogBack),
        editor: None,
    },
    Binding {
        trigger: Trigger::Key {
            key: '\u{F703}',
            mods: M,
        },
        stacking: Some(Action::JogForward),
        editor: None,
    },
    Binding {
        trigger: Trigger::Key {
            key: '\u{F702}',
            mods: Modifiers { shift: true, ..M },
        },
        stacking: Some(Action::JogBackFine),
        editor: None,
    },
    Binding {
        trigger: Trigger::Key {
            key: '\u{F703}',
            mods: Modifiers { shift: true, ..M },
        },
        stacking: Some(Action::JogForwardFine),
        editor: None,
    },
    Binding {
        trigger: Trigger::Key {
            key: '\u{F70B}',
            mods: M,
        },
        stacking: Some(Action::StopMotion),
        editor: None,
    },
    Binding {
        trigger: Trigger::Key { key: 'o', mods: M },
        stacking: Some(Action::ToggleOverlay),
        editor: Some(Action::ToggleOverlay),
    },
    Binding {
        trigger: Trigger::Key {
            key: 'o',
            mods: Modifiers { shift: true, ..M },
        },
        stacking: Some(Action::CycleOverlayMode),
        editor: Some(Action::CycleOverlayMode),
    },
];

/// The display rows the settings table shows, `—` where the column is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputRowView {
    pub input: String,
    pub stacking: String,
    pub editor: String,
}

/// One heading of the settings table and its rows, in table order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputGroupView {
    pub heading: &'static str,
    pub rows: Vec<InputRowView>,
}

/// The settings table's groups, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Project,
    View,
    Frames,
    Painting,
    History,
    Search,
    Motion,
    Window,
    Other,
}

impl Group {
    fn of(action: Action) -> Self {
        match action {
            Action::ZoomAtCursor
            | Action::Pan
            | Action::PanHorizontal
            | Action::ToggleOverlay
            | Action::CycleOverlayMode => Group::View,
            Action::StepSourceFrame | Action::PickSourceUnderPointer => Group::Frames,
            Action::BrushSize
            | Action::BrushSoftness
            | Action::Paint
            | Action::BrushModeNormal
            | Action::BrushModeLighten
            | Action::BrushModeDarken
            | Action::BrushModeDetail
            | Action::ToggleBrushPreview => Group::Painting,
            Action::Undo | Action::Redo => Group::History,
            Action::OpenFunctionSearch => Group::Search,
            Action::JogBack
            | Action::JogForward
            | Action::JogBackFine
            | Action::JogForwardFine
            | Action::StopMotion => Group::Motion,
        }
    }

    fn heading(self) -> &'static str {
        match self {
            Group::Project => "PROJECT",
            Group::View => "VIEW",
            Group::Frames => "FRAMES",
            Group::Painting => "BRUSH",
            Group::History => "HISTORY",
            Group::Search => "SEARCH",
            Group::Motion => "MOTION",
            Group::Window => "WINDOW",
            Group::Other => "OTHER",
        }
    }
}

/// Shortcuts handled outside `InputTable` that no `[input]` table can rebind:
/// listed read-only, the same action in both columns.
const FIXED_ROWS: [(Group, &str, &str); 5] = [
    (Group::Project, "Ctrl + N", "New project"),
    (Group::Project, "Ctrl + O", "Open project"),
    (Group::Project, "Ctrl + S", "Save project"),
    (Group::Project, "Ctrl + W", "Close project"),
    (Group::Window, "Esc", "Close panel"),
];

/// The `DEFAULT_BINDINGS` indices each display row merges --
/// `[5, 6]` (Ctrl+Z / Ctrl+Shift+Z) is the one row whose two triggers name
/// *different* actions per mode column.
const DISPLAY_ROWS: [&[usize]; 17] = [
    &[0],
    &[1],
    &[2],
    &[3, 4],
    &[5, 6],
    &[7],
    &[9],
    &[10],
    &[11],
    &[12],
    &[13],
    &[14],
    &[15, 17],
    &[16, 18],
    &[19],
    &[20],
    &[21],
];

/// A trigger as the settings table prints it: its [`key_caps`] joined by
/// ` + `.
fn table_input(trigger: &Trigger) -> String {
    key_caps(trigger).join(" + ")
}

fn column(
    bindings: &[Binding],
    group: &[usize],
    select: impl Fn(&Binding) -> Option<Action>,
) -> String {
    let mut values: Vec<Action> = Vec::new();
    for &i in group {
        if let Some(action) = select(&bindings[i])
            && values.last() != Some(&action)
        {
            values.push(action);
        }
    }
    if values.is_empty() {
        "—".to_string()
    } else {
        values
            .iter()
            .map(|action| action.label())
            .collect::<Vec<_>>()
            .join(" / ")
    }
}

/// The whole table: one `Vec<Binding>`, `Default` = the shipped defaults, so
/// `AppController::new()` already has the table before any disk access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputTable {
    pub bindings: Vec<Binding>,
}

impl Default for InputTable {
    fn default() -> Self {
        Self {
            bindings: DEFAULT_BINDINGS.to_vec(),
        }
    }
}

impl InputTable {
    pub fn action(&self, trigger: &Trigger, mode: ShellMode) -> Option<Action> {
        let binding = self.bindings.iter().find(|b| b.trigger == *trigger)?;
        match mode {
            ShellMode::Stacking => binding.stacking,
            ShellMode::Editor => binding.editor,
        }
    }

    /// The trigger of the first row, in table order, whose editor column is
    /// `action`; the stacking column is never read.
    pub fn editor_trigger(&self, action: Action) -> Option<Trigger> {
        self.bindings
            .iter()
            .find(|b| b.editor == Some(action))
            .map(|b| b.trigger)
    }

    /// The settings table, grouped: the rebindable rows (the function search's
    /// only while `search_available`) plus the fixed shortcuts.
    /// A row joins the group of its first stacking action, else of its first
    /// editor action, else OTHER; empty groups are left out.
    pub fn display_groups(&self, search_available: bool) -> Vec<InputGroupView> {
        let rebindable = DISPLAY_ROWS
            .iter()
            .filter(|row| {
                search_available
                    || row
                        .iter()
                        .all(|&i| self.bindings[i].editor != Some(Action::OpenFunctionSearch))
            })
            .map(|row| {
                let first = |select: fn(&Binding) -> Option<Action>| {
                    row.iter().find_map(|&i| select(&self.bindings[i]))
                };
                let group = first(|b| b.stacking)
                    .or_else(|| first(|b| b.editor))
                    .map_or(Group::Other, Group::of);
                let view = InputRowView {
                    input: row
                        .iter()
                        .map(|&i| table_input(&self.bindings[i].trigger))
                        .collect::<Vec<_>>()
                        .join(" / "),
                    stacking: column(&self.bindings, row, |b| b.stacking),
                    editor: column(&self.bindings, row, |b| b.editor),
                };
                (group, view)
            });
        let fixed = FIXED_ROWS.iter().map(|&(group, input, action)| {
            let view = InputRowView {
                input: input.to_string(),
                stacking: action.to_string(),
                editor: action.to_string(),
            };
            (group, view)
        });
        let mut rows: Vec<(Group, InputRowView)> = fixed.chain(rebindable).collect();
        // Stable: rows keep table order inside a group.
        rows.sort_by_key(|(group, _)| *group);
        let mut groups: Vec<InputGroupView> = Vec::new();
        for (group, view) in rows {
            match groups.last_mut() {
                Some(last) if last.heading == group.heading() => last.rows.push(view),
                _ => groups.push(InputGroupView {
                    heading: group.heading(),
                    rows: vec![view],
                }),
            }
        }
        groups
    }
}

/// Every event the input dispatch point can raise -- `Debug, Clone,
/// PartialEq` only, not `Eq`: it carries `f32`.
#[derive(Debug, Clone, PartialEq)]
pub enum ActionEvent {
    Fired { action: Action, steps: f32 },
    Start { action: Action, x: f32, y: f32 },
    Update { action: Action, dx: f32, dy: f32 },
    End { action: Action },
}

impl ActionEvent {
    pub fn action(&self) -> Action {
        match *self {
            ActionEvent::Fired { action, .. }
            | ActionEvent::Start { action, .. }
            | ActionEvent::Update { action, .. }
            | ActionEvent::End { action } => action,
        }
    }
}

/// Whether a pointer-down, pointer-up (or cancel, folded into `Up`) or a
/// bare pointer-move reached the dispatch point.
///
/// `Move` exists because Slint's `pointer-event` callback fires with
/// `PointerEventKind::Move` on *every* mouse movement over a `TouchArea`,
/// before `moved` (`i-slint-core` 1.19.1's `TouchArea` implementation) --
/// including the very first movement of a drag. `AppController::pointer`
/// ignores it entirely: `moved` (`AppController::pointer_moved`) is the real
/// motion source, and folding `Move` into `Up` would end a live drag after
/// zero `ActionUpdate`s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerKind {
    Down,
    Up,
    Move,
}
