// SPDX-License-Identifier: GPL-3.0-only

//! The schema keys of the window's parameter-text lookup, `ParamTexts`. A
//! parameter id is unique only within one schema, so a lookup names both.

pub const PROJECT_PREPARE: &str = "project/prepare";
pub const PROJECT_ALIGN: &str = "project/align";
pub const PROJECT_FINISH: &str = "project/finish";
pub const STEP_PLAN: &str = "step-plan";
pub const SHARP_AREAS: &str = "sharp-areas";
pub const CAPTURE_SEQUENCER: &str = "capture/sequencer";
pub const CAPTURE_JOG: &str = "capture/jog";
pub const CAPTURE_MECHANICS: &str = "capture/mechanics";
pub const CAPTURE_SECOND_AXIS: &str = "capture/second-axis";
pub const CAPTURE_RESHOOT: &str = "capture/reshoot";

/// The schema of the stacking algorithm `id`.
pub fn stack(id: &str) -> String {
    format!("stacking/{id}")
}

/// The schema of the alignment algorithm `id`.
pub fn align(id: &str) -> String {
    format!("align/{id}")
}

/// The export options of the format `id`.
pub fn export(id: &str) -> String {
    format!("export/{id}")
}

/// The settings of the editor function `id`.
pub fn function(id: &str) -> String {
    format!("function/{id}")
}

