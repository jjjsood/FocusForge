// SPDX-License-Identifier: GPL-3.0-only

//! The input table as data: one `Trigger` -> `Action` lookup, shared by
//! stacking and editor mode. No
//! `use slint::` and no `use wgpu::` anywhere in this file --
//! `crates/gui/tests/it/input_map.rs`'s `input_modules_are_slint_free` scans it
//! the same way `controller_api_is_slint_free` scans `controller.rs`.

use std::fmt;
use std::str::FromStr;

use crate::controller::ShellMode;
use crate::texts::{Text, TextKey};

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

/// The platform the key caps are written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Mac,
    Other,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Platform::Mac
        } else {
            Platform::Other
        }
    }
}

/// What stands between the caps of a chord written out as text.
pub(crate) fn chord_separator(platform: Platform) -> &'static str {
    match platform {
        Platform::Mac => "",
        Platform::Other => " + ",
    }
}

/// The caps a trigger is drawn as on this platform.
pub fn key_caps(trigger: &Trigger) -> Vec<String> {
    key_caps_on(trigger, Platform::current())
}

/// The caps a trigger is drawn as: modifiers, then the key upper-cased (a
/// named key as its cap) or `Click`, `Drag` or `Wheel`, with `Middle` or
/// `Right` ahead of a non-left button. Elsewhere the modifiers read `Ctrl`,
/// `Shift`, `Alt`, `Space`; on a Mac `ctrl` is Command and `alt` is Option, so
/// they read `⌥`, `⇧`, `⌘` in the order macOS menus write them, then `Space`.
pub fn key_caps_on(trigger: &Trigger, platform: Platform) -> Vec<String> {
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
    let held = match platform {
        Platform::Other => [
            (mods.ctrl, "Ctrl"),
            (mods.shift, "Shift"),
            (mods.alt, "Alt"),
            (mods.space, "Space"),
        ],
        Platform::Mac => [
            (mods.alt, "\u{2325}"),
            (mods.shift, "\u{21E7}"),
            (mods.ctrl, "\u{2318}"),
            (mods.space, "Space"),
        ],
    };
    held.into_iter()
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

/// Every cap of two or more letters `key_caps_on` draws, whole, with the text
/// that words it.
const CAP_WORDS: [(&str, TextKey); 14] = [
    ("Ctrl", TextKey::CapCtrl),
    ("Shift", TextKey::CapShift),
    ("Alt", TextKey::CapAlt),
    ("Space", TextKey::CapSpace),
    ("Esc", TextKey::CapEsc),
    ("Wheel", TextKey::CapWheel),
    ("Click", TextKey::CapClick),
    ("Drag", TextKey::CapDrag),
    ("Middle Click", TextKey::CapMiddleClick),
    ("Middle Drag", TextKey::CapMiddleDrag),
    ("Right Click", TextKey::CapRightClick),
    ("Right Drag", TextKey::CapRightDrag),
    ("Other Click", TextKey::CapOtherClick),
    ("Other Drag", TextKey::CapOtherDrag),
];

/// The text of one cap; a letter or a glyph is shown as it is.
pub(crate) fn cap_text(cap: &str) -> Text {
    CAP_WORDS
        .iter()
        .find(|(word, _)| *word == cap)
        .map_or_else(|| Text::plain(cap), |&(_, key)| Text::new(key))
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
    pub fn label(self) -> TextKey {
        match self {
            Action::ZoomAtCursor => TextKey::ActionZoomAtCursor,
            Action::StepSourceFrame => TextKey::ActionStepSourceFrame,
            Action::PanHorizontal => TextKey::ActionPanHorizontal,
            Action::Pan => TextKey::ActionPan,
            Action::BrushSize => TextKey::ActionBrushSize,
            Action::BrushSoftness => TextKey::ActionBrushSoftness,
            Action::Undo => TextKey::ActionUndo,
            Action::Redo => TextKey::ActionRedo,
            Action::PickSourceUnderPointer => TextKey::ActionPickSourceUnderPointer,
            Action::Paint => TextKey::ActionPaint,
            Action::BrushModeNormal => TextKey::ActionBrushModeNormal,
            Action::BrushModeLighten => TextKey::ActionBrushModeLighten,
            Action::BrushModeDarken => TextKey::ActionBrushModeDarken,
            Action::BrushModeDetail => TextKey::ActionBrushModeDetail,
            Action::ToggleBrushPreview => TextKey::ActionToggleBrushPreview,
            Action::OpenFunctionSearch => TextKey::ActionOpenFunctionSearch,
            Action::JogBack => TextKey::ActionJogBack,
            Action::JogForward => TextKey::ActionJogForward,
            Action::JogBackFine => TextKey::ActionJogBackFine,
            Action::JogForwardFine => TextKey::ActionJogForwardFine,
            Action::StopMotion => TextKey::ActionStopMotion,
            Action::ToggleOverlay => TextKey::ActionToggleOverlay,
            Action::CycleOverlayMode => TextKey::ActionCycleOverlayMode,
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

impl Binding {
    /// The action this row fires in `mode`.
    pub fn action_in(&self, mode: ShellMode) -> Option<Action> {
        match mode {
            ShellMode::Stacking => self.stacking,
            ShellMode::Editor => self.editor,
        }
    }

    /// Whether this row and `other` both have an action in some mode.
    pub fn shares_a_mode_with(&self, other: &Binding) -> bool {
        (self.stacking.is_some() && other.stacking.is_some())
            || (self.editor.is_some() && other.editor.is_some())
    }
}

/// Whether `key` can be the key of a table row: a printable character or one
/// of the keys written by name. Control characters and unnamed private-use
/// codes (function keys, Home, Delete, …) have no cap.
pub fn key_has_cap_name(key: char) -> bool {
    NAMED_KEYS.iter().any(|(c, ..)| *c == key)
        || !(key.is_control() || ('\u{E000}'..='\u{F8FF}').contains(&key))
}

const M: Modifiers = Modifiers::NONE;

/// Trigger-keyed entries -- the ninth (`Paint`'s drag) is never listed, and
/// the fifteenth (`ctrl+k`) only while the function search is available.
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

/// The blocks of the shortcut list, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    General,
    Stacking,
    Editor,
    Live,
}

impl Area {
    const ALL: [Area; 4] = [Area::General, Area::Stacking, Area::Editor, Area::Live];

    pub fn heading(self) -> TextKey {
        match self {
            Area::General => TextKey::ShortcutAreaGeneral,
            Area::Stacking => TextKey::ShortcutAreaStacking,
            Area::Editor => TextKey::ShortcutAreaEditor,
            Area::Live => TextKey::ShortcutAreaLive,
        }
    }
}

/// One action of the shortcut list with every chord that fires it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutRowView {
    pub label: TextKey,
    /// The key caps of each trigger, in table order.
    pub chords: Vec<Vec<String>>,
    /// The table row behind a row of exactly one trigger; `None` for a
    /// fixed shortcut or a row several triggers share.
    pub binding: Option<usize>,
    /// Whether the window can rebind it: one keyboard trigger.
    pub editable: bool,
}

/// One block of the shortcut list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutAreaView {
    pub area: Area,
    pub heading: TextKey,
    pub rows: Vec<ShortcutRowView>,
}

/// Shortcuts handled outside `InputTable` that no `[input]` table can rebind,
/// the same action in both modes.
pub const FIXED_SHORTCUTS: [(Trigger, TextKey); 5] = [
    (ctrl_key('n'), TextKey::ShortcutNewProject),
    (ctrl_key('o'), TextKey::ShortcutOpenProject),
    (ctrl_key('s'), TextKey::SaveProject),
    (ctrl_key('w'), TextKey::ShortcutCloseProject),
    (
        Trigger::Key {
            key: '\u{1B}',
            mods: M,
        },
        TextKey::ShortcutClosePanel,
    ),
];

const fn ctrl_key(key: char) -> Trigger {
    Trigger::Key {
        key,
        mods: Modifiers { ctrl: true, ..M },
    }
}

fn is_live(action: Action) -> bool {
    matches!(
        action,
        Action::JogBack
            | Action::JogForward
            | Action::JogBackFine
            | Action::JogForwardFine
            | Action::StopMotion
    )
}

/// The (area, action) pairs a row of the table appears under: the same action
/// in both modes is one General entry, otherwise one entry per mode; jog and
/// stop actions always belong to Live.
fn binding_areas(binding: &Binding) -> Vec<(Area, Action)> {
    let live_or = |area: Area, action: Action| if is_live(action) { Area::Live } else { area };
    match (binding.stacking, binding.editor) {
        (Some(s), Some(e)) if s == e => vec![(live_or(Area::General, s), s)],
        (s, e) => [(Area::Stacking, s), (Area::Editor, e)]
            .into_iter()
            .filter_map(|(area, action)| action.map(|a| (live_or(area, a), a)))
            .collect(),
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
    /// The action `trigger` fires in `mode`. Two rows may share a trigger when
    /// they have no mode in common; the one with an action in `mode` answers.
    pub fn action(&self, trigger: &Trigger, mode: ShellMode) -> Option<Action> {
        self.bindings
            .iter()
            .filter(|b| b.trigger == *trigger)
            .find_map(|b| b.action_in(mode))
    }

    /// The trigger of the first row, in table order, whose editor column is
    /// `action`; the stacking column is never read.
    pub fn editor_trigger(&self, action: Action) -> Option<Trigger> {
        self.bindings
            .iter()
            .find(|b| b.editor == Some(action))
            .map(|b| b.trigger)
    }

    /// The trigger of the first row, in table order, that fires `action` in
    /// either mode.
    pub fn trigger(&self, action: Action) -> Option<Trigger> {
        self.bindings
            .iter()
            .find(|b| b.stacking == Some(action) || b.editor == Some(action))
            .map(|b| b.trigger)
    }

    /// The shortcut list, one block per non-empty [`Area`]: the fixed
    /// shortcuts (General, first), then the table rows in table order, one row
    /// per (area, action). The paint drag is never listed, the function
    /// search's row only while `search_available`.
    pub fn shortcut_areas(
        &self,
        search_available: bool,
        platform: Platform,
    ) -> Vec<ShortcutAreaView> {
        let mut found: Vec<(Area, Action, Vec<usize>)> = Vec::new();
        for (i, binding) in self.bindings.iter().enumerate() {
            for (area, action) in binding_areas(binding) {
                let listed = action != Action::Paint
                    && (search_available || action != Action::OpenFunctionSearch);
                if !listed {
                    continue;
                }
                match found
                    .iter_mut()
                    .find(|(a, act, _)| *a == area && *act == action)
                {
                    Some((.., indices)) => indices.push(i),
                    None => found.push((area, action, vec![i])),
                }
            }
        }
        let fixed = FIXED_SHORTCUTS.iter().map(|(trigger, label)| {
            let row = ShortcutRowView {
                label: *label,
                chords: vec![key_caps_on(trigger, platform)],
                binding: None,
                editable: false,
            };
            (Area::General, row)
        });
        let table = found.into_iter().map(|(area, action, indices)| {
            let binding = (indices.len() == 1).then(|| indices[0]);
            let row = ShortcutRowView {
                label: action.label(),
                chords: indices
                    .iter()
                    .map(|&i| key_caps_on(&self.bindings[i].trigger, platform))
                    .collect(),
                binding,
                editable: binding
                    .is_some_and(|i| matches!(self.bindings[i].trigger, Trigger::Key { .. })),
            };
            (area, row)
        });
        let rows: Vec<(Area, ShortcutRowView)> = fixed.chain(table).collect();
        Area::ALL
            .into_iter()
            .filter_map(|area| {
                let rows: Vec<ShortcutRowView> = rows
                    .iter()
                    .filter(|(a, _)| *a == area)
                    .map(|(_, row)| row.clone())
                    .collect();
                (!rows.is_empty()).then(|| ShortcutAreaView {
                    area,
                    heading: area.heading(),
                    rows,
                })
            })
            .collect()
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

/// One event of a trackpad gesture over one window: a pinch, or a two-finger
/// swipe as a pinch of scale 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pinch {
    /// The window system's id of the window the gesture is over.
    pub window: u64,
    /// `Down` starts the gesture, `Move` updates it, `Up` ends or cancels it.
    pub kind: PointerKind,
    /// The cumulative factor since the gesture started.
    pub scale: f32,
    /// The pointer's position in the window, in physical pixels.
    pub x: f32,
    pub y: f32,
    /// How far the fingers' centre moved since the pinch delivered before this
    /// one, in logical pixels.
    pub dx: f32,
    pub dy: f32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texts::render;

    // tier: synthetic; layer: GUI controller
    #[test]
    fn a_chord_joins_its_caps_as_the_platform_writes_them() {
        assert_eq!(chord_separator(Platform::Other), " + ");
        assert_eq!(chord_separator(Platform::Mac), "");
        let joined = |trigger: &str, platform| {
            let trigger = trigger.parse().expect("a trigger spelling");
            key_caps_on(&trigger, platform).join(chord_separator(platform))
        };
        assert_eq!(joined("ctrl+shift+k", Platform::Other), "Ctrl + Shift + K");
        assert_eq!(joined("ctrl+shift+k", Platform::Mac), "\u{21E7}\u{2318}K");
        for platform in [Platform::Other, Platform::Mac] {
            assert_eq!(joined("f8", platform), "F8");
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn every_cap_is_a_listed_word_or_at_most_one_letter() {
        crate::window_language::init_test_window();
        let app = crate::AppWindow::new().expect("the testing backend creates a window");
        let keys: Vec<char> = NAMED_KEYS
            .map(|(key, ..)| key)
            .into_iter()
            .chain(['q', '7'])
            .collect();
        let buttons = [Button::Left, Button::Middle, Button::Right, Button::Other];
        let mut seen = std::collections::HashSet::new();
        for bits in 0..16_u8 {
            let mods = Modifiers {
                ctrl: bits & 1 != 0,
                shift: bits & 2 != 0,
                alt: bits & 4 != 0,
                space: bits & 8 != 0,
            };
            let triggers = [Trigger::Wheel(mods)]
                .into_iter()
                .chain(buttons.into_iter().flat_map(|button| {
                    [
                        Trigger::Drag { button, mods },
                        Trigger::Click { button, mods },
                    ]
                }))
                .chain(keys.iter().map(|&key| Trigger::Key { key, mods }));
            for trigger in triggers {
                for platform in [Platform::Other, Platform::Mac] {
                    for cap in key_caps_on(&trigger, platform) {
                        let text = cap_text(&cap);
                        if cap.chars().filter(|c| c.is_alphabetic()).count() > 1 {
                            assert_ne!(text.key, TextKey::Plain, "{cap:?} of {trigger}");
                        }
                        assert_eq!(render(&app, &text), cap, "{trigger} on {platform:?}");
                        seen.insert(cap);
                    }
                }
            }
        }
        for (cap, _) in CAP_WORDS {
            assert!(seen.contains(cap), "{cap:?} is never drawn");
        }
        for plain in ["Q", "\u{2318}"] {
            assert_eq!(cap_text(plain), Text::plain(plain));
        }
    }
}
