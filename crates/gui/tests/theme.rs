// SPDX-License-Identifier: GPL-3.0-only

//! The design language as code, read back through the generated Rust API.
//! Every value here is pinned so the `.slint` theme and this file cannot
//! drift apart.
//!
//! No display server and no GPU: `i_slint_backend_testing::init_no_event_loop()`
//! simulates a windowing system without one and renders no pixels. The
//! backend is per-thread and a second `init` on the same thread is an error,
//! so every test reaches the probe through [`probe`], which installs the
//! backend with the shared per-thread guard.

mod common;

use std::collections::HashSet;
use std::fs;

use focusforge_gui::{Theme, ThemeProbe};
use slint::{Color, Global};

/// A headless `ThemeProbe` instance; the shared per-thread backend guard
/// makes a repeat call on the same thread safe.
fn probe() -> ThemeProbe {
    common::init_window_backend();
    ThemeProbe::new().unwrap()
}

fn hex_to_rgb(v: u32) -> (u8, u8, u8) {
    (
        ((v >> 16) & 0xFF) as u8,
        ((v >> 8) & 0xFF) as u8,
        (v & 0xFF) as u8,
    )
}

fn assert_color(actual: Color, expected_hex: u32, name: &str) {
    let expected = hex_to_rgb(expected_hex);
    let got = (actual.red(), actual.green(), actual.blue());
    assert_eq!(
        got, expected,
        "token `{name}` = {got:02x?}, expected {expected_hex:#08x}"
    );
}

#[test]
fn tokens_match_the_recorded_values() {
    let probe = probe();
    let theme = Theme::get(&probe);

    // The 20 semantic colours.
    assert_color(theme.get_surface_canvas(), 0x080808, "surface.canvas");
    assert_color(theme.get_surface_base(), 0x121212, "surface.base");
    assert_color(theme.get_surface_raised(), 0x1A1A1A, "surface.raised");
    assert_color(theme.get_surface_overlay(), 0x242424, "surface.overlay");
    assert_color(theme.get_surface_hover(), 0x242424, "surface.hover");
    assert_color(theme.get_surface_disabled(), 0x3A3A3A, "surface.disabled");
    assert_color(theme.get_border_default(), 0x2E2E2E, "border.default");
    assert_color(theme.get_border_strong(), 0x3A3A3A, "border.strong");
    assert_color(theme.get_text_primary(), 0xF2F2F2, "text.primary");
    assert_color(theme.get_text_secondary(), 0xC8C8C8, "text.secondary");
    assert_color(theme.get_text_muted(), 0x9A9A9A, "text.muted");
    assert_color(theme.get_text_disabled(), 0x5A5A5A, "text.disabled");
    assert_color(theme.get_text_on_accent(), 0x080808, "text.onAccent");
    assert_color(theme.get_accent_default(), 0xE8763A, "accent.default");
    assert_color(theme.get_accent_hover(), 0xF08A55, "accent.hover");
    assert_color(theme.get_accent_pressed(), 0xC85F28, "accent.pressed");
    assert_color(theme.get_accent_subtle(), 0x2A1810, "accent.subtle");
    assert_color(theme.get_status_failure(), 0xD9544D, "status.failure");
    assert_color(theme.get_status_warning(), 0xD9A441, "status.warning");
    assert_color(theme.get_status_success(), 0x5AA469, "status.success");

    // Type roles -- size / weight / line-height / letter-spacing / case.
    let section = theme.get_text_section();
    assert_eq!(section.size, 10.0, "text.section size");
    assert_eq!(section.weight, 600, "text.section weight");
    assert_eq!(section.line_height, 1.2, "text.section line-height");
    assert_eq!(section.letter_spacing, 0.6, "text.section letter-spacing");
    assert!(section.uppercase, "text.section uppercase");

    let body = theme.get_text_body();
    assert_eq!(body.size, 12.0, "text.body size");
    assert_eq!(body.weight, 400, "text.body weight");
    assert_eq!(body.line_height, 1.45, "text.body line-height");
    assert_eq!(body.letter_spacing, 0.0, "text.body letter-spacing");
    assert!(!body.uppercase, "text.body uppercase");

    let value = theme.get_text_value();
    assert_eq!(value.size, 12.0, "text.value size");
    assert_eq!(value.weight, 500, "text.value weight");
    assert_eq!(value.line_height, 1.45, "text.value line-height");
    assert_eq!(value.letter_spacing, 0.0, "text.value letter-spacing");
    assert!(!value.uppercase, "text.value uppercase");

    let emphasis = theme.get_text_emphasis();
    assert_eq!(emphasis.size, 13.0, "text.emphasis size");
    assert_eq!(emphasis.weight, 400, "text.emphasis weight");
    assert_eq!(emphasis.line_height, 1.4, "text.emphasis line-height");
    assert_eq!(emphasis.letter_spacing, 0.0, "text.emphasis letter-spacing");
    assert!(!emphasis.uppercase, "text.emphasis uppercase");

    let title = theme.get_text_title();
    assert_eq!(title.size, 15.0, "text.title size");
    assert_eq!(title.weight, 600, "text.title weight");
    assert_eq!(title.line_height, 1.3, "text.title line-height");
    assert_eq!(title.letter_spacing, 0.0, "text.title letter-spacing");
    assert!(!title.uppercase, "text.title uppercase");

    let display = theme.get_text_display();
    assert_eq!(display.size, 20.0, "text.display size");
    assert_eq!(display.weight, 600, "text.display weight");
    assert_eq!(display.line_height, 1.25, "text.display line-height");
    assert_eq!(display.letter_spacing, 0.0, "text.display letter-spacing");
    assert!(!display.uppercase, "text.display uppercase");

    // Spacing -- named by step, not by sequential index.
    assert_eq!(theme.get_space_1(), 4.0, "space-1");
    assert_eq!(theme.get_space_2(), 8.0, "space-2");
    assert_eq!(theme.get_space_3(), 12.0, "space-3");
    assert_eq!(theme.get_space_4(), 16.0, "space-4");
    assert_eq!(theme.get_space_6(), 24.0, "space-6");
    assert_eq!(theme.get_space_8(), 32.0, "space-8");
    assert_eq!(theme.get_space_12(), 48.0, "space-12");

    // Radii.
    assert_eq!(theme.get_radius_xs(), 2.0, "radius-xs");
    assert_eq!(theme.get_radius_sm(), 3.0, "radius-sm");
    assert_eq!(theme.get_radius_md(), 5.0, "radius-md");
    assert_eq!(theme.get_radius_lg(), 8.0, "radius-lg");
    assert_eq!(theme.get_radius_full(), 999.0, "radius-full");

    // Icon size ladder -- 20 / 16 / 14.
    assert_eq!(theme.get_icon_lg(), 20.0, "icon-lg");
    assert_eq!(theme.get_icon_md(), 16.0, "icon-md");
    assert_eq!(theme.get_icon_sm(), 14.0, "icon-sm");
}