/// The settings of the capture backend kind `kind`.
pub fn capture_backend(kind: &str) -> String {
    format!("capture-backend/{kind}")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fmt::Write as _;

    use focusforge_core::params::{EnumVariant, ParamDesc, ParamKind, ParamValue};
    use focusforge_core::registry::{self, Family};

    use super::*;

    /// Every schema the window shows, and every algorithm's method name.
    struct Schemas {
        params: Vec<(String, Vec<ParamDesc>)>,
        /// `(algorithm id, English name)`.
        methods: Vec<(String, String)>,
    }

    fn window_schemas() -> Schemas {
        use focusforge_core::project::export::params_for;
        use focusforge_core::project::{ALIGN_PARAMS, FINISH_PARAMS, PREPARE_PARAMS};

        let algorithms: Vec<_> = registry::algorithms()
            .into_iter()
            .filter(|a| !a.test_only())
            .collect();
        let methods = algorithms
            .iter()
            .map(|a| (a.id().to_string(), a.display_name().to_string()))
            .collect();
        let mut params: Vec<(String, Vec<ParamDesc>)> = algorithms
            .iter()
            .map(|a| {
                let key = match a.family() {
                    Family::Stack => stack(a.id()),
                    Family::Align => align(a.id()),
                };
                (key, a.params().to_vec())
            })
            .collect();
        let mut add = |key: String, schema: &[ParamDesc]| params.push((key, schema.to_vec()));
        add(PROJECT_PREPARE.into(), &PREPARE_PARAMS);
        add(PROJECT_ALIGN.into(), &ALIGN_PARAMS);
        add(PROJECT_FINISH.into(), &FINISH_PARAMS);
        for format in crate::export_settings::FORMATS {
            add(export(format.id()), params_for(format));
        }
        add(STEP_PLAN.into(), &focusforge_core::step_plan::PLAN_PARAMS);
        add(
            SHARP_AREAS.into(),
            &focusforge_core::sharp_areas::SHARP_AREA_PARAMS,
        );
        for id in crate::function_registry::FunctionId::ALL {
            add(function(&id.to_string()), &id.entry().settings());
        }
        add(
            CAPTURE_SEQUENCER.into(),
            &focusforge_capture::sequencer::SEQUENCER_PARAMS,
        );
        add(CAPTURE_JOG.into(), &focusforge_capture::setup::JOG_PARAMS);
        add(
            CAPTURE_MECHANICS.into(),
            &focusforge_capture::profile::mechanics_schema(),
        );
        add(
            CAPTURE_SECOND_AXIS.into(),
            &focusforge_capture::second_axis::SECOND_AXIS_PARAMS,
        );
        add(
            CAPTURE_RESHOOT.into(),
            &focusforge_capture::reshoot::RESHOOT_PARAMS,
        );
        let kinds = focusforge_capture_backends::compiled_backends()
            .iter()
            .chain(focusforge_capture_backends::compiled_parts())
            // The simulated rig is a test build's own.
            .filter(|kind| **kind != "simulator");
        for kind in kinds {
            let describe = |current: &toml::Table| {
                let rows = focusforge_capture_backends::describe(kind, current)
                    .expect("a compiled kind has a description");
                [rows.shared, rows.settings, rows.trigger].concat()
            };
            let mut rows = describe(&toml::Table::new());
            // A choice can bring a row of its own, so each one is described.
            let choices: Vec<_> = rows
                .iter()
                .filter_map(|desc| match &desc.kind {
                    ParamKind::Enum { variants } => Some((desc.id.clone(), variants.clone())),
                    _ => None,
                })
                .collect();
            for (id, variants) in choices {
                for variant in variants {
                    let current = toml::Table::from_iter([(id.clone(), variant.id.into())]);
                    for desc in describe(&current) {
                        match rows.iter().find(|row| row.id == desc.id) {
                            Some(row) => assert_eq!(row.label, desc.label, "{kind} {}", desc.id),
                            None => rows.push(desc),
                        }
                    }
                }
            }
            add(capture_backend(kind), &rows);
        }
        Schemas { params, methods }
    }

    const REGENERATE: &str = "FOCUSFORGE_REGENERATE_PARAM_TEXTS=1 cargo test -p focusforge-gui \
         --lib param_texts_lookup_file_matches_the_schemas";

    /// A longer `if` chain in one function overflows the compiler's stack.
    const MAX_ARMS: usize = 200;

    fn quoted(text: &str) -> String {
        text.replace('\\', "\\\\").replace('"', "\\\"")
    }

    /// One arm returning the translated `english`, whose braces would read as
    /// placeholders if they stood alone.
    fn arm(condition: &str, context: &str, english: &str) -> String {
        let message = quoted(english).replace('{', "{{").replace('}', "}}");
        format!(
            "        if {condition} {{ return @tr(\"{}\" => \"{message}\"); }}\n",
            quoted(context)
        )
    }

    fn chain(head: &str, arms: &[String]) -> String {
        assert!(arms.len() <= MAX_ARMS, "{head}: {} arms", arms.len());
        format!(
            "    {head} -> string {{\n{}        return english;\n    }}\n",
            arms.concat()
        )
    }

    /// The catalog context of a parameter's label.
    fn label_context(key: &str, desc: &ParamDesc) -> String {
        let unit = if desc.label.ends_with(')') {
            "; the part in parentheses is the unit and stays last"
        } else {
            ""
        };
        format!("Setting name, {key} {}{unit}", desc.id)
    }

    /// The catalog context of a parameter's help.
    fn help_context(key: &str, desc: &ParamDesc) -> String {
        format!("Setting help, {key} {}", desc.id)
    }

    /// Whether a tooltip shows the help of the schema `key`.
    fn shows_help(key: &str) -> bool {
        key == STEP_PLAN
            || ["stacking/", "align/", "project/", "export/", "function/"]
                .iter()
                .any(|prefix| key.starts_with(prefix))
    }

    /// The `.slint` lookup of `all`: one public function per kind of text,
    /// dispatching on the schema to one function per schema.
    fn lookup_source(all: &Schemas) -> String {
        let (mut labels, mut choices, mut helps) = (Vec::new(), Vec::new(), Vec::new());
        let mut tables = String::new();
        for (index, (key, params)) in all.params.iter().enumerate() {
            let (mut label_arms, mut choice_arms, mut help_arms) =
                (Vec::new(), Vec::new(), Vec::new());
            let mut declared = BTreeSet::new();
            for desc in params {
                let id = &desc.id;
                assert!(declared.insert(id), "{key} declares {id} twice");
                label_arms.push(arm(
                    &format!("id == \"{}\"", quoted(id)),
                    &label_context(key, desc),
                    &desc.label,
                ));
                if shows_help(key) && !desc.help.is_empty() {
                    help_arms.push(arm(
                        &format!("id == \"{}\"", quoted(id)),
                        &help_context(key, desc),
                        &desc.help,
                    ));
                }
                if let ParamKind::Enum { variants } = &desc.kind {
                    for variant in variants {
                        choice_arms.push(arm(
                            &format!(
                                "id == \"{}\" && variant == \"{}\"",
                                quoted(id),
                                quoted(&variant.id)
                            ),
                            &format!("Setting choice, {key} {id} {}", variant.id),
                            &variant.label,
                        ));
                    }
                }
            }
            let dispatch =
                |call: String| format!("        if schema == \"{key}\" {{ return {call}; }}\n");
            if !label_arms.is_empty() {
                labels.push(dispatch(format!("label-{index}(id, english)")));
                tables += &chain(
                    &format!("pure function label-{index}(id: string, english: string)"),
                    &label_arms,
                );
            }
            if !help_arms.is_empty() {
                helps.push(dispatch(format!("help-{index}(id, english)")));
                tables += &chain(
                    &format!("pure function help-{index}(id: string, english: string)"),
                    &help_arms,
                );
            }
            if !choice_arms.is_empty() {
                choices.push(dispatch(format!("choice-{index}(id, variant, english)")));
                tables += &chain(
                    &format!(
                        "pure function choice-{index}(id: string, variant: string, english: string)"
                    ),
                    &choice_arms,
                );
            }
        }
        let methods: Vec<String> = all
            .methods
            .iter()
            .map(|(id, name)| {
                arm(
                    &format!("id == \"{}\"", quoted(id)),
                    &format!("Method name, {id}"),
                    name,
                )
            })
            .collect();
        format!(
            "// SPDX-License-Identifier: GPL-3.0-only\n\
             // Generated from the parameter schemas; do not edit. Regenerate with\n\
             // {REGENERATE}\n\n\
             export global ParamTexts {{\n{}{}{}{}{tables}}}\n",
            chain(
                "public pure function label(schema: string, id: string, english: string)",
                &labels
            ),
            chain(
                "public pure function help(schema: string, id: string, english: string)",
                &helps
            ),
            chain(
                "public pure function choice(schema: string, id: string, variant: string, \
                 english: string)",
                &choices
            ),
            chain(
                "public pure function method(id: string, english: string)",
                &methods
            ),
        )
    }

    /// Why `source` is not the lookup of `all`: the entries it lacks and the
    /// entries it has besides.
    fn check_source(source: &str, all: &Schemas) -> Result<(), String> {
        let expected = lookup_source(all);
        if source == expected {
            return Ok(());
        }
        let entries = |text: &str| -> BTreeSet<String> {
            text.lines()
                .filter_map(|line| line.split_once("@tr(").map(|(_, entry)| entry.to_string()))
                .collect()
        };
        let (want, have) = (entries(&expected), entries(source));
        let mut report = "the lookup file does not match the schemas".to_string();
        for (word, only) in [("missing", &want - &have), ("extra", &have - &want)] {
            for entry in only {
                write!(report, "\n{word}: {entry}").expect("a String accepts writes");
            }
        }
        Err(report)
    }

    fn mode(label: &str) -> ParamDesc {
        ParamDesc {
            id: "mode".into(),
            label: label.into(),
            help: String::new(),
            kind: ParamKind::Enum {
                variants: ["Soft", "Hard"]
                    .map(|label| EnumVariant {
                        id: label.to_lowercase(),
                        label: label.into(),
                    })
                    .to_vec(),
            },
            default: ParamValue::Enum("soft".into()),
            advanced: false,
            auto: None,
            host_default: None,
            stack_max: None,
            enabled_by: None,
        }
    }

    fn two_schemas() -> Schemas {
        let mut motion = mode("Motion");
        motion.help = "How the frames move between shots.".into();
        Schemas {
            params: vec![
                ("function/brush".into(), vec![mode("Mode")]),
                ("align/ecc".into(), vec![motion]),
            ],
            methods: vec![("ecc".into(), "ECC".into())],
        }
    }

    /// The entries of a catalog file as `(msgctxt, msgid, msgstr)`.
    fn catalog(file: &str) -> Vec<(String, String, String)> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../ui/translations")
            .join(file);
        let text = std::fs::read_to_string(path).expect("a catalog file");
        text.split("\n\n")
            .map(|entry| {
                let (mut context, mut msgid, mut msgstr) = Default::default();
                let mut field: Option<&mut String> = None;
                for line in entry.lines() {
                    let quoted = if let Some(rest) = line.strip_prefix("msgctxt ") {
                        field = Some(&mut context);
                        rest
                    } else if let Some(rest) = line.strip_prefix("msgid ") {
                        field = Some(&mut msgid);
                        rest
                    } else if let Some(rest) = line.strip_prefix("msgstr ") {
                        field = Some(&mut msgstr);
                        rest
                    } else if line.starts_with('"') {
                        line
                    } else {
                        field = None;
                        continue;
                    };
                    if let Some(field) = field.as_deref_mut() {
                        field.push_str(&quoted[1..quoted.len() - 1].replace("\\\"", "\""));
                    }
                }
                (context, msgid, msgstr)
            })
            .collect()
    }

    slint::slint! {
        #[edition = "1.19"]
        import { FFSegmented } from "../../ui/ui/components/ff_segmented.slint";

        export component SegmentedProbe inherits Window {
            width: 200px;
            height: 28px;
            in property <[string]> ids;
            in-out property <string> reported;
            FFSegmented {
                width: 200px;
                height: 28px;
                segments: ["Dunkel", "Hell"];
                segment-ids: root.ids;
                segment-selected(key) => { root.reported = key; }
            }
        }
    }

    /// What a click on the second segment reports.
    fn click_second_segment(probe: &SegmentedProbe) -> String {
        use slint::platform::{PointerEventButton, WindowEvent};

        let position = slint::LogicalPosition::new(150.0, 14.0);
        let button = PointerEventButton::Left;
        for event in [
            WindowEvent::PointerPressed { position, button },
            WindowEvent::PointerReleased { position, button },
        ] {
            probe.window().dispatch_event(event);
        }
        probe.get_reported().into()
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn choice_selection_reports_the_variant_id() {
        crate::window_language::init_test_window();
        let probe = SegmentedProbe::new().expect("the testing backend creates a window");
        probe.show().expect("the testing backend shows a window");

        // With no ids, a segment is named by its label.
        assert_eq!(click_second_segment(&probe), "Hell");

        // With ids, the report names an id, whatever the label.
        let ids = ["dark", "light"].map(slint::SharedString::from);
        probe.set_ids(std::rc::Rc::new(slint::VecModel::from(ids.to_vec())).into());
        assert_eq!(click_second_segment(&probe), "light");
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn param_texts_cover_every_registered_schema() {
        crate::window_language::init_test_window();
        let app = crate::AppWindow::new().expect("the testing backend creates a window");
        let template = catalog("focusforge-ui.pot");
        let entry = |context: &str, english: &str| {
            let found: Vec<_> = template.iter().filter(|e| e.0 == context).collect();
            assert_eq!(found.len(), 1, "template entries of `{context}`");
            let message = english.replace('{', "{{").replace('}', "}}");
            assert_eq!(found[0].1, message, "{context}");
        };
        // A lookup that misses hands back what it was given.
        const MISS: &str = "no entry";

        let all = window_schemas();
        let wemacro = capture_backend("wemacro");
        let (_, rows) = all
            .params
            .iter()
            .find(|(key, _)| *key == wemacro)
            .expect("WeMacro is a compiled kind");
        for id in ["port", "device"] {
            assert!(rows.iter().any(|desc| desc.id == id), "{wemacro} {id}");
        }
        for (key, params) in &all.params {
            let help_entries = template
                .iter()
                .filter(|e| e.0.starts_with(&format!("Setting help, {key} ")))
                .count();
            let helped = params.iter().filter(|d| !d.help.is_empty()).count();
            assert_eq!(
                help_entries,
                if shows_help(key) { helped } else { 0 },
                "help entries of {key}"
            );
            for desc in params {
                let id = &desc.id;
                entry(&label_context(key, desc), &desc.label);
                let shown = crate::texts::param_label(&app, key, id, MISS);
                assert_eq!(shown, desc.label.as_str(), "{key} {id}");
                if shows_help(key) && !desc.help.is_empty() {
                    entry(&help_context(key, desc), &desc.help);
                    let shown = crate::texts::param_help(&app, key, id, MISS);
                    assert_eq!(shown, desc.help.as_str(), "{key} {id} help");
                }
                if key.starts_with("function/") {
                    let help = desc.help.as_str();
                    let at = format!("{key} {id}: {help:?}");
                    assert!(help.ends_with('.'), "{at}");
                    assert!(!help.contains('`') && !help.contains('\n'), "{at}");
                    assert!(
                        !help.trim_end_matches('.').contains(". "),
                        "more than one sentence: {at}"
                    );
                }
                let ParamKind::Enum { variants } = &desc.kind else {
                    continue;
                };
                for v in variants {
                    entry(&format!("Setting choice, {key} {id} {}", v.id), &v.label);
                    let shown = crate::texts::choice_label(&app, key, id, &v.id, MISS);
                    assert_eq!(shown, v.label.as_str(), "{key} {id} {}", v.id);
                }
            }
        }
        for (id, name) in &all.methods {
            entry(&format!("Method name, {id}"), name);
            let shown = crate::texts::method_name(&app, id, MISS);
            assert_eq!(shown, name.as_str(), "{id}");
        }
    }

    // tier: mantis-64; layer: GUI view
    #[test]
    fn param_texts_fall_back_to_the_english_text() {
        use slint::{ComponentHandle as _, Model as _};

        crate::window_language::init_test_window();
        let app = crate::AppWindow::new().expect("the testing backend creates a window");
        let mut controller = crate::AppController::new();
        let frames = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/mantis-64/frames");
        if let Some(load) = controller.open_paths(&[frames]) {
            load.join().expect("the load worker did not panic");
        }
        controller.settle_open().expect("the fixture load settles");
        controller.set_fuse_algorithm("dummy-stack");
        // Their rows are advanced ones, under a closed `More`.
        for section in ["prepare", "align"] {
            controller.toggle_section_more(section);
        }
        slint::select_bundled_translation("qps").expect("the window bundles qps");
        crate::bridge::push_settings_panel(&app, &controller);

        let english = controller.settings_panel().rows;
        let shown = app.global::<crate::Shell>().get_settings_rows();
        let row = |section: &str, id: &str| {
            let at = english
                .iter()
                .position(|r| r.section == section && r.id == id)
                .unwrap_or_else(|| panic!("no row {section} {id}"));
            (
                &english[at],
                shown.row_data(at).expect("one window row each"),
            )
        };
        let choices = |row: &crate::SettingsRow| -> Vec<String> {
            row.choices.iter().map(String::from).collect()
        };
        let qps = catalog("qps/LC_MESSAGES/focusforge-ui.po");
        let accented = |context: &str| {
            qps.iter()
                .find(|entry| entry.0 == context)
                .unwrap_or_else(|| panic!("no qps entry `{context}`"))
                .2
                .clone()
        };

        // A schema the lookup lacks shows core's English.
        for id in ["threshold", "mode"] {
            let (plain, window) = row("fuse", id);
            assert_eq!(window.label, plain.label.as_str(), "{id}");
            assert_eq!(window.help, plain.help.as_str(), "{id}");
            assert_eq!(window.value_text, plain.value_text.as_str(), "{id}");
            assert_eq!(choices(&window), plain.choices, "{id}");
        }
        assert!(!row("fuse", "threshold").1.help.is_empty());
        assert_eq!(row("fuse", "mode").1.value_text, "Fast");
        let (_, picker) = row("fuse", "algorithm");
        assert_eq!(picker.value_text, "Dummy Stack (test-only)");
        assert!(
            choices(&picker).contains(&accented("Method name, laplacian")),
            "{:?}",
            choices(&picker)
        );

        // Registered schemas show the catalog's text.
        for (section, id, schema) in [
            ("prepare", "equalize", "project/prepare"),
            ("align-switch", "align", "project/align"),
            ("align", "mode", "align/pyramidal-ecc"),
            ("finish", "auto-crop", "project/finish"),
        ] {
            let (plain, window) = row(section, id);
            let label = accented(&format!("Setting name, {schema} {id}"));
            assert_ne!(label, plain.label, "{schema} {id}");
            assert_eq!(window.label, label.as_str(), "{schema} {id}");
            let help = accented(&format!("Setting help, {schema} {id}"));
            assert_ne!(help, plain.help, "{schema} {id} help");
            assert_eq!(window.help, help.as_str(), "{schema} {id} help");
        }
        let (plain, mode) = row("align", "mode");
        let worded: Vec<String> = plain
            .choice_ids
            .iter()
            .map(|v| accented(&format!("Setting choice, align/pyramidal-ecc mode {v}")))
            .collect();
        assert_eq!(choices(&mode), worded);
        let chosen = plain.choice_ids.iter().position(|v| *v == plain.selected);
        assert_eq!(
            mode.value_text,
            worded[chosen.expect("a selected choice")].as_str()
        );
        assert_eq!(
            row("align", "algorithm").1.value_text,
            accented("Method name, pyramidal-ecc").as_str()
        );
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn param_texts_report_a_missing_entry_by_schema_and_id() {
        let all = two_schemas();
        let source = lookup_source(&all);
        check_source(&source, &all).expect("the generated source matches");

        for entry in [
            r#"@tr("Setting name, function/brush mode" => "Mode")"#,
            r#"@tr("Setting name, align/ecc mode" => "Motion")"#,
            r#"@tr("Setting help, align/ecc mode" => "How the frames move between shots.")"#,
            r#"@tr("Setting choice, align/ecc mode hard" => "Hard")"#,
            r#"@tr("Method name, ecc" => "ECC")"#,
        ] {
            let lines: Vec<_> = source.lines().filter(|l| !l.contains(entry)).collect();
            assert_eq!(lines.len() + 1, source.lines().count(), "{entry}");
            let report = check_source(&lines.join("\n"), &all).expect_err(entry);
            let context = entry.split('"').nth(1).unwrap();
            assert!(report.contains("missing: "), "{report}");
            assert!(report.contains(context), "{report}");
        }

        // The brush's and the ECC aligner's `mode` are translated apart.
        let window = lookup_source(&window_schemas());
        for context in ["function/brush mode", "align/pyramidal-ecc mode"] {
            let entry = format!("@tr(\"Setting name, {context}\" =>");
            assert_eq!(window.matches(&entry).count(), 1, "{entry}");
        }
    }

    // `compiled_backends` follows the capture features, so the file is that of
    // the default set.
    // tier: synthetic; layer: GUI controller
    #[cfg(all(
        feature = "capture-wemacro",
        feature = "capture-grbl",
        feature = "capture-process",
        feature = "capture-ccapi",
        feature = "capture-folder",
        not(feature = "capture-simulator")
    ))]
    #[test]
    fn param_texts_lookup_file_matches_the_schemas() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../ui/ui/param_texts.slint");
        let mut all = window_schemas();
        if std::env::var("FOCUSFORGE_REGENERATE_PARAM_TEXTS").as_deref() == Ok("1") {
            std::fs::write(&path, lookup_source(&all)).expect("the lookup file is writable");
        }
        let source = std::fs::read_to_string(&path).unwrap_or_default();
        if let Err(report) = check_source(&source, &all) {
            panic!("{report}\nregenerate with {REGENERATE}");
        }
        for body in source.split(" function ").skip(1) {
            let arms = body.lines().filter(|l| l.trim_start().starts_with("if "));
            assert!(arms.count() <= MAX_ARMS, "{}", body.lines().next().unwrap());
        }

        // A schema the file lacks and a choice it still holds are both named.
        let brush_mode = all
            .params
            .iter_mut()
            .filter(|(key, _)| *key == function("brush"))
            .flat_map(|(_, params)| params)
            .find(|desc| desc.id == "mode")
            .expect("the brush declares a mode");
        let ParamKind::Enum { variants } = &mut brush_mode.kind else {
            panic!("the brush mode is an enum");
        };
        let dropped = variants.pop().expect("the brush mode has choices").id;
        all.params
            .push(("function/probe".into(), vec![mode("Probe mode")]));
        let report = check_source(&source, &all).expect_err("a stale file");
        for part in [
            "missing: \"Setting name, function/probe mode\"".to_string(),
            format!("extra: \"Setting choice, function/brush mode {dropped}\""),
        ] {
            assert!(report.contains(&part), "{part} in {report}");
        }
    }
}
