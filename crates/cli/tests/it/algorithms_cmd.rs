// SPDX-License-Identifier: GPL-3.0-only

//! Process-level coverage of `focusforge-cli algorithms`: the listing, the
//! single-algorithm schema dump, the auto-hook wording, the unknown id, and
//! `--json` in both modes. Runs against `dummy-stack` and `dummy-align`
//! (`crates/core/src/test_algorithms/`), reached here because
//! `crates/cli/Cargo.toml`'s `[dev-dependencies]` enables
//! `focusforge-core/test-algorithms` for `CARGO_BIN_EXE_focusforge-cli`.

use crate::common;
use common::bin;

use focusforge_core::registry;

/// All three real algorithms (`laplacian`, `weighted-average`,
/// `depth-map`) reach the CLI with no id named in CLI source -- the test
/// names no id itself, iterating `registry::algorithms()` instead.
#[test]
fn lists_every_registered_algorithm() {
    let output = bin()
        .arg("algorithms")
        .output()
        .expect("failed to run binary");
    assert!(output.status.success(), "exit status: {:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);

    for entry in registry::algorithms() {
        assert!(
            stdout.contains(entry.id()),
            "expected registered id {:?} in `algorithms` output: {stdout}",
            entry.id()
        );
    }
}

#[test]
fn lists_registered_algorithms() {
    let output = bin()
        .arg("algorithms")
        .output()
        .expect("failed to run binary");
    assert!(output.status.success(), "exit status: {:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("dummy-align"), "stdout: {stdout}");
    assert!(stdout.contains("dummy-stack"), "stdout: {stdout}");
    // Sorted by id: dummy-align before dummy-stack.
    let align_pos = stdout.find("dummy-align").expect("dummy-align present");
    let stack_pos = stdout.find("dummy-stack").expect("dummy-stack present");
    assert!(
        align_pos < stack_pos,
        "expected dummy-align before dummy-stack: {stdout}"
    );
}

#[test]
fn prints_a_full_schema() {
    let output = bin()
        .args(["algorithms", "dummy-stack"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success(), "exit status: {:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    for needle in [
        "threshold",
        "float",
        "0",
        "1",
        "mode",
        "enum",
        "fast",
        "slow",
    ] {
        assert!(stdout.contains(needle), "missing {needle:?} in: {stdout}");
    }
}

#[test]
fn reports_an_auto_hook_as_unevaluated() {
    let output = bin()
        .args(["algorithms", "dummy-stack"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success(), "exit status: {:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("auto: present, not evaluated"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("auto: none"), "stdout: {stdout}");
    let threshold = stdout
        .lines()
        .find(|line| line.trim_start().starts_with("threshold: "))
        .expect("dummy-stack lists threshold");
    assert!(
        threshold.contains("default from the loaded frames") && !threshold.contains("value"),
        "an auto parameter at its default reports a frame-derived default, not a value: {threshold}"
    );
    // A *stack* `auto` hook is still never evaluated here (no `(Auto)` ever
    // appears), but a host-derived default *is* evaluated -- `(Host)` is
    // expected to appear on `dummy-stack`'s `workers` parameter.
    assert!(
        !stdout.contains("(Auto)"),
        "no reported provenance may be Auto -- a stack auto hook is never evaluated here: {stdout}"
    );
    assert!(
        stdout.contains("workers: ") && stdout.contains("(Host)"),
        "dummy-stack's host-derived `workers` parameter must report (Host): {stdout}"
    );
}

/// `stack --dry-run` on the `frames` of fixture `name`: the lines the
/// resolved alignment values are printed on.
fn dry_run_lines(fixture: &str) -> String {
    let out_dir = common::tmp_dir(&format!("algorithms_cmd_dry_run_{fixture}"));
    let frames = common::fixtures_dir().join(fixture).join("frames");
    let output = bin()
        .args(["-q", "stack"])
        .arg(frames)
        .arg("-o")
        .arg(&*out_dir)
        .args(["--algorithm", "laplacian", "--dry-run"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn pyramid_depth_line(stdout: &str) -> &str {
    stdout
        .lines()
        .find(|line| line.trim_start().starts_with("pyramid-depth: "))
        .expect("pyramidal-ecc lists pyramid-depth")
}

#[test]
fn pyramid_depth_reports_size_derived_default() {
    let output = bin()
        .args(["algorithms", "pyramidal-ecc"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = pyramid_depth_line(&stdout);
    assert!(line.contains("default from the loaded frames"), "{line}");
    assert!(!line.contains("value 4 (Default)"), "{line}");
    for rule in [
        "smallest copy at least 64 px on its shorter side",
        "frames under 127 px align at full size only",
        "a 512 px frame gets 3",
    ] {
        assert!(stdout.contains(rule), "the help states `{rule}`: {stdout}");
    }

    let output = bin()
        .args(["algorithms", "pyramidal-ecc", "--set", "pyramid-depth=2"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        pyramid_depth_line(&stdout).contains("value 2 (Explicit)"),
        "{stdout}"
    );

    assert!(
        dry_run_lines("mantis-64").contains("pyramid-depth = 0 (Auto)"),
        "a 64 px frame registers at full resolution only"
    );
    assert!(
        dry_run_lines("mantis-512").contains("pyramid-depth = 3 (Auto)"),
        "a 512 px frame gets three coarser levels"
    );
}

#[test]
fn pyramid_depth_out_of_range_is_rejected() {
    let frames = common::fixtures_dir().join("mantis-64").join("frames");
    let out_dir = common::tmp_dir("algorithms_cmd_depth_range");
    let algorithms = bin()
        .args(["algorithms", "pyramidal-ecc", "--set", "pyramid-depth=17"])
        .output()
        .expect("failed to run binary");
    let stack = bin()
        .args(["-q", "stack"])
        .arg(frames)
        .arg("-o")
        .arg(&*out_dir)
        .args(["--algorithm", "laplacian", "--dry-run"])
        .args(["--align-set", "pyramid-depth=17"])
        .output()
        .expect("failed to run binary");
    for output in [algorithms, stack] {
        assert!(!output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("pyramid-depth: value 17 is outside the allowed range [0, 16]"),
            "{stderr}"
        );
    }
}

#[test]
fn unknown_algorithm_is_an_error() {
    let output = bin()
        .args(["algorithms", "no-such-algorithm"])
        .output()
        .expect("failed to run binary");
    assert!(
        !output.status.success(),
        "expected a non-zero exit, got {:?}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown algorithm \"no-such-algorithm\""),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("known algorithms:"), "stderr: {stderr}");
}

#[test]
fn json_output_parses() {
    let output = bin()
        .args(["algorithms", "--json"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success(), "exit status: {:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");

    let algorithms = report["algorithms"]
        .as_array()
        .expect("algorithms must be an array");
    assert!(!algorithms.is_empty(), "report: {report}");

    let dummy_stack = algorithms
        .iter()
        .find(|a| a["id"] == "dummy-stack")
        .expect("dummy-stack must be present");
    assert!(dummy_stack["display_name"].is_string(), "{dummy_stack}");
    assert!(dummy_stack["family"].is_string(), "{dummy_stack}");
    let params = dummy_stack["params"]
        .as_array()
        .expect("params must be an array");
    assert!(!params.is_empty(), "{dummy_stack}");
    for param in params {
        for key in ["id", "kind", "default", "has_auto", "value", "provenance"] {
            assert!(
                param.get(key).is_some(),
                "expected key {key:?} in param object {param}"
            );
        }
    }
}

#[test]
fn single_id_json_is_a_one_element_array() {
    let output = bin()
        .args(["algorithms", "dummy-stack", "--json"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success(), "exit status: {:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    let algorithms = report["algorithms"]
        .as_array()
        .expect("algorithms must be an array");
    assert_eq!(algorithms.len(), 1, "report: {report}");
    assert_eq!(algorithms[0]["id"], "dummy-stack", "report: {report}");
}

#[test]
fn listing_is_never_an_error() {
    let output = bin()
        .arg("algorithms")
        .output()
        .expect("failed to run binary");
    assert!(output.status.success(), "exit status: {:?}", output.status);
    assert!(
        !output.stdout.is_empty(),
        "stdout must never be empty, whether or not algorithms are linked in"
    );
}

/// The real stack ids, found through the registry so no id is spelled here:
/// every non-test stack algorithm.
fn real_stack_ids() -> Vec<String> {
    let ids: Vec<String> = registry::stack_algorithms()
        .iter()
        .filter(|a| !a.test_only())
        .map(|a| a.id().to_string())
        .collect();
    assert_eq!(ids.len(), 3, "three real stack algorithms: {ids:?}");
    ids
}

/// Each parameter's help is printed on its own indented line directly under
/// the parameter's header line. The schemas declare different parameters, so
/// a fixed line offset cannot satisfy all of them.
#[test]
fn a_schema_prints_each_parameters_help_under_it() {
    let mut schemas = Vec::new();
    for id in real_stack_ids() {
        let output = bin()
            .args(["algorithms", &id])
            .output()
            .expect("failed to run binary");
        assert!(output.status.success(), "{id}: {:?}", output.status);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        let entry = registry::find(&id).expect("registered");
        schemas.push(
            entry
                .params()
                .iter()
                .map(|p| p.id.clone())
                .collect::<Vec<_>>(),
        );
        for desc in entry.params() {
            let header = lines
                .iter()
                .position(|l| l.starts_with(&format!("  {}: ", desc.id)))
                .unwrap_or_else(|| panic!("{id}: no header for {} in {stdout}", desc.id));
            assert_eq!(
                lines.get(header + 1).copied(),
                Some(format!("    {}", desc.help).as_str()),
                "{id}/{}: help is the line under the header: {stdout}",
                desc.id
            );
        }
    }
    schemas.sort_unstable();
    schemas.dedup();
    assert!(
        schemas.len() > 1,
        "the schemas declare different parameter ids: {schemas:?}"
    );
}

/// `--json` keeps `help` and carries `advanced` for every parameter.
#[test]
fn json_carries_help_and_advanced_per_parameter() {
    for id in real_stack_ids() {
        let output = bin()
            .args(["algorithms", &id, "--json"])
            .output()
            .expect("failed to run binary");
        assert!(output.status.success(), "{id}: {:?}", output.status);
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
        let params = report["algorithms"][0]["params"]
            .as_array()
            .expect("params array");
        let entry = registry::find(&id).expect("registered");
        assert_eq!(params.len(), entry.params().len(), "{id}");
        for (json, desc) in params.iter().zip(entry.params()) {
            assert_eq!(json["help"], desc.help.as_str(), "{id}/{}", desc.id);
            assert_eq!(json["advanced"], desc.advanced, "{id}/{}", desc.id);
        }
    }
}

/// The project-level descriptors reach `algorithms --json` in the
/// `project_params` array, help included.
#[test]
fn project_params_json_lists_every_project_descriptor() {
    let output = bin()
        .args(["algorithms", "--json"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success(), "{:?}", output.status);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    let params = report["project_params"]
        .as_array()
        .expect("a project_params array");
    let ids: Vec<&str> = params.iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        [
            "align",
            "auto-crop",
            "equalize",
            "equalize-max-gain",
            "equalize-target",
            "defect-removal",
            "hot-pixels",
            "hot-pixel-threshold",
            "defect-grow-radius"
        ]
    );
    for (json, desc) in params
        .iter()
        .zip(focusforge_core::project::PROJECT_PARAMS.iter())
    {
        assert_eq!(json["help"], desc.help.as_str(), "{}", desc.id);
        assert_eq!(json["advanced"], desc.advanced, "{}", desc.id);
        assert_eq!(json["value"], serde_json::to_value(&desc.default).unwrap());
    }
    let equalize = params.iter().find(|p| p["id"] == "equalize").unwrap();
    let help = equalize["help"].as_str().unwrap();
    assert!(
        help.contains("one gain") && help.contains("source files unchanged"),
        "{help}"
    );
    assert!(!help.contains("linear-light"), "{help}");
    let target = params
        .iter()
        .find(|p| p["id"] == "equalize-target")
        .unwrap();
    assert_eq!(target["label"], "Target brightness (stops)");
    assert_eq!(target["value"], 0.0);
    assert!(
        target["help"]
            .as_str()
            .unwrap()
            .contains("0.0 keeps the average brightness of the stacked sources"),
        "{target}"
    );
}

/// Each fusion method's entry carries the project defaults a run with that
/// method resolves; an alignment algorithm carries none.
#[test]
fn project_defaults_json_follow_the_fusion_method() {
    let output = bin()
        .args(["algorithms", "--json"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success(), "{:?}", output.status);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    for algorithm in report["algorithms"].as_array().expect("algorithms array") {
        let id = algorithm["id"].as_str().unwrap();
        let entry = registry::find(id).expect("registered");
        match entry {
            registry::AlgorithmRef::Align(_) => {
                assert!(algorithm.get("project_defaults").is_none(), "{id}");
            }
            registry::AlgorithmRef::Stack(method) => {
                let defaults = &algorithm["project_defaults"];
                for desc in focusforge_core::project::params_for(method) {
                    assert_eq!(
                        defaults[desc.id.as_str()],
                        serde_json::to_value(&desc.default).unwrap(),
                        "{id}/{}",
                        desc.id
                    );
                }
            }
        }
    }
    let equalize = |id: &str| {
        report["algorithms"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == id)
            .unwrap_or_else(|| panic!("no {id} entry"))["project_defaults"]["equalize"]
            .clone()
    };
    assert_eq!(equalize("depth-map"), false);
    assert_eq!(equalize("laplacian"), false);
}

#[test]
fn project_params_text_listing_names_them_after_the_algorithms() {
    let output = bin()
        .arg("algorithms")
        .output()
        .expect("failed to run binary");
    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first_project = stdout.find("equalize - ").expect("equalize is listed");
    for entry in registry::algorithms() {
        let at = stdout.find(entry.id()).expect("every algorithm is listed");
        assert!(
            at < first_project,
            "{} precedes the project settings",
            entry.id()
        );
    }
    for id in [
        "auto-crop",
        "equalize-max-gain",
        "equalize-target",
        "defect-removal",
        "hot-pixels",
        "hot-pixel-threshold",
        "defect-grow-radius",
    ] {
        assert!(stdout.contains(&format!("{id} - ")), "{id} in {stdout}");
    }
}

#[test]
fn featureless_smoothing_param_is_listed_and_range_checked() {
    for id in ["laplacian", "depth-map"] {
        let output = bin()
            .args(["algorithms", id])
            .output()
            .expect("failed to run binary");
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut lines = stdout
            .lines()
            .skip_while(|l| !l.starts_with("  featureless-smoothing: "));
        let line = lines.next().expect("featureless-smoothing is listed");
        assert!(
            line.contains("float [0, 1]") && line.contains("default 0.0 "),
            "{id}: {line}"
        );
        let help = lines.next().expect("featureless-smoothing has help");
        for needle in ["0 turns it off (the default)", "0.3 is a sensible value"] {
            assert!(help.contains(needle), "{help}");
        }
    }

    let frames = common::fixtures_dir().join("mantis-64").join("frames");
    let out_dir = common::tmp_dir("algorithms_cmd_featureless_smoothing");
    for (value, needle) in [
        (
            "-1",
            "featureless-smoothing: value -1 is outside the allowed range [0, 1]",
        ),
        (
            "2",
            "featureless-smoothing: value 2 is outside the allowed range [0, 1]",
        ),
        ("abc", "featureless-smoothing: "),
    ] {
        let target = out_dir.join(value);
        let output = bin()
            .args(["-q", "stack"])
            .arg(&frames)
            .arg("-o")
            .arg(&target)
            .args(["--algorithm", "laplacian", "--set"])
            .arg(format!("featureless-smoothing={value}"))
            .output()
            .expect("failed to run binary");
        assert!(!output.status.success(), "{value}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(needle), "{value}: {stderr}");
        assert!(!target.exists(), "{value}: no output is written");
    }
}

/// The two range-projection entries follow `featureless-smoothing`, the radius
/// names the switch it depends on, and the CLI accepts the radius while the
/// switch is off.
#[test]
fn algorithms_report_lists_range_projection() {
    let report = |extra: &[&str]| {
        let output = bin()
            .args(["algorithms", "laplacian"])
            .args(extra)
            .output()
            .expect("failed to run binary");
        assert!(output.status.success(), "{extra:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let position = |lines: &[String], prefix: &str| {
        lines
            .iter()
            .position(|l| l.starts_with(prefix))
            .unwrap_or_else(|| panic!("no line starting {prefix:?} in {lines:#?}"))
    };

    let lines = report(&[]);
    let smoothing = position(&lines, "  featureless-smoothing: ");
    let switch = position(&lines, "  range-projection: ");
    let radius = position(&lines, "  range-projection-radius: ");
    assert!(smoothing < switch && switch < radius, "{lines:#?}");
    assert_eq!(
        lines[switch],
        "  range-projection: bool default false value false (Default)"
    );
    assert_eq!(
        lines[radius],
        "  range-projection-radius: int [2, 8] default 4 value 4 (Default)"
    );
    let dependents: Vec<usize> = (0..lines.len())
        .filter(|&i| lines[i] == "    used only with range-projection=true")
        .collect();
    assert_eq!(dependents.len(), 1, "{lines:#?}");
    assert!(
        dependents[0] > radius
            && lines[radius + 1..dependents[0]]
                .iter()
                .all(|l| l.starts_with("    ")),
        "the line sits under the radius: {lines:#?}"
    );

    let lines = report(&["--set", "range-projection=true"]);
    assert_eq!(
        lines[position(&lines, "  range-projection: ")],
        "  range-projection: bool default false value true (Explicit)"
    );

    let lines = report(&["--set", "range-projection-radius=6"]);
    assert_eq!(
        lines[position(&lines, "  range-projection-radius: ")],
        "  range-projection-radius: int [2, 8] default 4 value 6 (Explicit)"
    );
    assert_eq!(
        lines[position(&lines, "  range-projection: ")],
        "  range-projection: bool default false value false (Default)"
    );

    let output = bin()
        .args(["algorithms", "laplacian", "--json"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success(), "{output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    let params = json["algorithms"][0]["params"].as_array().expect("params");
    let entry = |id: &str| {
        params
            .iter()
            .find(|p| p["id"] == id)
            .unwrap_or_else(|| panic!("{id} in {params:?}"))
    };
    assert_eq!(
        entry("range-projection-radius")["enabled_by"],
        "range-projection"
    );
    assert!(entry("levels").get("enabled_by").is_none());
}