#[test]
fn accent_is_the_only_brand_hue() {
    let probe = probe();
    let theme = Theme::get(&probe);

    let non_neutrals: [(&str, Color); 7] = [
        ("accent.default", theme.get_accent_default()),
        ("accent.hover", theme.get_accent_hover()),
        ("accent.pressed", theme.get_accent_pressed()),
        ("accent.subtle", theme.get_accent_subtle()),
        ("status.failure", theme.get_status_failure()),
        ("status.warning", theme.get_status_warning()),
        ("status.success", theme.get_status_success()),
    ];
    let non_neutral_names: Vec<&str> = non_neutrals.iter().map(|(n, _)| *n).collect();

    let all: [(&str, Color); 20] = [
        ("surface.canvas", theme.get_surface_canvas()),
        ("surface.base", theme.get_surface_base()),
        ("surface.raised", theme.get_surface_raised()),
        ("surface.overlay", theme.get_surface_overlay()),
        ("surface.hover", theme.get_surface_hover()),
        ("surface.disabled", theme.get_surface_disabled()),
        ("border.default", theme.get_border_default()),
        ("border.strong", theme.get_border_strong()),
        ("text.primary", theme.get_text_primary()),
        ("text.secondary", theme.get_text_secondary()),
        ("text.muted", theme.get_text_muted()),
        ("text.disabled", theme.get_text_disabled()),
        ("text.onAccent", theme.get_text_on_accent()),
        ("accent.default", theme.get_accent_default()),
        ("accent.hover", theme.get_accent_hover()),
        ("accent.pressed", theme.get_accent_pressed()),
        ("accent.subtle", theme.get_accent_subtle()),
        ("status.failure", theme.get_status_failure()),
        ("status.warning", theme.get_status_warning()),
        ("status.success", theme.get_status_success()),
    ];

    for (name, color) in all {
        let zero_chroma = color.red() == color.green() && color.green() == color.blue();
        let is_named_non_neutral = non_neutral_names.contains(&name);
        assert!(
            zero_chroma || is_named_non_neutral,
            "token `{name}` = {:02x}{:02x}{:02x} is a brand hue outside the recorded seven",
            color.red(),
            color.green(),
            color.blue()
        );
    }

    // The accent itself is exactly #E8763A -- matching assets/logo.svg.
    assert_color(theme.get_accent_default(), 0xE8763A, "accent.default");
}

/// Extracts the `export global Theme { ... }` block from `ui/theme.slint`,
/// up to (not including) `ThemeProbe`'s declaration.
fn theme_block(contents: &str) -> &str {
    let start = contents
        .find("export global Theme {")
        .expect("theme.slint must declare `export global Theme`");
    let end = contents
        .find("export component ThemeProbe")
        .expect("theme.slint must declare `ThemeProbe`");
    &contents[start..end]
}

#[test]
fn semantic_values_reference_primitives() {
    let path = common::ui_dir().join("theme.slint");
    let contents = fs::read_to_string(&path).unwrap();

    assert!(
        !contents.contains("export global Primitives"),
        "Primitives must not be exported: specimen-ramp \
         values are unreachable from anywhere else by construction"
    );
    assert!(
        contents.contains("global Primitives {"),
        "Primitives global not found in {}",
        path.display()
    );

    let block = theme_block(&contents);
    for (i, line) in block.lines().enumerate() {
        if line.contains("<color>") {
            assert!(
                !line.contains('#'),
                "theme.slint:{}: semantic colour repeats a hex literal instead \
                 of referencing a primitive: {line}",
                i + 1
            );
            assert!(
                line.contains("Primitives."),
                "theme.slint:{}: semantic colour does not reference Primitives: {line}",
                i + 1
            );
        }
    }
}

/// True when `line` contains a colour literal: a `#` followed by 3, 4, 6 or
/// 8 hex digits, or an `rgb(` / `rgba(` / `hsv(` call.
fn line_has_color_literal(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_hexdigit() {
                j += 1;
            }
            let len = j - (i + 1);
            if matches!(len, 3 | 4 | 6 | 8) {
                return true;
            }
        }
        i += 1;
    }
    line.contains("rgb(") || line.contains("rgba(") || line.contains("hsv(")
}

/// Lines (1-indexed) in `contents` that carry a colour literal.
fn color_literal_lines(contents: &str) -> Vec<usize> {
    contents
        .lines()
        .enumerate()
        .filter(|(_, line)| line_has_color_literal(line))
        .map(|(i, _)| i + 1)
        .collect()
}

#[test]
fn no_colour_literal_outside_the_theme() {
    let files = common::find_slint_files(&common::ui_dir());

    let mut violations = Vec::new();
    for path in files {
        if path.file_name().and_then(|n| n.to_str()) == Some("theme.slint") {
            continue;
        }
        let contents = fs::read_to_string(&path).unwrap();
        for line in color_literal_lines(&contents) {
            violations.push(format!("{}:{line}", path.display()));
        }
    }

    assert!(
        violations.is_empty(),
        "colour literal(s) found outside theme.slint: {violations:?}"
    );
}

#[test]
fn the_colour_scanner_catches_a_literal() {
    // `no_colour_literal_outside_the_theme` passing proves nothing on its
    // own: a walk that silently finds zero violations looks identical
    // whether the scanner works or is vacuously never matching anything.
    // This test proves the scanner itself catches a real literal, so the
    // other test's green means "scanned and clean", not "scanned nothing".
    let sample = "component Foo inherits Rectangle {\n    background: #ff0000;\n}\n";
    assert_eq!(
        color_literal_lines(sample),
        vec![2],
        "scanner failed to catch an inline colour literal"
    );
}

/// A rounded clip or a group opacity that [`layer_hits`] found: the line of
/// the binding, its trimmed text, and which of the two it is.
struct LayerHit {
    line: usize,
    text: String,
    pattern: &'static str,
}

/// `source` with comments and string contents replaced by spaces, so braces
/// and colons inside them are not code. Offsets and line breaks stay.
fn blank_comments_and_strings(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = bytes.to_vec();
    let blank = |out: &mut Vec<u8>, at: usize| {
        if out[at] != b'\n' {
            out[at] = b' ';
        }
    };
    let mut i = 0;
    while i < bytes.len() {
        match (bytes[i], bytes.get(i + 1)) {
            (b'/', Some(b'/')) => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    blank(&mut out, i);
                    i += 1;
                }
            }
            (b'/', Some(b'*')) => {
                while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                    blank(&mut out, i);
                    i += 1;
                }
                for _ in 0..2 {
                    if i < bytes.len() {
                        blank(&mut out, i);
                        i += 1;
                    }
                }
            }
            (b'"', _) => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        blank(&mut out, i);
                        i += 1;
                    }
                    blank(&mut out, i);
                    i += 1;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    String::from_utf8(out).expect("blanking ASCII bytes keeps UTF-8 valid")
}

/// Names after `component ` in `source`, every component the tree defines.
fn defined_components(source: &str) -> impl Iterator<Item = String> + '_ {
    source.split("component ").skip(1).map(|rest| {
        rest.chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect()
    })
}

/// The element type a `{` opens, or `None` for a code, struct or state block.
/// An element opens on `[id :=] Type`, `if cond : Type`, `for x in m : Type`
/// or as the base of a `component X inherits Type` root.
fn element_type(header: &str) -> Option<&str> {
    let header = header.trim();
    let header = header.strip_prefix("export ").unwrap_or(header);
    let kind = if let Some(rest) = header.strip_prefix("component ") {
        rest.split_once(" inherits ")?.1
    } else if header.starts_with("if ") || header.starts_with("for ") {
        header.rsplit_once(':')?.1.trim_start_matches('=')
    } else {
        header.rsplit_once(":=").map_or(header, |(_, kind)| kind)
    }
    .trim();
    (kind.starts_with(char::is_uppercase)
        && kind
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.'))
    .then_some(kind)
}

/// One element's bindings while its body is scanned.
struct ScannedElement {
    kind: String,
    has_child: bool,
    rounded: bool,
    clip: Option<(usize, String)>,
    opacity: Option<(usize, String)>,
}

/// Every `clip: true` on an element with a non-zero `border-radius`, and
/// every `opacity` other than 1 on an element with a rendered child or on an
/// instance of one of `components`, whose own children this scan cannot see.
fn layer_hits(source: &str, components: &HashSet<String>) -> Vec<LayerHit> {
    let code = blank_comments_and_strings(source);
    let lines: Vec<&str> = source.lines().collect();
    let line_of = |at: usize| code[..at].matches('\n').count();
    // `None` is a block that is not an element.
    let mut stack: Vec<Option<ScannedElement>> = Vec::new();
    let mut hits = Vec::new();
    let mut start = 0;
    for (at, c) in code.char_indices() {
        if !matches!(c, '{' | '}' | ';') {
            continue;
        }
        let segment = &code[start..at];
        if segment.contains("@children")
            && let Some(Some(element)) = stack.last_mut()
        {
            element.has_child = true;
        }
        match c {
            '{' => {
                let header = segment.replace("@children", "");
                let element = element_type(&header).map(|kind| ScannedElement {
                    kind: kind.to_string(),
                    has_child: false,
                    rounded: false,
                    clip: None,
                    opacity: None,
                });
                // A `Timer` draws nothing and is not a rendered child.
                if element.as_ref().is_some_and(|e| e.kind != "Timer")
                    && let Some(Some(parent)) = stack.last_mut()
                {
                    parent.has_child = true;
                }
                stack.push(element);
            }
            ';' => {
                if let Some(Some(element)) = stack.last_mut()
                    && let Some((name, value)) = segment.split_once(':')
                {
                    let value = value.trim();
                    let first = start + segment.len() - segment.trim_start().len();
                    let binding = (line_of(first) + 1, lines[line_of(first)].trim().to_string());
                    match name.trim() {
                        "clip" if value == "true" => element.clip = Some(binding),
                        "border-radius" => element.rounded = !matches!(value, "0" | "0px"),
                        "opacity" if !matches!(value, "1" | "1.0") => {
                            element.opacity = Some(binding)
                        }
                        _ => {}
                    }
                }
            }
            _ => {
                if let Some(Some(element)) = stack.pop() {
                    if let Some((line, text)) = element.clip
                        && element.rounded
                    {
                        hits.push(LayerHit {
                            line,
                            text,
                            pattern: "rounded clip",
                        });
                    }
                    if let Some((line, text)) = element.opacity
                        && (element.has_child || components.contains(&element.kind))
                    {
                        hits.push(LayerHit {
                            line,
                            text,
                            pattern: "group opacity",
                        });
                    }
                }
            }
        }
        start = at + 1;
    }
    hits
}

/// Every `opacity` binding whose expression names `disabled`, `enabled` or
/// `locked`, as the line it starts on and the binding up to its `;`.
fn disabled_opacity_hits(source: &str) -> Vec<(usize, String)> {
    let code = blank_comments_and_strings(source);
    let in_name = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    code.match_indices("opacity")
        .filter_map(|(at, name)| {
            if code[..at].ends_with(in_name) {
                return None;
            }
            let value = code[at + name.len()..].trim_start().strip_prefix(':')?;
            let (value, _) = value.split_once(';')?;
            value
                .split(|c| !in_name(c))
                .any(|word| matches!(word, "disabled" | "enabled" | "locked"))
                .then(|| {
                    let end = code[at..].find(';').expect("the value ends at a `;`");
                    let text: Vec<_> = source[at..=at + end].split_whitespace().collect();
                    (code[..at].matches('\n').count() + 1, text.join(" "))
                })
        })
        .collect()
}

#[test]
fn no_disabled_opacity_in_the_primitives() {
    let ui = common::ui_dir();
    let mut found = Vec::new();
    for dir in ["components", "shell"] {
        for path in common::find_slint_files(&ui.join(dir)) {
            let source = fs::read_to_string(&path).unwrap();
            for (line, text) in disabled_opacity_hits(&source) {
                found.push(format!("{}:{line}: {text}", path.display()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "disabled state(s) drawn through opacity: {found:#?}"
    );
}

#[test]
fn the_disabled_opacity_scanner_catches_a_disabled_binding() {
    let hit = |line: usize, text: &str| vec![(line, text.to_string())];
    assert_eq!(
        disabled_opacity_hits("Rectangle {\n    opacity: root.disabled ? 0.5 : 1.0;\n}"),
        hit(2, "opacity: root.disabled ? 0.5 : 1.0;"),
    );
    for binding in [
        "opacity: root.enabled ? 1.0 : 0.5;",
        "opacity: root.locked ? 0.5 : 1.0;",
        "opacity: enabled ? 1.0 : 0.5;",
        "opacity: parent.disabled ? 0.5 : 1.0;",
    ] {
        assert_eq!(
            disabled_opacity_hits(&format!("Text {{\n    {binding}\n}}")),
            hit(2, binding),
        );
    }
    assert_eq!(
        disabled_opacity_hits(
            "Text {\n    opacity: root.busy\n        || root.locked ? 0.5 : 1.0;\n}"
        ),
        hit(2, "opacity: root.busy || root.locked ? 0.5 : 1.0;"),
        "a binding split over two lines"
    );
    for near_miss in [
        "opacity: root.dimmed ? 0.5 : 1.0;",
        "opacity: root.search-enabled ? 1 : 0;",
        "// opacity: root.disabled ? 0.5 : 1.0;",
        "/* opacity: root.disabled ? 0.5 : 1.0; */",
        "opacity: 0.5; color: root.disabled ? red : blue;",
    ] {
        assert_eq!(
            disabled_opacity_hits(&format!("Text {{\n    {near_miss}\n}}")),
            [],
            "`{near_miss}` draws no disabled state through opacity"
        );
    }
}

const FADE: &str = "transient fade; the element is at full opacity once settled";
const SMALL_CONTROL: &str = "small control; layer measured without gain in an A/B (2026-11-18)";
const SMALL_CLIP: &str = "small rounded clip; layer measured without gain in an A/B (2026-11-18)";
const TEXT_ONLY: &str =
    "a text without children draws no layer; the scan counts every component instance";

/// Layer patterns that stay, as (file name, trimmed binding line, reason).
///
/// No entry may name `ff_pane.slint` or an element that holds a canvas pane.
/// A layer over a pane caches what the pane drew, so an in-place rewrite of
/// its texture (the overlay toggle, a live stroke, a full-quality re-read)
/// stays hidden until the next zoom, pan or new texture.
const ALLOWED_LAYERS: &[(&str, &str, &str)] = &[
    (
        "ff_appear.slint",
        "opacity: root.started && root.shown ? 1 : 0;",
        FADE,
    ),
    (
        "loading.slint",
        "opacity: (root.load-active && gate.shown) ? 1.0 : 0.0;",
        "transient fade; `visible` drops the faded panel from the render tree",
    ),
    (
        "ff_stage_view.slint",
        "opacity: root.mosaic-fading ? 0 : 1;",
        "landing fade; the view leaves the tree after the composite is drawn",
    ),
    (
        "ff_stage_inset.slint",
        "opacity: root.fading ? 0 : 1;",
        "landing fade; the inset leaves the tree after the composite is drawn",
    ),
    (
        "ff_error_row.slint",
        "opacity: 0;",
        "transient fade-in; the row sets opacity 1 on init",
    ),
    (
        "ff_image_row.slint",
        "opacity: root.floating ? 0.75 : 1.0;",
        "transient; a row is translucent only while it is dragged",
    ),
    (
        "ff_modal_panel.slint",
        "opacity: root.close-dimmed ? 0.5 : 1.0;",
        SMALL_CONTROL,
    ),
    (
        "ff_dialog_footer.slint",
        "opacity: root.dimmed ? 0.5 : 1.0;",
        SMALL_CONTROL,
    ),
    (
        "ff_overlap_segment.slint",
        "opacity: root.presence;",
        SMALL_CONTROL,
    ),
    ("ff_progress_bar.slint", "clip: true;", SMALL_CLIP),
    ("ff_segmented.slint", "clip: true;", SMALL_CLIP),
    ("ff_overlap_segment.slint", "clip: true;", SMALL_CLIP),
    ("ff_manifest_list.slint", "clip: true;", SMALL_CLIP),
    ("ff_text_field.slint", "clip: true;", SMALL_CLIP),
    ("ff_project_card.slint", "clip: true;", SMALL_CLIP),
    (
        "ff_press_ripple.slint",
        "clip: true;",
        "transient; the clip is drawn only while a press ripple runs",
    ),
    (
        "diagnostics_panel.slint",
        "opacity: Shell.diagnostics-include-minidumps ? 1.0 : 0.0;",
        TEXT_ONLY,
    ),
    (
        "diagnostics_panel.slint",
        "opacity: root.is-writing ? 0.0 : 1.0;",
        TEXT_ONLY,
    ),
    (
        "diagnostics_panel.slint",
        "opacity: root.is-writing ? 1.0 : 0.0;",
        "a progress bar shown only while the diagnostics dialog writes; the dialog is no settled shell state",
    ),
];

/// A rounded clip or a group opacity makes the renderer draw the element's
/// children into an offscreen layer. No such element is on screen in a
/// settled state unless listed in [`ALLOWED_LAYERS`] with its reason, and a
/// listed entry that matches nothing fails.
#[test]
fn no_offscreen_layer_pattern_in_the_shell() {
    let sources: Vec<(String, String)> = common::find_slint_files(&common::ui_dir())
        .into_iter()
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, fs::read_to_string(&path).unwrap())
        })
        .collect();
    let components: HashSet<String> = sources
        .iter()
        .flat_map(|(_, source)| defined_components(source))
        .collect();

    let mut used = vec![false; ALLOWED_LAYERS.len()];
    let mut unlisted = Vec::new();
    for (name, source) in &sources {
        for hit in layer_hits(source, &components) {
            match ALLOWED_LAYERS
                .iter()
                .position(|(file, text, _)| file == name && *text == hit.text)
            {
                Some(entry) => used[entry] = true,
                None => unlisted.push(format!(
                    "{name}:{}: {}: {}",
                    hit.line, hit.pattern, hit.text
                )),
            }
        }
    }
    let stale: Vec<_> = ALLOWED_LAYERS
        .iter()
        .zip(&used)
        .filter(|(_, used)| !**used)
        .map(|((file, text, _), _)| format!("{file}: {text}"))
        .collect();

    assert!(
        unlisted.is_empty(),
        "offscreen-layer pattern(s) outside the allow list: {unlisted:#?}"
    );
    assert!(
        stale.is_empty(),
        "allow-list entr(ies) matching nothing: {stale:#?}"
    );
}

#[test]
fn the_layer_scanner_catches_a_rounded_clip_and_a_group_opacity() {
    let components = HashSet::from(["Card".to_string()]);
    let found = |source: &str| -> Vec<String> {
        layer_hits(source, &components)
            .into_iter()
            .map(|hit| hit.text)
            .collect()
    };

    // A rounded clip, in either property order.
    assert_eq!(
        found("component A inherits Rectangle {\n border-radius: 4px;\n clip: true;\n Text {}\n}"),
        ["clip: true;"],
        "a rounded clip is a layer"
    );
    assert_eq!(
        found("component A inherits Rectangle {\n clip: true;\n border-radius: 4px;\n}"),
        ["clip: true;"],
        "the order of the two properties does not matter"
    );
    // A square clip is a scissor.
    for radius in ["border-radius: 0px;", "border-radius: 0;", ""] {
        assert!(
            found(&format!(
                "component A inherits Rectangle {{\n {radius}\n clip: true;\n}}"
            ))
            .is_empty(),
            "a clip with `{radius}` is no layer"
        );
    }

    // A group opacity: any value but 1 on an element with a child.
    for child in [
        "Text {}",
        "@children",
        "if x : Text {}",
        "for i in m : Text {}",
    ] {
        assert_eq!(
            found(&format!(
                "component A inherits Rectangle {{\n opacity: 0.5;\n {child}\n}}"
            )),
            ["opacity: 0.5;"],
            "opacity on an element with child `{child}` is a layer"
        );
    }
    assert!(
        found("component A inherits Text {\n opacity: 0.5;\n}").is_empty(),
        "a childless Text draws without a layer"
    );
    assert!(
        found("component A inherits Rectangle {\n opacity: 0.5;\n Timer {}\n}").is_empty(),
        "a Timer is no rendered child"
    );
    for one in ["1", "1.0"] {
        assert!(
            found(&format!(
                "component A inherits Rectangle {{\n opacity: {one};\n Text {{}}\n}}"
            ))
            .is_empty(),
            "opacity {one} is no layer"
        );
    }
    // An instance of a component hides its own children from the scan.
    assert_eq!(
        found("component A inherits Rectangle {\n Card {\n opacity: 0.5;\n }\n}"),
        ["opacity: 0.5;"],
        "opacity on a component instance counts as a group opacity"
    );
    assert!(
        found("component A inherits Rectangle {\n Card {\n opacity: 1.0;\n }\n}").is_empty(),
        "opacity 1.0 on a component instance is no layer"
    );

    // Comments and string contents are not code.
    assert!(
        found(
            "component A inherits Rectangle {\n // opacity: 0.5;\n Text { text: \"}{ opacity: 0.5;\"; }\n}"
        )
        .is_empty(),
        "a comment or a string holds no binding"
    );
}

/// `EnumVariant.label` is the translatable string a GUI combo box shows,
/// so no type role may fix a control's width to an English string's
/// measured size.
#[test]
fn no_type_role_fixes_a_width() {
    let path = common::ui_dir().join("theme.slint");
    let contents = fs::read_to_string(&path).unwrap();
    assert!(
        !contents.contains("width"),
        "{} declares something width-ish; EnumVariant.label \
         must be free to translate to any length",
        path.display()
    );
}

#[test]
fn inter_is_the_font_family_and_ships_beside_the_theme() {
    let probe = probe();
    let theme = Theme::get(&probe);
    assert_eq!(theme.get_font_family().as_str(), "Inter");

    let fonts = common::fonts_dir();
    for name in [
        "Inter-Regular.ttf",
        "Inter-Medium.ttf",
        "Inter-SemiBold.ttf",
        "OFL.txt",
    ] {
        assert!(
            fonts.join(name).is_file(),
            "{} missing under {}",
            name,
            fonts.display()
        );
    }
}

/// Names after `export component` in `code`.
fn exported_components(code: &str) -> Vec<String> {
    code.split("export component ")
        .skip(1)
        .map(|rest| {
            rest.chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect()
        })
        .collect()
}

/// Every exported component under `ui/components/` is imported by the
/// component sheet and instantiated there; a component the sheet does not
/// draw fails here.
#[test]
fn every_component_is_on_the_component_sheet() {
    let ui = common::ui_dir();
    let sheet =
        common::strip_line_comments(&fs::read_to_string(ui.join("theme_sheet.slint")).unwrap());
    let imports: Vec<&str> = sheet
        .split("import ")
        .skip(1)
        .map(|statement| statement.split(';').next().unwrap())
        .collect();

    let mut checked = 0;
    let mut missing = Vec::new();
    for path in common::find_slint_files(&ui.join("components")) {
        let code = common::strip_line_comments(&fs::read_to_string(&path).unwrap());
        let file = path.file_name().unwrap().to_str().unwrap();
        for name in exported_components(&code) {
            checked += 1;
            let imported = imports.iter().any(|statement| {
                statement.contains(&format!("components/{file}"))
                    && statement
                        .split(['{', '}', ','])
                        .any(|imported| imported.trim() == name)
            });
            let drawn =
                sheet.contains(&format!(" {name} {{")) || sheet.contains(&format!("\n{name} {{"));
            if !imported || !drawn {
                missing.push(format!(
                    "{file}: {name} (imported {imported}, drawn {drawn})"
                ));
            }
        }
    }
    assert!(checked >= 40, "the scan found only {checked} components");
    assert!(
        missing.is_empty(),
        "not on the component sheet: {missing:?}"
    );
}

/// `(motion-fast, motion-slow, flash-hold)` in milliseconds.
fn motion_tokens(theme: &Theme<'_>) -> (i64, i64, i64) {
    (
        theme.get_motion_fast(),
        theme.get_motion_slow(),
        theme.get_flash_hold(),
    )
}

/// The Analytics entry motion in milliseconds: wait, zoom, zoom stagger, zoom
/// span, fill, fill stagger, fill span, then the loading band's fade and
/// stagger.
fn entry_tokens(theme: &Theme<'_>) -> [i64; 9] {
    [
        theme.get_entry_wait(),
        theme.get_entry_zoom(),
        theme.get_entry_zoom_stagger(),
        theme.get_entry_zoom_span(),
        theme.get_entry_fill(),
        theme.get_entry_fill_stagger(),
        theme.get_entry_fill_span(),
        theme.get_sweep_fade(),
        theme.get_sweep_stagger(),
    ]
}

#[test]
fn motion_tokens_are_zero_with_reduced_motion() {
    let probe = probe();
    let theme = Theme::get(&probe);
    assert!(!theme.get_reduce_motion());
    assert_eq!(motion_tokens(&theme), (150, 400, 150));
    assert_eq!(
        entry_tokens(&theme),
        [150, 180, 40, 600, 350, 30, 500, 150, 15]
    );

    theme.set_reduce_motion(true);
    assert_eq!(
        motion_tokens(&theme),
        (0, 0, 150),
        "reduced motion zeroes the fades and keeps the flash hold"
    );
    assert_eq!(entry_tokens(&theme), [0; 9], "the entry motion is a cut");

    theme.set_reduce_motion(false);
    assert_eq!(motion_tokens(&theme), (150, 400, 150));
    assert_eq!(
        entry_tokens(&theme),
        [150, 180, 40, 600, 350, 30, 500, 150, 15]
    );
}

/// The sheet is generated only with the `theme-sheet` feature.
#[cfg(feature = "theme-sheet")]
mod sheet {
    use std::time::Duration;

    use super::common;
    use focusforge_gui::theme_sheet::{Theme, ThemeSheet};
    use i_slint_backend_testing::{ElementQuery, mock_elapsed_time};
    use slint::{ComponentHandle, Global};

    /// `(spinner angle, loading band pass)` at the current mock time.
    fn motion_sample(theme: &Theme<'_>) -> (f32, f32) {
        slint::platform::update_timers_and_animations();
        (theme.get_spinner_angle(), theme.get_sweep_progress())
    }

    /// The sample at 0 ms and at `at` ms later.
    fn motion_samples(theme: &Theme<'_>, at: u64) -> ((f32, f32), (f32, f32)) {
        let start = motion_sample(theme);
        mock_elapsed_time(Duration::from_millis(at));
        (start, motion_sample(theme))
    }

    /// The generated sheet is one large struct that debug builds move by value;
    /// it does not fit the 2 MiB stack of a test thread, so the test runs on a
    /// thread of its own.
    #[test]
    fn spinner_and_sweep_stand_still_with_reduced_motion() {
        let finished = std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(reduced_motion_body)
            .unwrap()
            .join();
        assert!(
            finished.is_ok(),
            "the reduced-motion checks panicked on their thread; its message is above"
        );
    }

    /// Runs `body` over the Controls tab on a thread with room for the
    /// generated sheet.
    fn on_controls_tab(body: fn(&ThemeSheet)) {
        let finished = std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(move || {
                common::init_window_backend();
                let sheet = ThemeSheet::new().unwrap();
                sheet.set_tab("Controls".into());
                sheet
                    .window()
                    .set_size(slint::PhysicalSize::new(1300, 20_000));
                sheet.show().unwrap();
                body(&sheet);
            })
            .unwrap()
            .join();
        assert!(finished.is_ok(), "the sheet checks panicked; message above");
    }

    type Element = i_slint_backend_testing::ElementHandle;

    /// One handle per element: a query can list the same element more than
    /// once, so handles are kept by position.
    fn distinct(mut found: Vec<Element>) -> Vec<Element> {
        let mut seen = Vec::new();
        found.retain(|e| {
            let at = e.absolute_position();
            let new = !seen.contains(&(at.x as i32, at.y as i32));
            seen.push((at.x as i32, at.y as i32));
            new
        });
        found
    }

    /// The accessible buttons inside one element, in document order.
    fn buttons(root: &Element) -> Vec<Element> {
        distinct(
            root.query_descendants()
                .match_descendants()
                .match_accessible_role(i_slint_backend_testing::AccessibleRole::Button)
                .find_all(),
        )
    }

    fn all(sheet: &ThemeSheet, type_name: &str) -> Vec<Element> {
        distinct(
            ElementQuery::from_root(sheet)
                .match_descendants()
                .match_type_name(type_name)
                .find_all(),
        )
    }

    /// A chip's body button is named for its function and its chevron button
    /// "<function> settings". Of the 19 specimens two are active (Brush,
    /// Pipette) and four have their flyout open (open and muted open, each
    /// for both). Hover, focus, muted, temporary and the chevron's turn show
    /// only as colours and an angle, which the element query cannot read.
    #[test]
    fn function_chip_active_and_open_flags_follow_the_specimens() {
        on_controls_tab(|sheet| {
            let labelled = |text: &str, suffix: bool| -> Vec<Element> {
                let text = text.to_string();
                distinct(
                    ElementQuery::from_root(sheet)
                        .match_descendants()
                        .match_accessible_role(i_slint_backend_testing::AccessibleRole::Button)
                        .match_predicate(move |b| {
                            b.accessible_label().is_some_and(|l| {
                                if suffix {
                                    l.ends_with(" settings")
                                } else {
                                    l == text
                                }
                            })
                        })
                        .find_all(),
                )
            };
            let chevrons = labelled("", true);
            assert_eq!(
                chevrons.len(),
                19,
                "eight states for two functions and three dots"
            );
            let open = chevrons
                .iter()
                .filter(|c| c.accessible_expanded() == Some(true))
                .count();
            assert_eq!(open, 4, "open and muted open, for Brush and Pipette");
            let active = ["Brush", "Pipette"]
                .into_iter()
                .flat_map(|name| labelled(name, false))
                .filter(|b| b.accessible_checked() == Some(true))
                .count();
            assert_eq!(active, 2, "one active chip per function");
        });
    }

    #[test]
    fn function_flyout_is_280_wide_and_locks_its_rows_when_muted() {
        on_controls_tab(|sheet| {
            let flyouts = all(sheet, "FFFunctionFlyout");
            assert_eq!(flyouts.len(), 3, "Brush, Pipette, Brush muted");
            for flyout in &flyouts {
                assert_eq!(flyout.size().width, 280.0);
            }
            let enabled = |i: usize| -> Vec<Option<bool>> {
                buttons(&flyouts[i])
                    .iter()
                    .map(|b| b.accessible_enabled())
                    .collect()
            };
            assert_eq!(enabled(0), vec![Some(true); 5], "four modes and the switch");
            assert!(enabled(1).is_empty(), "Pipette has no controls");
            assert_eq!(
                enabled(2),
                vec![Some(false); 5],
                "the muted settings refuse input"
            );
        });
    }

    /// The rig editor's four primitives each show their variant on the sheet:
    /// the numbered column badge in its three states, the large name field,
    /// the required dot of a row label and the linked note.
    #[test]
    fn rig_editor_primitives_show_their_variants_on_the_sheet() {
        on_controls_tab(|sheet| {
            let round = all(sheet, "FFBadge")
                .into_iter()
                .filter(|b| b.size().width == b.size().height)
                .count();
            assert_eq!(round, 3, "filled, missing a required value, waiting");
            let large = all(sheet, "FFTextField")
                .into_iter()
                .filter(|f| f.size().height == 36.0)
                .count();
            assert_eq!(large, 2, "a name, and the empty field with its prompt");
            let described = |text: &'static str| {
                ElementQuery::from_root(sheet)
                    .match_descendants()
                    .match_predicate(move |e| e.accessible_description().is_some_and(|d| d == text))
                    .find_all()
                    .len()
            };
            assert!(described("required") > 0, "a row label with the dot");
            assert!(described("linked") > 0, "the linked note");
        });
    }

    fn reduced_motion_body() {
        common::init_window_backend();
        let sheet = ThemeSheet::new().unwrap();
        // The spinner specimen sits in the Controls tab; a hidden tab draws nothing.
        sheet.set_tab("Controls".into());
        // The element query skips what the window clips away, and the sheet is
        // a long column.
        sheet
            .window()
            .set_size(slint::PhysicalSize::new(1300, 20_000));
        sheet.show().unwrap();
        let theme = Theme::get(&sheet);
        let spinners = || {
            ElementQuery::from_root(&sheet)
                .match_descendants()
                .match_type_name("FFSpinner")
                .find_all()
                .len()
        };

        assert!(!theme.get_reduce_motion());
        let drawn = spinners();
        assert!(drawn > 0, "the sheet draws no FFSpinner");
        // 450 ms is no whole spinner turn.
        let (start, later) = motion_samples(&theme, 450);
        assert_ne!(start.0, later.0, "the spinner turns with motion on");
        // A pass takes 1600 ms, so three samples 400 ms apart each advance a
        // quarter pass in the one direction (the pass wraps from 1 to 0).
        let mut pass = vec![motion_sample(&theme).1];
        for _ in 0..3 {
            mock_elapsed_time(Duration::from_millis(400));
            pass.push(motion_sample(&theme).1);
        }
        for step in pass.windows(2) {
            let advance = (step[1] - step[0]).rem_euclid(1.0);
            assert!(
                (advance - 0.25).abs() < 1e-3,
                "the band advances a quarter pass, not {advance}: {pass:?}"
            );
        }

        theme.set_reduce_motion(true);
        let (start, later) = motion_samples(&theme, 450);
        assert_eq!(start, later, "the spinner stands still");
        let (start, later) = motion_samples(&theme, 400);
        assert_eq!(start, later, "the band rests");
        assert_eq!(later.1, 0.0, "at the left of its field");
        // The sheet's looped count adds and drops row spinners as time passes.
        assert!(spinners() > 0, "the spinner stays drawn");
    }
}
