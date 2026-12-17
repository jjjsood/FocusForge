// SPDX-License-Identifier: GPL-3.0-only

//! Process-level coverage of `focusforge-cli stack`: a successful run, every
//! rejection path, the Z-Map every project carries, the report's fields and
//! the library-versus-CLI agreement.
//!
//! Every test isolates `.scratch/` with its own per-process temp directory
//! and `.current_dir(dir)`: `stack`'s scratch tree is cwd-relative, so
//! concurrent test runs sharing one `target/` -- or two tests in the same
//! run under cargo's default parallel execution -- must never share a
//! working directory either. The working directory a spawned process runs
//! in is never a directory a test also feeds in as input, names as `-o`, or
//! enumerates; it holds only the test's own named children and `.scratch/`.
//!
//! Every rejection path below runs against `dummy-stack` (registered in this
//! crate's test binary through `crates/cli/Cargo.toml`'s `[dev-dependencies]`
//! feature, as `crates/cli/tests/it/algorithms_cmd.rs` documents) and costs
//! nothing; a parameter-parse rejection (`out_of_range_parameter_is_rejected`,
//! `refuses_levels_the_tile_geometry_cannot_plan`) is cheap too even though
//! it names `laplacian`, since it never reaches a tile read. Only
//! `laplacian_fixture_stack_matches_the_library_and_reports_its_run` pays
//! for a real `laplacian` fusion of `fixtures/mantis-64`: one run through the
//! binary, one in process as the library oracle.

use crate::common;
use std::path::{Path, PathBuf};

use focusforge_core::fuse::{FusionConsumer, FusionGeometry};
use focusforge_core::io::{Rect, TiffSpec, TiffStack, TiffWriter};
use focusforge_core::params::{self, ParamValues, StackContext};
use focusforge_core::project::container::Index;
use focusforge_core::registry;
use focusforge_core::tile::{TileScheduler, TileSchedulerOptions};

use common::{
    CliOutput, TmpDir, bin, export_both, export_composite, mantis_512_dir, partial_of, read_whole,
    tmp_dir,
};

fn run_cli_in(dir: &Path, args: &[&str]) -> CliOutput {
    common::run_in(&mut bin(), dir, args)
}

/// The one `laplacian` run driven through the built binary, `levels`
/// resolving through its `auto` hook.
///
/// The run itself writes a **project**; `output` and `zmap` are what one
/// `export` call then brings back out as files.
struct SharedRun {
    /// The `.ffp` the run wrote.
    #[allow(dead_code)]
    project: PathBuf,
    output: PathBuf,
    zmap: PathBuf,
    report: serde_json::Value,
    /// The run's own working directory, held so `output` and `zmap` stay
    /// on disk for as long as the value lives.
    #[allow(dead_code)]
    _cwd: TmpDir,
}

fn shared_laplacian_run() -> SharedRun {
    let cwd = tmp_dir("stack_cli_shared_laplacian");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let project = out_dir.join("mantis-64.ffp");
    let output = out_dir.join("out.tif");
    let zmap = out_dir.join("out-zmap.tif");
    let mut args = vec![
        "stack".to_string(),
        common::fixtures_dir()
            .join("mantis-64")
            .to_str()
            .unwrap()
            .to_string(),
        "-o".to_string(),
        out_dir.to_str().unwrap().to_string(),
        "--algorithm".to_string(),
        "laplacian".to_string(),
        "--json".to_string(),
        "--no-align".to_string(),
        "--no-crop".to_string(),
        "--set".to_string(),
        "equalize=false".to_string(),
    ];
    // Verifies CLI plumbing reproduces `library_oracle`'s in-process,
    // CPU-only call exactly, not GPU-vs-CPU numerics (that's the
    // whole-pipeline `parity_pipeline::*`'s job). Without `--cpu`,
    // `stack --algorithm laplacian` takes the GPU path on any adapter-equipped
    // machine, breaking this test's exact-byte equality via the ±1 LSB
    // GPU/CPU budget; the flag only exists when `gpu` is compiled in.
    if cfg!(feature = "gpu") {
        args.push("--cpu".to_string());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = run_cli_in(&cwd, &args);
    assert!(
        result.success,
        "shared laplacian run must succeed -- stderr: {}",
        result.stderr
    );
    let report: serde_json::Value =
        serde_json::from_str(&result.stdout).expect("--json must parse");

    // One `export` emits both payloads from the container the run wrote.
    let exported = run_cli_in(
        &cwd,
        &[
            "export",
            project.to_str().unwrap(),
            "-o",
            output.to_str().unwrap(),
            "--zmap",
            zmap.to_str().unwrap(),
        ],
    );
    assert!(
        exported.success,
        "export must succeed -- stderr: {}",
        exported.stderr
    );
    SharedRun {
        project,
        output,
        zmap,
        report,
        _cwd: cwd,
    }
}

/// `laplacian` driven directly through the library, at the exact geometry
/// the CLI runs at (`DEFAULT_TILE_SIZE` 512, resolved `levels` 4) -- the
/// oracle the CLI's own output is compared against.
struct OracleResult {
    composite: Vec<u16>,
    zmap: Vec<u16>,
}

fn library_oracle() -> OracleResult {
    let stack =
        TiffStack::open(common::fixtures_dir().join("mantis-64")).expect("mantis-64 must open");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let frame_count = stack.len();
    let stack_ctx = StackContext::new(frame_count, width, height, spp);

    let algo = registry::find_stack("laplacian").expect("laplacian must be registered");
    let resolved = params::resolve(algo.params(), &ParamValues::new(), &stack_ctx)
        .expect("resolve must succeed");
    let values = params::resolved_values(&resolved);
    let support = algo.tile_support(&values);

    // Both TIFFs are read into memory before `dir` drops.
    let dir = tmp_dir("stack_cli_oracle");
    let composite_path = dir.join("oracle.tif");
    let zmap_path = dir.join("oracle-zmap.tif");
    let mut options = TileSchedulerOptions::explicit_budget(dir.join("scratch"), 1 << 30);
    options.apply_support(support);
    options.tile_size = 512;
    let scheduler =
        TileScheduler::new(&stack, stack_ctx, spp, &options).expect("scheduler must build");
    let consumer = FusionConsumer::create(
        algo,
        values,
        &composite_path,
        Some(&zmap_path),
        FusionGeometry {
            width,
            height,
            samples_per_pixel: spp,
            frame_count: frame_count as u32,
            crop: None,
            description: None,
        },
    )
    .expect("consumer must create");
    scheduler.run(&consumer).expect("run must succeed");
    consumer.finish().expect("finish must succeed");

    let (composite, ..) = read_whole(&composite_path);
    let (zmap, ..) = read_whole(&zmap_path);
    OracleResult { composite, zmap }
}

/// The one real `laplacian` fusion of the fixture: the binary's project,
/// exported, equals the library oracle, and the run's report and files carry
/// what every run promises. Each block names the claim it checks.
#[test]
fn laplacian_fixture_stack_matches_the_library_and_reports_its_run() {
    let run = shared_laplacian_run();
    let oracle = library_oracle();

    // The exported composite is the fixture's size and leaves no partial.
    let (cli_composite, w, h, spp) = read_whole(&run.output);
    assert_eq!((w, h, spp), (64, 64, 3));
    assert!(
        !partial_of(&run.output).exists(),
        "no .partial may remain beside a successful output"
    );

    // The CLI reproduces the library's composite and Z-Map.
    assert_eq!(
        cli_composite, oracle.composite,
        "the CLI's `export -o` output must equal the library's fused composite"
    );
    let (cli_zmap, ..) = read_whole(&run.zmap);
    assert_eq!(
        cli_zmap, oracle.zmap,
        "the CLI Z-Map must equal a library run driven at the CLI's own geometry"
    );

    // A project carries its own Z-Map, and `export --zmap` produces it.
    assert!(
        run.zmap.exists(),
        "a project carries its own Z-Map, and `export --zmap` must produce it"
    );

    // `levels` was left to its `auto` hook.
    let params = run.report["params"].as_array().expect("params array");
    let levels = params
        .iter()
        .find(|p| p["id"] == "levels")
        .expect("levels param present");
    assert_eq!(levels["value"], 4, "report: {}", run.report);
    assert_eq!(levels["provenance"], "Auto", "report: {}", run.report);

    // `--set equalize=false` leaves the key present and null.
    assert!(
        run.report
            .get("equalization")
            .is_some_and(serde_json::Value::is_null),
        "the key is present and null"
    );
}

#[test]
fn unknown_algorithm_is_rejected_early() {
    let missing_dir = "/definitely/does/not/exist/xyz-stack-cli-unknown-algo";
    let cwd = tmp_dir("unknown_algorithm_is_rejected_early");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            missing_dir,
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "no-such-algorithm",
        ],
    );
    assert!(
        !out.success,
        "stdout: {} stderr: {}",
        out.stdout, out.stderr
    );
    assert!(
        out.stderr
            .contains("unknown algorithm \"no-such-algorithm\""),
        "stderr: {}",
        out.stderr
    );
    assert!(
        out.stderr.contains("known algorithms:"),
        "stderr: {}",
        out.stderr
    );
    assert!(
        !out.stderr.contains(missing_dir),
        "the missing directory must never be named -- the algorithm id is checked first: {}",
        out.stderr
    );
}

#[test]
fn unknown_parameter_key_is_rejected() {
    let missing_dir = "/definitely/does/not/exist/xyz-stack-cli-unknown-key";
    let cwd = tmp_dir("unknown_parameter_key_is_rejected");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            missing_dir,
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--set",
            "bogus=1",
        ],
    );
    assert!(
        !out.success,
        "stdout: {} stderr: {}",
        out.stdout, out.stderr
    );
    assert!(out.stderr.contains("bogus"), "stderr: {}", out.stderr);
    assert!(
        out.stderr.contains("threshold") && out.stderr.contains("mode"),
        "must name dummy-stack's declared keys: {}",
        out.stderr
    );
    assert!(!out.stderr.contains(missing_dir), "stderr: {}", out.stderr);
}

#[test]
fn out_of_range_parameter_is_rejected() {
    let missing_dir = "/definitely/does/not/exist/xyz-stack-cli-out-of-range";
    let cwd = tmp_dir("out_of_range_parameter_is_rejected");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let args = common::push_no_gpu(vec![
        "stack",
        missing_dir,
        "-o",
        out_dir.to_str().unwrap(),
        "--algorithm",
        "laplacian",
        "--set",
        "levels=999",
    ]);
    let out = run_cli_in(&cwd, &args);
    assert!(
        !out.success,
        "stdout: {} stderr: {}",
        out.stdout, out.stderr
    );
    assert!(out.stderr.contains("999"), "stderr: {}", out.stderr);
    assert!(out.stderr.contains('1'), "stderr: {}", out.stderr);
    assert!(out.stderr.contains("16"), "stderr: {}", out.stderr);
    assert!(!out.stderr.contains(missing_dir), "stderr: {}", out.stderr);
}

/// `levels=7` is in schema range (`[1, 16]`) but deeper than a 512 px tile
/// can plan (margin sized for 5): `laplacian::fuse` and the
/// scheduler's margin must agree, so this must reach
/// `TileError::NoInterior`, naming the tile size that would work, before
/// any tile is read.
#[test]
fn refuses_levels_the_tile_geometry_cannot_plan() {
    let cwd = tmp_dir("refuses_levels_the_tile_geometry_cannot_plan");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let input = mantis_512_dir();
    let output = out_dir.join("refuses_levels_the_tile_geometry_cannot_plan.tif");
    let zmap = out_dir.join("refuses_levels_the_tile_geometry_cannot_plan-zmap.tif");
    let args = common::push_no_gpu(vec![
        "stack",
        input.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "--algorithm",
        "laplacian",
        "--set",
        "levels=7",
        "--tile-size",
        "512",
        "--no-align",
        "--no-crop",
    ]);
    let out = run_cli_in(&cwd, &args);
    assert!(
        !out.success,
        "stdout: {} stderr: {}",
        out.stdout, out.stderr
    );
    assert!(
        out.stderr.contains("tile_size >= 2112"),
        "must read as advice naming the smallest workable tile size: {}",
        out.stderr
    );
    assert!(!output.exists(), "no composite may be created");
    assert!(!zmap.exists(), "no zmap may be created");
    assert!(!partial_of(&output).exists());
    assert!(!partial_of(&zmap).exists());
}

/// A run writes a project and its manifest and **no image at all**; the
/// project's Z-Map is one index per pixel.
#[test]
fn every_run_carries_a_zmap_and_writes_no_image() {
    let cwd = tmp_dir("writes_the_zmap_on_request_off");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let output = out_dir.join("mantis-512.ffp");
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
        ],
    );
    assert!(out.success, "stderr: {}", out.stderr);
    let mut entries: Vec<String> = std::fs::read_dir(&out_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec!["manifest.json".to_string(), "mantis-512.ffp".to_string()],
        "one project and its run manifest, nothing else -- no image, no partial: {entries:?}"
    );
    let (_, zmap) = export_both(&cwd, &output);
    let (_, zw, zh, zspp) = read_whole(&zmap);
    assert_eq!(
        (zw, zh, zspp),
        (512, 512, 1),
        "the map is one index per pixel"
    );
}

#[test]
fn refuses_empty_dir_and_unwritable_output() {
    let cwd = tmp_dir("refuses_empty_dir_and_unwritable_output");
    let empty_dir = cwd.join("empty");
    std::fs::create_dir_all(&empty_dir).unwrap();
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let output_a = out_dir.join("refuses_empty_dir_and_unwritable_output_a.tif");
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            empty_dir.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
        ],
    );
    assert!(!out.success, "an empty directory must be refused");
    assert!(!output_a.exists());

    let missing_dir = "/definitely/does/not/exist/xyz-stack-cli-unwritable-output";
    let bad_output = PathBuf::from("/definitely/does/not/exist/xyz-output-parent/out.tif");
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            missing_dir,
            "-o",
            bad_output.parent().unwrap().to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
        ],
    );
    assert!(
        !out.success,
        "stdout: {} stderr: {}",
        out.stdout, out.stderr
    );
    assert!(
        out.stderr.contains("xyz-output-parent"),
        "must name the output's missing parent, not the missing input directory: {}",
        out.stderr
    );
}

#[test]
fn report_contains_every_field() {
    let cwd = tmp_dir("report_contains_every_field");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
        ],
    );
    assert!(out.success, "stderr: {}", out.stderr);
    for needle in [
        "8 frames",
        "512x512",
        "dummy-stack",
        "Dummy Stack (test-only)",
        "threshold",
        "mode",
        "tile_size=",
        "levels=",
        "margin=",
        "tiles=",
        "in_flight_limit=",
        "max_bytes_in_flight=",
        "budget=",
        "backed_off=",
        "wrote:",
        "wall:",
        "stages:",
    ] {
        assert!(
            out.stdout.contains(needle),
            "missing {needle:?} in: {}",
            out.stdout
        );
    }
}

#[test]
fn algo_is_required() {
    let missing_dir = "/definitely/does/not/exist/xyz-stack-cli-algo-required";
    let cwd = tmp_dir("algo_is_required");
    let output = cwd.join("algo_is_required.tif");
    let out = run_cli_in(
        &cwd,
        &["stack", missing_dir, "-o", output.to_str().unwrap()],
    );
    assert!(
        !out.success,
        "stdout: {} stderr: {}",
        out.stdout, out.stderr
    );
    assert_eq!(
        out.code,
        Some(1),
        "our own refusal exits 1, never clap's own usage error (exit 2): stderr: {}",
        out.stderr
    );
    assert!(
        out.stderr.contains("--algorithm is required"),
        "stderr: {}",
        out.stderr
    );
    assert!(out.stderr.contains("dummy-stack"), "stderr: {}", out.stderr);
    assert!(!out.stderr.contains(missing_dir), "stderr: {}", out.stderr);
}

#[test]
fn working_space_names_the_encoding_of_a_tiff_stack() {
    let cwd = tmp_dir("working_space");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let mantis_64 = common::fixtures_dir().join("mantis-64");
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            mantis_64.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--json",
            "--no-align",
            "--no-crop",
        ],
    );
    assert!(out.success, "stderr: {}", out.stderr);
    let report: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid JSON");
    assert_eq!(report["working_space"], "encoded-unknown-transfer");
}

#[test]
fn report_json_has_every_field() {
    let cwd = tmp_dir("report_json_has_every_field");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--json",
            "--no-align",
            "--no-crop",
        ],
    );
    assert!(out.success, "stderr: {}", out.stderr);
    let report: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid JSON");
    for key in [
        "input",
        "frame_count",
        "frames",
        "width",
        "height",
        "samples_per_pixel",
        "working_space",
        "algorithm",
        "display_name",
        "params",
        "tile_size",
        "tile_size_source",
        "levels",
        "margin",
        "tiles",
        "frame_tiles_read",
        "in_flight_limit",
        "in_flight_bound",
        "page_cache_bytes_per_tile",
        "peak_in_flight",
        "max_bytes_in_flight",
        "accounted_bytes_in_flight",
        "budget_provenance",
        "backed_off",
        "outputs",
        "wall_seconds",
        "stages",
        "align_workers",
        "peak_align_workers",
        "align_accounted_bytes",
        "device_peak_in_flight",
        "gpu_fallback",
    ] {
        assert!(report.get(key).is_some(), "missing key {key:?} in {report}");
    }
    // `dummy-stack` never resolves a backend, so this is the CPU half of the
    // check even on a `gpu` build: both fields must be exactly `null`.
    for key in ["device_peak_in_flight", "gpu_fallback"] {
        assert_eq!(report[key], serde_json::Value::Null, "report: {report}");
    }
    let params = report["params"].as_array().expect("params array");
    assert!(!params.is_empty());
    for p in params {
        for key in ["id", "value", "provenance"] {
            assert!(p.get(key).is_some(), "missing key {key:?} in param {p}");
        }
    }
}

/// Every entered stage reports a number, `warp_write` is `null`
/// (`stack` never enters it), a computed alignment reports its worker
/// counts, and the human-text report carries the same breakdown on a
/// `stages:` line. `dummy-align` is a trivial fixed-point
/// algorithm that converges immediately, so this pays nothing for a real
/// ECC solve.
#[test]
fn stage_timings_are_reported_for_every_entered_stage() {
    let cwd = tmp_dir("stage_timings_every_entered_stage");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            common::fixtures_dir().join("mantis-64").to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--align-algorithm",
            "dummy-align",
            "--no-crop",
            "--no-cache",
            "--json",
        ],
    );
    assert!(out.success, "stderr: {}", out.stderr);
    let report: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid JSON");
    let stages = &report["stages"];
    for key in ["setup", "align", "fuse", "finalize"] {
        assert!(
            stages[key].is_number(),
            "stages.{key} must be a number for an entered stage: {report}"
        );
    }
    assert_eq!(
        stages["warp_write"],
        serde_json::Value::Null,
        "stack never enters warp_write: {report}"
    );
    assert_eq!(
        stages["develop"],
        serde_json::Value::Null,
        "a TIFF stack never enters the develop pass: {report}"
    );
    assert_eq!(
        report["align_source"], "computed",
        "a fresh alignment must report align_source=\"computed\": {report}"
    );
    for key in ["align_workers", "peak_align_workers"] {
        assert!(
            report[key].is_number(),
            "[align workers] {key} must be a number when align_source == \"computed\": {report}"
        );
    }

    let human_out_dir = cwd.join("out_human");
    std::fs::create_dir_all(&human_out_dir).unwrap();
    let human = run_cli_in(
        &cwd,
        &[
            "stack",
            common::fixtures_dir().join("mantis-64").to_str().unwrap(),
            "-o",
            human_out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--align-algorithm",
            "dummy-align",
            "--no-crop",
            "--no-cache",
        ],
    );
    assert!(human.success, "stderr: {}", human.stderr);
    assert!(
        human.stdout.contains("stages:"),
        "human report must carry a stages: line: {}",
        human.stdout
    );
    assert!(
        human.stdout.contains("finalize="),
        "human report must name each entered stage: {}",
        human.stdout
    );
}

#[test]
fn tiff_stack_json_reports_no_page_cache_working_set() {
    let cwd = tmp_dir("tiff_no_page_cache_working_set");
    let frames = common::fixtures_dir().join("mantis-64").join("frames");
    let json = |name: &str, extra: &[&str]| -> serde_json::Value {
        let output = cwd.join(name);
        std::fs::create_dir(&output).unwrap();
        let mut args = vec![
            "stack",
            frames.to_str().unwrap(),
            "-o",
            output.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--json",
            "--no-align",
            "--no-crop",
        ];
        args.extend(extra);
        let out = run_cli_in(&cwd, &args);
        assert!(out.success, "stderr: {}", out.stderr);
        serde_json::from_str(&out.stdout).expect("--json must parse")
    };

    let stacked = json("run", &[]);
    let dry = json("dry", &["--dry-run"]);
    assert!(stacked["page_cache_bytes_per_tile"].is_null(), "{stacked}");
    assert!(stacked["band_columns"].is_null(), "{stacked}");
    assert!(dry["page_cache_bytes_per_tile"].is_null(), "{dry}");

    // One byte under a tile's accounted bytes: the budget cannot hold a tile,
    // so the limit floors at 1 and the budget is what set it.
    let limit = stacked["in_flight_limit"].as_u64().expect("limit");
    let per_tile = stacked["accounted_bytes_in_flight"]
        .as_u64()
        .expect("bytes")
        / limit;
    let ceiling = (per_tile - 1).to_string();
    for (what, extra) in [("run", vec![]), ("dry run", vec!["--dry-run"])] {
        let mut extra = extra;
        extra.extend(["--max-host-memory", &ceiling]);
        let report = json(&format!("tight-{}", what.replace(' ', "-")), &extra);
        assert_eq!(report["in_flight_limit"], 1, "{what}: {report}");
        assert_eq!(report["in_flight_bound"], "host_budget", "{what}: {report}");
        assert!(report["page_cache_bytes_per_tile"].is_null(), "{what}");
    }
}

#[test]
fn max_host_memory_lowers_never_raises_and_does_not_move_pixels() {
    let cwd = tmp_dir("max_host_memory_ceiling");
    let baseline_dir = cwd.join("baseline");
    let capped_dir = cwd.join("capped");
    let uncapped_dir = cwd.join("uncapped");
    std::fs::create_dir_all(&baseline_dir).unwrap();
    std::fs::create_dir_all(&capped_dir).unwrap();
    std::fs::create_dir_all(&uncapped_dir).unwrap();

    // `stack` writes a project into the directory `-o` names, not a bare
    // image, so each run gets its own output directory and
    // the pixels are compared through `export_both` below.
    let common_args = |output_dir: &Path| {
        vec![
            "stack".to_string(),
            mantis_512_dir().to_str().unwrap().to_string(),
            "-o".to_string(),
            output_dir.to_str().unwrap().to_string(),
            "--algorithm".to_string(),
            "dummy-stack".to_string(),
            "--json".to_string(),
            "--no-align".to_string(),
            "--no-crop".to_string(),
        ]
    };

    let baseline_args = common_args(&baseline_dir);
    let baseline_args: Vec<&str> = baseline_args.iter().map(String::as_str).collect();
    let baseline = run_cli_in(&cwd, &baseline_args);
    assert!(baseline.success, "stderr: {}", baseline.stderr);

    let mut capped_args = common_args(&capped_dir);
    capped_args.push("--max-host-memory".to_string());
    capped_args.push("4MiB".to_string());
    let capped_args: Vec<&str> = capped_args.iter().map(String::as_str).collect();
    let capped = run_cli_in(&cwd, &capped_args);
    assert!(capped.success, "stderr: {}", capped.stderr);
    let capped_report: serde_json::Value =
        serde_json::from_str(&capped.stdout).expect("--json must parse");
    assert_eq!(capped_report["max_bytes_in_flight"], 4_194_304);
    assert!(
        capped_report["accounted_bytes_in_flight"]
            .as_u64()
            .is_some_and(|bytes| bytes > 0),
        "the scheduler's accounted bytes must be reported: {capped_report}"
    );
    assert_eq!(capped_report["budget_provenance"], "Explicit");

    let mut uncapped_args = common_args(&uncapped_dir);
    uncapped_args.push("--max-host-memory".to_string());
    uncapped_args.push("1TiB".to_string());
    let uncapped_args: Vec<&str> = uncapped_args.iter().map(String::as_str).collect();
    let uncapped = run_cli_in(&cwd, &uncapped_args);
    assert!(uncapped.success, "stderr: {}", uncapped.stderr);
    let uncapped_report: serde_json::Value =
        serde_json::from_str(&uncapped.stdout).expect("--json must parse");
    // Budgets are not compared across processes: live host memory moves by
    // hundreds of MB between launches. A ceiling that did not bite leaves the
    // provenance non-`Explicit` and the budget far below the 1 TiB ceiling.
    assert_ne!(
        uncapped_report["budget_provenance"], "Explicit",
        "a ceiling above the adaptive result must not turn the budget explicit"
    );
    let uncapped_bytes_in_flight = uncapped_report["max_bytes_in_flight"]
        .as_u64()
        .expect("max_bytes_in_flight must be a number");
    assert!(
        uncapped_bytes_in_flight < (1u64 << 40),
        "a 1TiB ceiling must not itself become the reported budget: {uncapped_bytes_in_flight}"
    );

    let (baseline_composite, _) = export_both(&cwd, &baseline_dir.join("mantis-512.ffp"));
    let (capped_composite, _) = export_both(&cwd, &capped_dir.join("mantis-512.ffp"));
    let (uncapped_composite, _) = export_both(&cwd, &uncapped_dir.join("mantis-512.ffp"));
    let baseline_bytes = std::fs::read(&baseline_composite).expect("baseline output must exist");
    let capped_bytes = std::fs::read(&capped_composite).expect("capped output must exist");
    let uncapped_bytes = std::fs::read(&uncapped_composite).expect("uncapped output must exist");
    assert_eq!(
        baseline_bytes, capped_bytes,
        "lowering the budget must not move a single pixel"
    );
    assert_eq!(
        baseline_bytes, uncapped_bytes,
        "a ceiling above the adaptive result must not move a single pixel"
    );
}

/// The accounting identity: the non-null stages sum to `wall_seconds`
/// exactly (up to `f64` addition rounding), because the spans are
/// contiguous, disjoint, and share the run's own clock.
#[test]
fn stage_timings_account_for_the_wall_clock() {
    let cwd = tmp_dir("stage_timings_account_for_wall_clock");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--align-algorithm",
            "dummy-align",
            "--no-crop",
            "--json",
        ],
    );
    assert!(out.success, "stderr: {}", out.stderr);
    let report: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid JSON");
    let stages = &report["stages"];
    let sum: f64 = [
        "setup",
        "develop",
        "align",
        "fuse",
        "finalize",
        "warp_write",
    ]
    .iter()
    .filter_map(|key| stages[key].as_f64())
    .sum();
    let wall = report["wall_seconds"].as_f64().expect("wall_seconds");
    assert!(
        (sum - wall).abs() <= 1e-6,
        "stage sum {sum} must equal wall_seconds {wall}: {report}"
    );
}

/// `--no-align` never enters the align stage at all: `null`, not `0.0`, and
/// `align_source` names the skip.
#[test]
fn stage_timings_mark_a_skipped_align_as_not_entered() {
    let cwd = tmp_dir("stage_timings_skipped_align");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--json",
        ],
    );
    assert!(out.success, "stderr: {}", out.stderr);
    let report: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid JSON");
    assert_eq!(
        report["stages"]["align"],
        serde_json::Value::Null,
        "no unit of alignment work ran: {report}"
    );
    assert_eq!(
        report["align_source"], "skipped",
        "must name the skip rather than leave the null unexplained: {report}"
    );
}

/// The `align` project value switches alignment off exactly like `--no-align`.
#[test]
fn set_align_false_skips_the_align_stage() {
    let cwd = tmp_dir("set_align_false");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--set",
            "align=false",
            "--no-crop",
            "--json",
        ],
    );
    assert!(out.success, "stderr: {}", out.stderr);
    let report: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid JSON");
    assert_eq!(report["align_source"], "skipped", "{report}");
}

/// `align_workers`/`peak_align_workers` are null under `--no-align`: a run
/// never earns a worker count it did not spend. The computed side is
/// `stage_timings_are_reported_for_every_entered_stage`.
#[test]
fn align_worker_fields_follow_align_source() {
    let cwd = tmp_dir("align_worker_fields_follow_align_source");
    let skipped_out_dir = cwd.join("out_skipped");
    std::fs::create_dir_all(&skipped_out_dir).unwrap();
    let skipped = run_cli_in(
        &cwd,
        &[
            "stack",
            common::fixtures_dir().join("mantis-64").to_str().unwrap(),
            "-o",
            skipped_out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--json",
        ],
    );
    assert!(skipped.success, "stderr: {}", skipped.stderr);
    let report: serde_json::Value = serde_json::from_str(&skipped.stdout).expect("valid JSON");
    assert_eq!(report["align_source"], "skipped");
    for key in ["align_workers", "peak_align_workers"] {
        assert_eq!(
            report[key],
            serde_json::Value::Null,
            "{key} must be null under --no-align: {report}"
        );
    }
}

/// The instrumentation does not perturb the output: two runs of the same
/// fixture and parameters produce byte-identical composites.
#[test]
fn stage_timings_do_not_change_the_output() {
    let cwd = tmp_dir("stage_timings_do_not_change_the_output");
    let out_a = cwd.join("a");
    let out_b = cwd.join("b");
    for out in [&out_a, &out_b] {
        std::fs::create_dir_all(out).unwrap();
    }
    let args = |out: &Path| {
        vec![
            "stack".to_string(),
            mantis_512_dir().to_str().unwrap().to_string(),
            "-o".to_string(),
            out.to_str().unwrap().to_string(),
            "--algorithm".to_string(),
            "dummy-stack".to_string(),
            "--no-align".to_string(),
            "--no-crop".to_string(),
            "--json".to_string(),
        ]
    };
    let a_args = args(&out_a);
    let b_args = args(&out_b);
    let a = run_cli_in(&cwd, &a_args.iter().map(String::as_str).collect::<Vec<_>>());
    assert!(a.success, "stderr: {}", a.stderr);
    let b = run_cli_in(&cwd, &b_args.iter().map(String::as_str).collect::<Vec<_>>());
    assert!(b.success, "stderr: {}", b.stderr);

    let (a_composite, _) = export_both(&cwd, &out_a.join("mantis-512.ffp"));
    let (b_composite, _) = export_both(&cwd, &out_b.join("mantis-512.ffp"));
    assert_eq!(
        std::fs::read(&a_composite).unwrap(),
        std::fs::read(&b_composite).unwrap(),
        "stage timing must not perturb the composite the run writes"
    );
}

/// A **failed seal** leaves neither a project at the named path nor a
/// `.partial` beside it, and removes its staging directory.
///
/// A read-only `-o` directory passes the checks before the run (it *is*
/// a directory), lets fusion finish, and only fails when sealing tries
/// to create the container's `.partial`.
#[cfg(unix)]
#[test]
fn failed_seal_leaves_no_output() {
    let Some(out_dir) = common::readonly_dir("failed_seal_leaves_no_output", 0o555, |_| {}) else {
        return;
    };
    let cwd = tmp_dir("failed_seal_leaves_no_output");
    let output = out_dir.join("mantis-512.ffp");

    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
        ],
    );

    assert!(
        !out.success,
        "stdout: {} stderr: {}",
        out.stdout, out.stderr
    );
    assert!(!output.exists(), "no project may survive a failed seal");
    assert!(
        !partial_of(&output).exists(),
        "no .partial may survive a failed seal"
    );
    assert!(
        std::fs::read_dir(&*out_dir).unwrap().next().is_none(),
        "the failed seal left something behind in the output directory"
    );
}

#[test]
fn refuses_a_non_uniform_frame_set() {
    // `reference.tif` and `reference-MM-rps8.tif` are pixel-identical and
    // differ only in byte order and RowsPerStrip -- exactly the two fields
    // `check_uniform` deliberately does not compare (crates/core/src/io/tiff/
    // stack.rs). A genuine mismatch needs a frame that differs in a field
    // the check does cover, so this writes one at a different resolution
    // rather than reusing that pair.
    let mantis_64 = common::fixtures_dir().join("mantis-64");
    let cwd = tmp_dir("refuses_a_non_uniform_frame_set");
    let frames = cwd.join("frames");
    std::fs::create_dir_all(&frames).unwrap();
    std::fs::copy(
        mantis_64.join("reference.tif"),
        frames.join("reference.tif"),
    )
    .unwrap();

    let outlier = frames.join("outlier.tif");
    let mut writer = TiffWriter::create(
        &outlier,
        TiffSpec {
            width: 32,
            height: 32,
            samples_per_pixel: 3,
            description: None,
        },
    )
    .expect("outlier writer must create");
    writer
        .write_tile(Rect::new(0, 0, 32, 32), &vec![0u16; 32 * 32 * 3])
        .expect("outlier writer must accept its one tile");
    writer.finish().expect("outlier writer must finish");

    let output = frames.join("mantis-512.ffp");
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            frames.to_str().unwrap(),
            "-o",
            frames.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
        ],
    );
    assert!(
        !out.success,
        "stdout: {} stderr: {}",
        out.stdout, out.stderr
    );
    assert!(
        out.stderr.contains("outlier.tif"),
        "must name the outlier: {}",
        out.stderr
    );
    assert!(!output.exists());
}

/// `reference.tif` (RowsPerStrip=1, II) and `reference-MM-rps8.tif`
/// (RowsPerStrip=8, MM) are pixel-identical; `stack` accepts the mixed set
/// and its composite matches two copies of `reference.tif` alone. Neither
/// fixture carries capture-time metadata, so both land in one group.
#[test]
fn mixed_byte_order_and_rows_per_strip() {
    let mantis_64 = common::fixtures_dir().join("mantis-64");
    let cwd = tmp_dir("mixed_byte_order_and_rows_per_strip");

    let mixed_dir = cwd.join("mixed");
    std::fs::create_dir_all(&mixed_dir).unwrap();
    std::fs::copy(
        mantis_64.join("reference.tif"),
        mixed_dir.join("reference.tif"),
    )
    .unwrap();
    std::fs::copy(
        mantis_64.join("reference-MM-rps8.tif"),
        mixed_dir.join("reference-MM-rps8.tif"),
    )
    .unwrap();

    let baseline_dir = cwd.join("baseline");
    std::fs::create_dir_all(&baseline_dir).unwrap();
    std::fs::copy(
        mantis_64.join("reference.tif"),
        baseline_dir.join("reference-a.tif"),
    )
    .unwrap();
    std::fs::copy(
        mantis_64.join("reference.tif"),
        baseline_dir.join("reference-b.tif"),
    )
    .unwrap();

    let find_project = |dir: &Path| -> PathBuf {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "ffp"))
            .expect("stack must write exactly one project")
    };

    let mixed_out = run_cli_in(
        &cwd,
        &[
            "stack",
            mixed_dir.to_str().unwrap(),
            "-o",
            mixed_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
        ],
    );
    assert!(
        mixed_out.success,
        "stdout: {} stderr: {}",
        mixed_out.stdout, mixed_out.stderr
    );

    let baseline_out = run_cli_in(
        &cwd,
        &[
            "stack",
            baseline_dir.to_str().unwrap(),
            "-o",
            baseline_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
        ],
    );
    assert!(
        baseline_out.success,
        "stdout: {} stderr: {}",
        baseline_out.stdout, baseline_out.stderr
    );

    let mixed_project = find_project(&mixed_dir);
    let baseline_project = find_project(&baseline_dir);
    let (mixed_composite, _) = export_both(&cwd, &mixed_project);
    let (baseline_composite, _) = export_both(&cwd, &baseline_project);
    let (mixed_samples, mw, mh, mspp) = read_whole(&mixed_composite);
    let (baseline_samples, bw, bh, bspp) = read_whole(&baseline_composite);

    assert_eq!((mw, mh, mspp), (bw, bh, bspp));
    assert_eq!(
        mixed_samples, baseline_samples,
        "mixed byte order/RowsPerStrip must not change the composite"
    );
}

/// `stack` computes transforms and warps frame tiles through them before
/// fusing: an aligned run must produce a different composite than the
/// unaligned one. `--align-algorithm dummy-align` is explicit because this
/// test binary registers two alignment algorithms, so a bare default would
/// hit the "more than one alignment algorithm" refusal. `dummy-stack` emits
/// frame 0, which `dummy-align` shifts away from the reference.
#[test]
fn stack_aligns_before_fusing() {
    let cwd = tmp_dir("stack_aligns_before_fusing");
    let unaligned_dir = cwd.join("unaligned");
    let aligned_dir = cwd.join("aligned");
    std::fs::create_dir_all(&unaligned_dir).unwrap();
    std::fs::create_dir_all(&aligned_dir).unwrap();
    let unaligned = unaligned_dir.join("mantis-64.ffp");
    let aligned = aligned_dir.join("mantis-64.ffp");

    let out_a = run_cli_in(
        &cwd,
        &[
            "stack",
            common::fixtures_dir().join("mantis-64").to_str().unwrap(),
            "-o",
            unaligned_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
        ],
    );
    assert!(out_a.success, "stderr: {}", out_a.stderr);

    let out_b = run_cli_in(
        &cwd,
        &[
            "stack",
            common::fixtures_dir().join("mantis-64").to_str().unwrap(),
            "-o",
            aligned_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--align-algorithm",
            "dummy-align",
            "--no-crop",
        ],
    );
    assert!(out_b.success, "stderr: {}", out_b.stderr);

    let (unaligned_composite, _) = export_both(&cwd, &unaligned);
    let (aligned_composite, _) = export_both(&cwd, &aligned);
    let (unaligned_samples, ..) = read_whole(&unaligned_composite);
    let (aligned_samples, ..) = read_whole(&aligned_composite);
    assert_ne!(
        unaligned_samples, aligned_samples,
        "an aligned run must differ from the unaligned one"
    );
}

/// A diverged registration falls back to identity, and the fallback is a
/// recorded fact: the lax run still writes a project, a rerun reads the same
/// facts back from the stage cache and warns once per run, and `--strict`
/// refuses the stack naming the frame file. `dummy-align` fails frame 0.
#[test]
fn registration_fallback_is_recorded_cached_and_refused_under_strict() {
    const FALLBACK_WARNING: &str = "failed to register and fell back to identity";
    let cwd = tmp_dir("registration_fallback_is_recorded");
    let frames = common::fixtures_dir().join("mantis-64");
    let first_dir = cwd.join("first");
    let cached_dir = cwd.join("cached");
    let text_dir = cwd.join("text");
    let strict_dir = cwd.join("strict");
    for dir in [&first_dir, &cached_dir, &text_dir, &strict_dir] {
        std::fs::create_dir(dir).unwrap();
    }
    let base = [
        "stack",
        frames.to_str().unwrap(),
        "--algorithm",
        "dummy-stack",
        "--align-algorithm",
        "dummy-align",
        "--align-set",
        "fail-frame=0",
    ];

    // Lax: frame 0 is the one recorded fallback, and the project is written.
    let mut first = base.to_vec();
    first.extend(["-o", first_dir.to_str().unwrap(), "--json"]);
    let first = run_cli_in(&cwd, &first);
    assert!(first.success, "stderr: {}", first.stderr);
    assert!(first.stderr.contains(FALLBACK_WARNING), "{}", first.stderr);
    let first_report: serde_json::Value = serde_json::from_str(&first.stdout).unwrap();
    assert_eq!(first_report["align_source"], "computed", "{first_report}");
    assert_eq!(first_report["align"]["failure_policy"], "lax");
    assert_eq!(first_report["align"]["failure_count"], 1);
    let fallback_frames: Vec<u64> = first_report["align"]["alignments"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["fallback"] == true)
        .map(|entry| entry["frame"].as_u64().unwrap())
        .collect();
    assert_eq!(fallback_frames, [0], "{first_report}");
    assert!(first_dir.join("mantis-64.ffp").exists());

    // Cached rerun: same facts, one warning.
    let mut cached = base.to_vec();
    cached.extend(["-o", cached_dir.to_str().unwrap(), "--json"]);
    let cached = run_cli_in(&cwd, &cached);
    assert!(cached.success, "stderr: {}", cached.stderr);
    let cached_report: serde_json::Value = serde_json::from_str(&cached.stdout).unwrap();
    assert_eq!(cached_report["align_source"], "cached", "{cached_report}");
    assert_eq!(
        cached_report["align"]["failure_count"],
        first_report["align"]["failure_count"]
    );
    assert_eq!(
        cached_report["align"]["alignments"],
        first_report["align"]["alignments"]
    );
    assert_eq!(
        cached.stderr.matches(FALLBACK_WARNING).count(),
        1,
        "stderr: {}",
        cached.stderr
    );
    assert!(cached_dir.join("mantis-64.ffp").exists());

    // Text report: one warning, and the report names the algorithm.
    let mut text = base.to_vec();
    text.extend(["-o", text_dir.to_str().unwrap()]);
    let text = run_cli_in(&cwd, &text);
    assert!(text.success, "stderr: {}", text.stderr);
    assert_eq!(
        text.stderr.matches(FALLBACK_WARNING).count(),
        1,
        "stderr: {}",
        text.stderr
    );
    assert!(
        text.stdout.contains("dummy-stack"),
        "stdout: {}",
        text.stdout
    );
    assert!(text_dir.join("mantis-64.ffp").exists());

    // Strict: the same recorded fallback is refused by frame file.
    let mut strict = base.to_vec();
    strict.extend(["-o", strict_dir.to_str().unwrap(), "--strict"]);
    let strict = run_cli_in(&cwd, &strict);
    assert_eq!(strict.code, Some(1), "stderr: {}", strict.stderr);
    assert!(
        strict.stderr.contains("00.tif"),
        "stderr: {}",
        strict.stderr
    );
    assert!(!strict_dir.join("mantis-64.ffp").exists());
}

/// The auto-crop is applied to `stack`'s output by default: composite and
/// Z-Map are both declared at the crop rect's dimensions, and the rect
/// matches what `align --json` reports for the same stack.
#[test]
fn stack_output_carries_the_auto_crop() {
    let cwd = tmp_dir("stack_output_carries_the_auto_crop");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let project = out_dir.join("mantis-512.ffp");
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--align-algorithm",
            "dummy-align",
            "--json",
        ],
    );
    assert!(out.success, "stderr: {}", out.stderr);
    let report: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid JSON");
    let crop = report["crop"]
        .as_object()
        .expect("crop object present when aligned");

    let (output, zmap) = export_both(&cwd, &project);
    let (_, cw, ch, _) = read_whole(&output);
    assert_eq!(cw as u64, crop["width"].as_u64().unwrap());
    assert_eq!(ch as u64, crop["height"].as_u64().unwrap());

    let (_, zw, zh, _) = read_whole(&zmap);
    assert_eq!(
        (zw, zh),
        (cw, ch),
        "the Z-Map must be declared at the crop rect's dimensions too"
    );

    let align_out = run_cli_in(
        &cwd,
        &[
            "align",
            mantis_512_dir().to_str().unwrap(),
            "--algorithm",
            "dummy-align",
            "--json",
        ],
    );
    assert!(align_out.success, "stderr: {}", align_out.stderr);
    let align_report: serde_json::Value =
        serde_json::from_str(&align_out.stdout).expect("valid JSON");
    assert_eq!(
        report["crop"], align_report["crop"],
        "stack's crop must match align's crop for the same stack"
    );
}

/// `-o` naming an existing **file** -- an input frame being the sharpest
/// case -- is refused by name, before the input directory is read.
#[test]
fn refuses_an_output_path_that_is_an_existing_file() {
    let cwd = tmp_dir("refuses_an_output_path_that_is_an_existing_file");
    let frame = mantis_512_dir().join("frames").join("00.tif");

    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            frame.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
        ],
    );
    assert!(
        !out.success,
        "stdout: {} stderr: {}",
        out.stdout, out.stderr
    );
    assert_eq!(out.code, Some(1), "never clap's exit 2");
    assert!(
        out.stderr.contains("existing directory"),
        "stderr: {}",
        out.stderr
    );
    assert!(
        out.stderr.contains("focusforge-cli export"),
        "a `.tif` -o path must name the replacement: {}",
        out.stderr
    );
    assert!(
        frame.metadata().unwrap().len() > 0,
        "the refusal must not have touched the frame"
    );
}

// ---------------------------------------------------------------------
// Brightness equalization (project parameters, method defaults and `--set`).
// ---------------------------------------------------------------------

/// An `algo` stack of `input`, unaligned and uncropped, reported as JSON,
/// with `extra` arguments appended.
fn equalization_run(label: &str, input: &Path, algo: &str, extra: &[&str]) -> serde_json::Value {
    let cwd = tmp_dir(label);
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut args = vec![
        "stack",
        input.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "--algorithm",
        algo,
        "--json",
        "--no-align",
        "--no-crop",
    ];
    args.extend_from_slice(extra);
    let out = run_cli_in(&cwd, &common::push_no_gpu(args));
    assert!(out.success, "stderr: {}", out.stderr);
    serde_json::from_str(&out.stdout).expect("--json must parse")
}

#[test]
fn equalize_set_enables_it_and_reports_every_frames_gain() {
    let report = equalization_run(
        "stack_cli_equalize_set",
        &mantis_512_dir(),
        "weighted-average",
        &["--set", "equalize=true"],
    );
    let eq = &report["equalization"];
    assert_eq!(eq["max_gain"], 1.25);
    assert_eq!(eq["target_stops"], 0.0);
    let (neutral, target) = (
        eq["neutral"].as_f64().unwrap(),
        eq["target"].as_f64().unwrap(),
    );
    assert!(neutral > 0.0 && (neutral - target).abs() < 1e-9, "{eq}");
    let frames = eq["frames"].as_array().expect("one entry per frame");
    assert_eq!(
        frames.len(),
        report["frame_count"].as_u64().unwrap() as usize
    );
    for frame in frames {
        for key in [
            "mean",
            "estimated",
            "applied",
            "gain",
            "clamped",
            "black",
            "clipped_samples",
            "output_mean",
            "residual",
        ] {
            assert!(frame.get(key).is_some(), "{key} in {frame}");
        }
        assert_eq!(frame["clamped"], false, "{frame}");
        assert_eq!(frame["black"], false, "{frame}");
        let applied = frame["applied"].as_f64().unwrap();
        assert!((0.9..1.1).contains(&applied), "{frame}");
        let residual = frame["residual"].as_f64().unwrap();
        assert!(
            residual.abs() <= 1.0 || frame["clipped_samples"] != 0,
            "{frame}"
        );
    }
}

#[test]
fn equalize_preset_key_enables_it_and_write_preset_writes_it_back() {
    let cwd = tmp_dir("stack_cli_equalize_preset");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let written = cwd.join("written.toml");
    let dry = run_cli_in(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "weighted-average",
            "--dry-run",
            "--set",
            "equalize=true",
            "--set",
            "equalize-max-gain=1.5",
            "--write-preset",
            written.to_str().unwrap(),
        ],
    );
    assert!(dry.success, "stderr: {}", dry.stderr);
    let text = std::fs::read_to_string(&written).expect("the preset is written");
    assert!(text.contains("equalize = true"), "{text}");
    assert!(text.contains("equalize-max-gain = 1.5"), "{text}");

    let report = equalization_run(
        "stack_cli_equalize_preset_run",
        &mantis_512_dir(),
        "weighted-average",
        &["--preset", written.to_str().unwrap()],
    );
    assert_eq!(report["equalization"]["max_gain"], 1.5);
}

/// A stack without `--set equalize=…` reports no equalization. Every method's
/// default is proven in the project schema, so one method is enough here.
#[test]
fn equalization_is_off_by_default() {
    let report = equalization_run(
        "stack_cli_equalize_default",
        &mantis_512_dir(),
        "weighted-average",
        &[],
    );
    assert!(report["equalization"].is_null(), "{report}");
}

/// A preset written by a run reproduces that run's equalization, whether it
/// followed the method's default (nothing is written) or overrode it.
#[test]
fn a_written_preset_reproduces_the_focus_map_equalization_choice() {
    let cwd = tmp_dir("stack_cli_equalize_preset_focus_map");
    let input = common::fixtures_dir().join("mantis-64");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    for (name, extra, equalized) in [
        ("default", vec![], false),
        ("on", vec!["--set", "equalize=true"], true),
    ] {
        let written = cwd.join(format!("{name}.toml"));
        let mut args = vec![
            "stack",
            input.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "depth-map",
            "--dry-run",
            "--write-preset",
            written.to_str().unwrap(),
        ];
        args.extend(extra);
        let dry = run_cli_in(&cwd, &args);
        assert!(dry.success, "{name}: stderr: {}", dry.stderr);
        let text = std::fs::read_to_string(&written).expect("the preset is written");
        assert_eq!(
            text.contains("equalize = true"),
            equalized,
            "{name}: {text}"
        );

        let report = equalization_run(
            &format!("stack_cli_equalize_preset_focus_map_{name}"),
            &input,
            "depth-map",
            &["--preset", written.to_str().unwrap()],
        );
        assert_eq!(
            report["equalization"].is_null(),
            !equalized,
            "{name}: {report}"
        );
    }
}

#[test]
fn equalize_settings_out_of_range_or_of_the_wrong_kind_are_refused_before_any_frame_is_read() {
    let missing_dir = "/definitely/does/not/exist/xyz-stack-cli-equalize";
    let cwd = tmp_dir("stack_cli_equalize_refused");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    for (setting, names) in [
        ("equalize-max-gain=3", ["equalize-max-gain", "3", "2"]),
        ("equalize=maybe", ["equalize", "maybe", "bool"]),
        ("equalize-target=0.6", ["equalize-target", "0.6", "0.5"]),
        (
            "equalize-target=-0.51",
            ["equalize-target", "-0.51", "-0.5"],
        ),
        (
            "equalize-target=NaN",
            ["equalize-target", "NaN", "equalize-target"],
        ),
        (
            "equalize-target=inf",
            ["equalize-target", "inf", "equalize-target"],
        ),
        (
            "equalize-target=bright",
            ["equalize-target", "bright", "equalize-target"],
        ),
    ] {
        let out = run_cli_in(
            &cwd,
            &common::push_no_gpu(vec![
                "stack",
                missing_dir,
                "-o",
                out_dir.to_str().unwrap(),
                "--algorithm",
                "weighted-average",
                "--set",
                setting,
            ]),
        );
        assert!(!out.success, "{setting}: stdout {}", out.stdout);
        for name in names {
            assert!(
                out.stderr.contains(name),
                "{setting}: {name} in {}",
                out.stderr
            );
        }
        assert!(!out.stderr.contains(missing_dir), "{}", out.stderr);
    }
}

#[test]
fn set_range_projection_radius_out_of_range_is_refused() {
    let missing_dir = "/definitely/does/not/exist/xyz-stack-cli-range-radius";
    let cwd = tmp_dir("stack_cli_range_radius_refused");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    for (setting, names) in [
        (
            "range-projection-radius=9",
            &["range-projection-radius: value 9 is outside the allowed range [2, 8]"][..],
        ),
        (
            "range-projection-radius=1",
            &["range-projection-radius: value 1 is outside the allowed range [2, 8]"],
        ),
        (
            "range-projection-radius=4.5",
            &["range-projection-radius", "int"],
        ),
    ] {
        let out = run_cli_in(
            &cwd,
            &common::push_no_gpu(vec![
                "stack",
                missing_dir,
                "-o",
                out_dir.to_str().unwrap(),
                "--algorithm",
                "laplacian",
                "--set",
                setting,
            ]),
        );
        assert!(!out.success, "{setting}: stdout {}", out.stdout);
        for name in names {
            assert!(
                out.stderr.contains(name),
                "{setting}: {name} in {}",
                out.stderr
            );
        }
        assert!(!out.stderr.contains(missing_dir), "{}", out.stderr);
    }
}

/// 999 copies of one constant frame stack to a composite equal to that
/// constant: the Details residual mean stays exact at a large frame count.
#[test]
fn laplacian_constant_stack_round_trips() {
    const CONSTANT: [u16; 3] = [39835, 49858, 60138];
    let cwd = tmp_dir("stack_cli_constant_stack");
    let frames = cwd.join("frames");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&frames).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();

    let (width, height) = (32u32, 32u32);
    let first = frames.join("frame-000.tif");
    let samples: Vec<u16> = CONSTANT
        .iter()
        .copied()
        .cycle()
        .take((width * height * 3) as usize)
        .collect();
    let mut writer = TiffWriter::create(
        &first,
        TiffSpec {
            width,
            height,
            samples_per_pixel: 3,
            description: None,
        },
    )
    .expect("constant frame writer must create");
    writer
        .write_tile(Rect::new(0, 0, width, height), &samples)
        .expect("constant frame writer must accept the full tile");
    writer.finish().expect("constant frame writer must finish");
    for index in 1..999 {
        std::fs::hard_link(&first, frames.join(format!("frame-{index:03}.tif"))).unwrap();
    }

    let out = run_cli_in(
        &cwd,
        &common::push_no_gpu(vec![
            "stack",
            frames.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "laplacian",
            "--no-align",
            "--no-crop",
            "--set",
            "equalize=false",
        ]),
    );
    assert!(out.success, "stack stderr: {}", out.stderr);

    let (composite, _zmap) = export_both(&cwd, &out_dir.join("frame-000-998.ffp"));
    let (samples, w, h, spp) = read_whole(&composite);
    assert_eq!((w, h, spp), (width, height, 3));
    for (i, &sample) in samples.iter().enumerate() {
        assert_eq!(sample, CONSTANT[i % 3], "sample {i}");
    }
}

/// One `stack --json` document over a fixture's frames, into a fresh
/// working directory so the run is cold.
fn cold_stack_json(label: &str, frames: &Path, extra: &[&str]) -> serde_json::Value {
    let cwd = tmp_dir(label);
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut args = vec![
        "stack",
        frames.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "--algorithm",
        "dummy-stack",
        "--json",
        "--no-align",
        "--no-crop",
    ];
    args.extend(extra);
    let out = run_cli_in(&cwd, &args);
    assert!(out.success, "stderr: {}", out.stderr);
    serde_json::from_str(&out.stdout).expect("valid JSON")
}

#[test]
fn stack_json_reports_trace_accounting_when_asked() {
    let cwd = tmp_dir("trace_accounting_when_asked");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    // An 8-bit TIFF takes the decoded reader, which counts decoded bytes; the
    // alignment stage reports the worker peak.
    let frames = common::fixtures_dir().join("mantis8-64").join("frames");
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            frames.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--align-algorithm",
            "dummy-align",
            "--no-crop",
            "--no-cache",
            "--tile-size",
            "32",
            "--json",
            "--trace-accounting",
        ],
    );
    assert!(out.success, "stderr: {}", out.stderr);
    let report: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid JSON");
    let accounting = report["trace_accounting"]
        .as_object()
        .unwrap_or_else(|| panic!("trace_accounting must be an object: {report}"));
    assert_eq!(
        accounting.len(),
        49,
        "every counter plus saturated: {report}"
    );
    for key in [
        "saturated",
        "bind_group_creations",
        "bind_group_create_ns",
        "seal_read_hash_ns",
        "seal_compress_write_ns",
        "range_second_pass_ns",
        "range_second_pass_frame_tiles",
    ] {
        assert!(accounting.contains_key(key), "{key} missing: {report}");
    }
    for key in ["decoded_bytes", "peak_workers"] {
        assert!(
            accounting[key].as_u64().is_some_and(|n| n > 0),
            "{key} must be nonzero: {report}"
        );
    }
    let stages = report["stages"].as_object().expect("stages object");
    let sum: f64 = stages.values().filter_map(serde_json::Value::as_f64).sum();
    let wall = report["wall_seconds"].as_f64().expect("wall_seconds");
    assert!(
        (sum - wall).abs() < 1e-6,
        "stages must still sum to wall_seconds: {sum} vs {wall}"
    );
}

#[test]
fn stack_json_trace_accounting_is_null_by_default() {
    let frames = common::fixtures_dir().join("mantis-64").join("frames");
    let report = cold_stack_json("trace_accounting_null", &frames, &[]);
    assert_eq!(report["trace_accounting"], serde_json::Value::Null);
    assert_eq!(report["fuse_tiles"], serde_json::Value::Null);
    let baseline = [
        "input",
        "frame_count",
        "frames",
        "width",
        "height",
        "samples_per_pixel",
        "working_space",
        "algorithm",
        "display_name",
        "params",
        "tile_size",
        "tile_size_source",
        "levels",
        "margin",
        "tiles",
        "frame_tiles_read",
        "in_flight_limit",
        "in_flight_bound",
        "band_columns",
        "page_cache_bytes_per_tile",
        "peak_in_flight",
        "max_bytes_in_flight",
        "developed_store",
        "accounted_bytes_in_flight",
        "budget_provenance",
        "backed_off",
        "outputs",
        "wall_seconds",
        "output_width",
        "output_height",
        "crop",
        "description",
        "align",
        "equalization",
        "backend",
        "max_device_bytes_in_flight",
        "device_budget_provenance",
        "device_peak_in_flight",
        "gpu_fallback",
        "device_choice",
        "equalization_cached",
        "defects",
        "align_cached",
        "stages",
        "develop_counts",
        "align_source",
        "align_workers",
        "peak_align_workers",
        "align_accounted_bytes",
        "align_backend",
    ];
    let mut expected: Vec<&str> = baseline
        .iter()
        .copied()
        .chain(["trace_accounting", "fuse_tiles"])
        .collect();
    expected.sort_unstable();
    let mut keys: Vec<&str> = report
        .as_object()
        .expect("report object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, expected);

    let cwd = tmp_dir("trace_accounting_needs_json");
    let out = run_cli_in(
        &cwd,
        &["stack", frames.to_str().unwrap(), "--trace-accounting"],
    );
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
}

/// One `stack --dry-run` over `fixtures/<fixture>/frames` with a computed
/// alignment half, in an empty working directory that must stay empty:
/// the `--json` document and the human summary.
fn dry_run_outputs(
    label: &str,
    fixture: &str,
    algorithm: &str,
    extra: &[&str],
) -> (serde_json::Value, String) {
    let frames = common::fixtures_dir().join(fixture).join("frames");
    let cwd = tmp_dir(label);
    let out_dir = tmp_dir(&format!("{label}_out"));
    let run = |json: bool| {
        let mut args = vec![
            "stack",
            frames.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            algorithm,
            "--align-algorithm",
            "dummy-align",
            "--no-crop",
            "--dry-run",
        ];
        if json {
            args.push("--json");
        }
        args.extend(extra);
        let out = run_cli_in(&cwd, &common::push_no_gpu(args));
        assert!(out.success, "stderr: {}", out.stderr);
        out.stdout
    };
    let json = serde_json::from_str(&run(true)).expect("valid JSON");
    let human = run(false);
    assert_eq!(
        std::fs::read_dir(&*cwd).unwrap().count(),
        0,
        "a dry run writes nothing"
    );
    (json, human)
}

/// A stated `--tile-size` is the planned size, whatever the budgets would
/// derive; one below the method's minimum is refused with the usual advice.
#[test]
fn stated_tile_size_wins_over_the_derived_one() {
    for size in ["768", "1024"] {
        let (plan, _) = dry_run_outputs(
            &format!("stated_tile_{size}"),
            "mantis-64",
            "laplacian",
            &["--tile-size", size],
        );
        assert_eq!(
            plan["tile_size"].as_u64().map(|s| s.to_string()).as_deref(),
            Some(size)
        );
        assert_eq!(plan["tile_size_source"], "stated", "{size}");
    }
    let (derived, _) = dry_run_outputs("derived_tile_source", "mantis-64", "laplacian", &[]);
    assert_eq!(derived["tile_size_source"], "thread_budget");

    let frames = common::fixtures_dir().join("mantis-64").join("frames");
    let cwd = tmp_dir("stated_tile_below_minimum");
    let out_dir = tmp_dir("stated_tile_below_minimum_out");
    let args = common::push_no_gpu(vec![
        "stack",
        frames.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "--algorithm",
        "laplacian",
        "--no-align",
        "--no-crop",
        "--dry-run",
        "--tile-size",
        "64",
    ]);
    let out = run_cli_in(&cwd, &args);
    assert!(!out.success, "stdout: {}", out.stdout);
    assert!(
        out.stderr.contains("tile_size >= "),
        "stderr: {}",
        out.stderr
    );
}

#[test]
fn dry_run_reports_its_plan_without_an_estimate() {
    let mut expected = vec![
        "dry_run",
        "input",
        "frame_count",
        "width",
        "height",
        "samples_per_pixel",
        "algorithm",
        "display_name",
        "params",
        "align",
        "tile_size",
        "tile_size_source",
        "levels",
        "margin",
        "tiles",
        "in_flight_limit",
        "in_flight_bound",
        "page_cache_bytes_per_tile",
        "max_bytes_in_flight",
        "developed_store",
        "backend",
        "would_write",
        "not_computed",
    ];
    expected.sort_unstable();
    for (label, fixture, extra, align_line) in [
        ("dry_aligned", "mantis-64", &[][..], "align: "),
        (
            "dry_no_align",
            "mantis8-64",
            &["--no-align"][..],
            "align: skipped (--no-align)",
        ),
    ] {
        let (plan, human) = dry_run_outputs(label, fixture, "laplacian", extra);
        let mut keys: Vec<&str> = plan
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, expected, "{label}: the plan keys");
        let not_computed = plan["not_computed"].as_array().expect("not_computed");
        assert!(
            not_computed.iter().any(|v| v == "alignment cache"),
            "{label}: the dry run names the alignment cache: {plan}"
        );
        assert!(!human.contains("predicted duration"), "{label}: {human}");
        for needle in [
            "dry run --",
            "would write:",
            "crop: not computed",
            align_line,
        ] {
            assert!(human.contains(needle), "{label}: no `{needle}`: {human}");
        }
    }
}

#[test]
fn fuse_tiles_cover_the_plan_when_accounting_is_on() {
    let frames = common::fixtures_dir().join("mantis-64").join("frames");
    // 16 px tiles give interior tiles; 48 px tiles leave a ragged edge.
    for (tile_size, expect_interior) in [("16", true), ("48", false)] {
        let report = cold_stack_json(
            &format!("fuse_tiles_{tile_size}"),
            &frames,
            &["--tile-size", tile_size, "--trace-accounting"],
        );
        let tiles = report["tiles"].as_u64().expect("tiles");
        assert!(tiles > 1, "tile size {tile_size} must plan several tiles");
        let entries = report["fuse_tiles"]
            .as_array()
            .unwrap_or_else(|| panic!("fuse_tiles must be an array: {report}"));
        assert_eq!(entries.len() as u64, tiles, "tile size {tile_size}");
        for (i, entry) in entries.iter().enumerate() {
            assert_eq!(entry["index"], i as u64, "tile size {tile_size}");
            for key in ["read_pixels", "output_pixels", "duration_ns"] {
                assert!(entry[key].is_u64(), "{key} in {entry}");
            }
            assert!(entry["touches_edge"].is_boolean(), "{entry}");
        }
        let output_total: u64 = entries
            .iter()
            .map(|e| e["output_pixels"].as_u64().unwrap())
            .sum();
        let extent = report["width"].as_u64().unwrap() * report["height"].as_u64().unwrap();
        assert_eq!(output_total, extent, "tile size {tile_size}");
        let has_interior = entries.iter().any(|e| e["touches_edge"] == false);
        assert_eq!(has_interior, expect_interior, "tile size {tile_size}");
    }
}

fn ndjson(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("{} must exist: {err}", path.display()))
        .lines()
        .map(|line| serde_json::from_str(line).expect("every line is one JSON object"))
        .collect()
}

/// One run carrying all four streams: the progress file holds the stage
/// records, and the report, the verdict and the quiet stderr are untouched.
#[test]
fn progress_file_records_a_run_beside_the_other_streams() {
    let cwd = tmp_dir("progress_file_records_a_run");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let status = cwd.join("status.ndjson");
    let progress = cwd.join("progress.ndjson");
    let frames = common::fixtures_dir().join("mantis-64").join("frames");
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            frames.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--json",
            "--status",
            status.to_str().unwrap(),
            "--progress-file",
            progress.to_str().unwrap(),
            "--no-progress",
        ],
    );
    assert!(out.success, "stderr: {}", out.stderr);

    let records = ndjson(&progress);
    for record in &records {
        let mut fields: Vec<&str> = record
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            ["done", "group", "groups", "identity", "stage", "total"],
            "record fields: {record}"
        );
        assert_eq!(record["group"], 1, "record: {record}");
        assert_eq!(record["groups"], 1, "record: {record}");
    }
    let stages: Vec<&str> = records
        .iter()
        .map(|r| r["stage"].as_str().unwrap())
        .collect();
    let last_fuse = stages
        .iter()
        .rposition(|s| *s == "fuse")
        .unwrap_or_else(|| panic!("a fuse record must exist: {stages:?}"));
    let seal = stages
        .iter()
        .position(|s| *s == "seal")
        .unwrap_or_else(|| panic!("a seal record must exist: {stages:?}"));
    assert!(seal > last_fuse, "seal after the last fuse: {stages:?}");
    let fuse = &records[last_fuse];
    assert!(
        fuse["total"].as_u64().unwrap() > 0 && fuse["done"] == fuse["total"],
        "the last fuse record is complete: {fuse}"
    );
    assert!(
        records[seal]["done"].is_null() && records[seal]["total"].is_null(),
        "seal counts nothing: {}",
        records[seal]
    );

    let report: serde_json::Value =
        serde_json::from_str(&out.stdout).expect("stdout is still one --json document");
    assert!(report.is_object(), "stdout: {}", out.stdout);
    let verdicts = ndjson(&status);
    assert_eq!(verdicts.len(), 1, "one status record: {verdicts:?}");
    assert_eq!(verdicts[0]["outcome"], "completed");
    assert_eq!(records[0]["identity"], verdicts[0]["identity"]);
    assert!(
        records.iter().all(|r| r.get("outcome").is_none()),
        "the progress file never carries the verdict"
    );
    assert!(
        !out.stderr.lines().any(|l| l.starts_with("fuse ")),
        "--no-progress silences stderr only: {}",
        out.stderr
    );
}

/// An unusable `--progress-file` is refused before the grouping proposal
/// prints and before any file is created.
#[test]
fn progress_file_refuses_unusable_path() {
    let cwd = tmp_dir("progress_file_refuses");
    let out_dir = cwd.join("out");
    std::fs::create_dir_all(cwd.join("sub")).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();
    let status = cwd.join("status.ndjson");
    let stop = cwd.join("stop");
    let frames = common::fixtures_dir().join("mantis-64").join("frames");
    let spelled_through_sub = |name: &str| cwd.join("sub").join("..").join(name);

    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut cases: Vec<(&str, PathBuf)> = vec![
        ("missing parent", cwd.join("no-such-dir").join("p.ndjson")),
        ("the --status path", spelled_through_sub("status.ndjson")),
        ("the --cancel-file path", spelled_through_sub("stop")),
    ];
    #[cfg(unix)]
    let readonly = common::readonly_dir("progress_file_readonly", 0o555, |_| {});
    #[cfg(unix)]
    if let Some(dir) = &readonly {
        cases.push(("unwritable directory", dir.join("p.ndjson")));
    }
    for (label, progress) in &cases {
        let _ = std::fs::remove_file(&status);
        let out = run_cli_in(
            &cwd,
            &[
                "stack",
                frames.to_str().unwrap(),
                "-o",
                out_dir.to_str().unwrap(),
                "--algorithm",
                "dummy-stack",
                "--no-align",
                "--no-crop",
                "--status",
                status.to_str().unwrap(),
                "--cancel-file",
                stop.to_str().unwrap(),
                "--progress-file",
                progress.to_str().unwrap(),
            ],
        );
        assert_eq!(out.code, Some(1), "{label}: {}", out.stderr);
        assert!(
            out.stderr.contains(progress.to_str().unwrap()),
            "{label}: stderr names the path: {}",
            out.stderr
        );
        assert!(
            !out.stderr.lines().any(|l| l.starts_with("grouping ")),
            "{label}: refused before the proposal: {}",
            out.stderr
        );
        let verdicts = ndjson(&status);
        assert_eq!(verdicts.len(), 1, "{label}: {verdicts:?}");
        assert_eq!(verdicts[0]["outcome"], "failed", "{label}");
        assert_eq!(
            std::fs::read_dir(&out_dir).unwrap().count(),
            0,
            "{label}: no output project"
        );
        assert!(!stop.exists(), "{label}: no cancel file");
        assert!(!cwd.join("no-such-dir").exists(), "{label}: no directory");
    }

    let dry = cwd.join("dry.ndjson");
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            frames.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--dry-run",
            "--progress-file",
            dry.to_str().unwrap(),
        ],
    );
    assert!(out.success, "stderr: {}", out.stderr);
    assert!(!dry.exists(), "--dry-run writes no progress file");
}

// ---------------------------------------------------------------------
// Sensor defect repair (`--defect-mask`, `defect-removal`).
// ---------------------------------------------------------------------

/// A `weighted-average` stack of `frames`, unaligned and uncropped, into
/// `<cwd>/out-<label>`; the run's output and its directory.
fn defect_stack(
    cwd: &Path,
    label: &str,
    frames: &Path,
    json: bool,
    extra: &[&str],
) -> (CliOutput, PathBuf) {
    let out_dir = cwd.join(format!("out-{label}"));
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut args = vec![
        "stack",
        frames.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "--algorithm",
        "weighted-average",
        "--no-align",
        "--no-crop",
    ];
    if json {
        args.push("--json");
    }
    args.extend_from_slice(extra);
    let out = run_cli_in(cwd, &common::push_no_gpu(args));
    assert!(out.success, "{label} stderr: {}", out.stderr);
    (out, out_dir)
}

/// The largest per-channel distance of any of `positions` from the median of
/// its 17x17 neighbourhood outside `positions`.
fn largest_deviation(
    (samples, width, height, spp): &(Vec<u16>, u32, u32, u32),
    positions: &std::collections::HashSet<(u32, u32)>,
) -> i64 {
    let at = |x: u32, y: u32, c: u32| i64::from(samples[((y * width + x) * spp + c) as usize]);
    let mut worst = 0;
    for &(x, y) in positions {
        for c in 0..*spp {
            let mut around = Vec::new();
            for ny in y.saturating_sub(8)..=(y + 8).min(height - 1) {
                for nx in x.saturating_sub(8)..=(x + 8).min(width - 1) {
                    if !positions.contains(&(nx, ny)) {
                        around.push(at(nx, ny, c));
                    }
                }
            }
            around.sort_unstable();
            worst = worst.max((at(x, y, c) - around[(around.len() - 1) / 2]).abs());
        }
    }
    worst
}

#[test]
fn stack_repairs_defects_and_reports_count() {
    let set_dir = common::fixtures_dir().join("mantis-512-hot-pixels");
    let frames = set_dir.join("frames");
    let mask_file = set_dir.join("defect-mask.tif");
    let cwd = tmp_dir("stack_cli_defect_repair");
    let on_args = [
        "--set",
        "defect-removal=true",
        "--set",
        "defect-grow-radius=2",
        "--defect-mask",
        mask_file.to_str().unwrap(),
    ];

    let detected = run_cli_in(&cwd, &["hot-pixels", frames.to_str().unwrap(), "--json"]);
    assert!(detected.success, "stderr: {}", detected.stderr);
    let detected: serde_json::Value = serde_json::from_str(&detected.stdout).unwrap();
    let detected: std::collections::HashSet<(u32, u32)> = detected["pixels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["x"].as_u64().unwrap() as u32,
                p["y"].as_u64().unwrap() as u32,
            )
        })
        .collect();
    let grown = focusforge_core::defect_mask::load(
        &mask_file,
        (512, 512),
        2,
        focusforge_core::tile::HostBudget::explicit(1 << 30),
    )
    .expect("the mask file loads")
    .positions()
    .into_iter()
    .collect::<std::collections::HashSet<_>>();
    assert_eq!(grown.len(), 200, "the grown file mask");
    let union: std::collections::HashSet<_> = detected.union(&grown).copied().collect();

    // The text report carries the count and both shares; the JSON keys are
    // `stack_defects_off_is_bit_identical`'s.
    let (text_run, on_dir) = defect_stack(&cwd, "on-text", &frames, false, &on_args);
    assert!(
        text_run
            .stderr
            .lines()
            .any(|l| l.starts_with("prepare 8 frames (hot pixels)")),
        "stderr: {}",
        text_run.stderr
    );
    let line = format!(
        "defects=on repaired={} detected={} file=200",
        union.len(),
        detected.len()
    );
    assert!(
        text_run.stdout.lines().any(|l| l == line),
        "{line} in: {}",
        text_run.stdout
    );

    // The listed pixels in more than half the frames, and the mask, are
    // outliers without repair and not with it.
    let listed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(set_dir.join("hot-pixels.json")).unwrap()).unwrap();
    let mut checked: std::collections::HashSet<(u32, u32)> = listed
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["frames"].as_array().unwrap().len() > 4)
        .map(|p| {
            (
                p["x"].as_u64().unwrap() as u32,
                p["y"].as_u64().unwrap() as u32,
            )
        })
        .collect();
    checked.extend(grown.iter().copied());
    let (_, off_dir) = defect_stack(&cwd, "off", &frames, true, &[]);
    let composite_of = |dir: &Path| read_whole(&export_composite(&cwd, &common::only_project(dir)));
    let (on, off) = (composite_of(&on_dir), composite_of(&off_dir));
    let (on_worst, off_worst) = (
        largest_deviation(&on, &checked),
        largest_deviation(&off, &checked),
    );
    assert!(
        off_worst > 20_000,
        "the unrepaired output has outliers: {off_worst}"
    );
    assert!(on_worst <= 6_000, "repaired outlier of {on_worst}");
}

#[test]
fn stack_defects_off_is_bit_identical() {
    let frames = common::fixtures_dir().join("mantis-64").join("frames");
    let cwd = tmp_dir("stack_cli_defects_off");
    let white = cwd.join("white.png");
    common::write_defect_mask(&white, (64, 64), &[]);

    let (default_json, default_dir) = defect_stack(&cwd, "default", &frames, true, &[]);
    let report: serde_json::Value = serde_json::from_str(&default_json.stdout).unwrap();
    assert!(report["defects"].is_null(), "{report}");
    let (default_text, _) = defect_stack(&cwd, "default-text", &frames, false, &[]);
    assert!(
        default_text.stdout.lines().any(|l| l == "defects=off"),
        "{}",
        default_text.stdout
    );
    let (_, off_dir) = defect_stack(
        &cwd,
        "off",
        &frames,
        true,
        &["--set", "defect-removal=false"],
    );

    // Step on, no pixel in either source: the output stays the same and the
    // report counts nothing.
    let empty = [
        "--set",
        "defect-removal=true",
        "--set",
        "hot-pixels=false",
        "--defect-mask",
        white.to_str().unwrap(),
    ];
    let (empty_json, empty_dir) = defect_stack(&cwd, "empty", &frames, true, &empty);
    let report: serde_json::Value = serde_json::from_str(&empty_json.stdout).unwrap();
    assert_eq!(report["defects"]["repaired"], 0, "{report}");
    assert!(report["defects"]["detected"].is_null(), "{report}");
    assert_eq!(report["defects"]["file"], 0, "{report}");
    let (empty_text, _) = defect_stack(&cwd, "empty-text", &frames, false, &empty);
    assert!(
        empty_text
            .stdout
            .lines()
            .any(|l| l == "defects=on repaired=0 detected=- file=0"),
        "{}",
        empty_text.stdout
    );

    let composite_of = |dir: &Path| read_whole(&export_composite(&cwd, &common::only_project(dir)));
    let default = composite_of(&default_dir);
    assert_eq!(default, composite_of(&off_dir), "off against the default");
    assert_eq!(default, composite_of(&empty_dir), "empty union against off");
}

#[test]
fn stack_rejects_bad_defect_mask() {
    let frames = common::fixtures_dir().join("mantis-64").join("frames");
    let cwd = tmp_dir("stack_cli_bad_defect_mask");
    let short = cwd.join("short.png");
    common::write_defect_mask(&short, (64, 63), &[(3, 3)]);
    let all_black = cwd.join("all-black.png");
    let everything: Vec<(u32, u32)> = (0..64).flat_map(|y| (0..64).map(move |x| (x, y))).collect();
    common::write_defect_mask(&all_black, (64, 64), &everything);
    let missing = cwd.join("missing.png");
    let fine = cwd.join("fine.png");
    common::write_defect_mask(&fine, (64, 64), &[(3, 3)]);
    let on = ["--set", "defect-removal=true"];
    let no_dir = "/definitely/does/not/exist/xyz-stack-cli-defects";

    for (label, input, mask, switch, fragments) in [
        (
            "wrong size",
            frames.to_str().unwrap(),
            &short,
            &on[..],
            vec!["short.png", "64×63", "64×64"],
        ),
        (
            "missing",
            frames.to_str().unwrap(),
            &missing,
            &on[..],
            vec!["missing.png"],
        ),
        (
            "all black",
            frames.to_str().unwrap(),
            &all_black,
            &on[..],
            vec!["all-black.png", "more than 64 pixels"],
        ),
        (
            "switch off",
            no_dir,
            &fine,
            &[][..],
            vec!["--defect-mask needs --set defect-removal=true"],
        ),
    ] {
        let out_dir = cwd.join(format!("out-{}", label.replace(' ', "-")));
        std::fs::create_dir_all(&out_dir).unwrap();
        let mut args = vec![
            "stack",
            input,
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "weighted-average",
            "--no-align",
            "--defect-mask",
            mask.to_str().unwrap(),
        ];
        args.extend_from_slice(switch);
        let out = run_cli_in(&cwd, &common::push_no_gpu(args));
        assert!(!out.success, "{label}: stdout {}", out.stdout);
        for fragment in fragments {
            assert!(
                out.stderr.contains(fragment),
                "{label}: {fragment} in {}",
                out.stderr
            );
        }
        assert!(
            std::fs::read_dir(&out_dir)
                .unwrap()
                .flatten()
                .all(|entry| entry.path().extension().is_none_or(|ext| ext != "ffp")),
            "{label}: no project is written"
        );
        assert!(!out.stderr.contains(no_dir), "{label}: {}", out.stderr);
    }
}

/// The hot-pixel scan is a counted prepare stage: the progress file opens it
/// and closes it with the full count. Tier: mantis-512-hot-pixels; layer: CLI.
#[test]
fn progress_file_records_the_hot_pixel_prepare_stage() {
    let frames = common::fixtures_dir()
        .join("mantis-512-hot-pixels")
        .join("frames");
    let cwd = tmp_dir("progress_file_hot_pixel_prepare");
    let progress = cwd.join("progress.ndjson");
    defect_stack(
        &cwd,
        "on",
        &frames,
        false,
        &[
            "--set",
            "defect-removal=true",
            "--progress-file",
            progress.to_str().unwrap(),
            "--no-progress",
        ],
    );
    let prepare: Vec<serde_json::Value> = ndjson(&progress)
        .into_iter()
        .filter(|r| r["stage"] == "prepare")
        .collect();
    assert!(!prepare.is_empty(), "a prepare record must exist");
    let last = prepare.last().unwrap();
    assert!(
        last["total"].as_u64().unwrap() > 0 && last["done"] == last["total"],
        "the last prepare record is complete: {last}"
    );
}

/// Composite and Z-Map blob hashes of every method on `mantis-64`, at tile
/// sizes that give one frame-wide tile and several narrow tiles. A blob hash
/// is the blake3 of the plane's bytes, so it pins the file content.
#[test]
fn stack_outputs_byte_identical_across_tile_writes() {
    // (method, tile sizes, composite blob, Z-Map blob). `laplacian`'s margin
    // leaves a 64-px frame no narrow tile, so it runs at the one size.
    const PINS: [(&str, &[&str], &str, &str); 3] = [
        (
            "laplacian",
            &["256"],
            "7e2e2760fbb27ac7289a2cc979ef3dbd2fc31ffac124f728761d69ed002bd2ec",
            "c213c6ae8a6e291e753b787fd4b7074240d8721417b551da6b783aed47d05bdb",
        ),
        (
            "weighted-average",
            &["256", "80"],
            "7256c0a66a135b62c2f66b88b6eccd1dc928cb5e3136ba1c416db2c02361168d",
            "4e577c9380234c369ecfe54a60190464bf8a326faa81bd21fa36e9a3f90091ab",
        ),
        (
            "depth-map",
            &["256", "80"],
            "739c1694634b232da56d5c1dc1a095e5fe38d0f824d90c060e4a57302976b24b",
            "46f41549d5e7f5bb7c7931b245d9c27ae0ca3bfdc36c1aeae771963e4b8342ae",
        ),
    ];
    let frames = common::fixtures_dir().join("mantis-64");
    for (method, tile_sizes, composite, zmap) in PINS {
        for tile_size in tile_sizes {
            let cwd = tmp_dir(&format!("stack_cli_tile_writes_{method}_{tile_size}"));
            let out_dir = cwd.join("out");
            std::fs::create_dir_all(&out_dir).unwrap();
            let args = common::push_no_gpu(vec![
                "stack",
                frames.to_str().unwrap(),
                "-o",
                out_dir.to_str().unwrap(),
                "--algorithm",
                method,
                "--tile-size",
                tile_size,
                "--no-align",
                "--no-crop",
                "--no-progress",
            ]);
            let result = run_cli_in(&cwd, &args);
            assert!(
                result.success,
                "{method} at tile size {tile_size} must succeed -- stderr: {}",
                result.stderr
            );
            let project = common::only_project(&out_dir);
            let manifest: serde_json::Value = serde_json::from_slice(
                &Index::read(&project)
                    .unwrap()
                    .read_entry(&project, "manifest.json")
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                manifest["composite"]["blob"], composite,
                "{method} composite at tile size {tile_size}"
            );
            assert_eq!(
                manifest["zmap"]["blob"], zmap,
                "{method} Z-Map at tile size {tile_size}"
            );
        }
    }
}

/// Composite and Z-Map blob hashes of every method on `mantis-64` with
/// alignment on, crop on and off, and the samples of an aligned TIFF export of
/// a non-reference frame. Every non-reference read goes through the warped
/// tile read, so these pin its output sample for sample. Tier: mantis-64 with
/// `dummy-align`; layer: CLI.
#[test]
fn aligned_stack_outputs_byte_identical_across_warped_read() {
    use focusforge_core::align::Transform;
    use focusforge_core::project::Project;

    // (method, crop, tile sizes, composite blob, Z-Map blob, frame 2 export).
    // `laplacian`'s margin leaves a 64-px frame no narrow tile.
    type Pin = (
        &'static str,
        bool,
        &'static [&'static str],
        &'static str,
        &'static str,
        &'static str,
    );
    const PINS: [Pin; 6] = [
        (
            "laplacian",
            true,
            &["256"],
            "cae63d6e636a501a809cf083f509fc5e54dc1a045af7b6a0d426f3c993f6b667",
            "1af48024a71b9b0dca9464d58ea9e25d2edb02fb06f6a051e32caa85780a55d2",
            "1bb2cd842a7be26e",
        ),
        (
            "laplacian",
            false,
            &["256"],
            "2e5e6e31073a4b716723e51236e2ad3c9eaf0a2fd470981115f027377cdebaef",
            "e6d0d05afdb7f95cd1464d1a05a83039b0dbcf3539ea2e0f4529babfa97e174c",
            "ef048f988caac641",
        ),
        (
            "weighted-average",
            true,
            &["256", "80"],
            "81bfb2210c4340cb7d6c4914319545f4c63577ec272e780562808c26f3119309",
            "f8602918a37b893357ab75e00c362a1aa717543cb955d851da58ac71e8e02539",
            "1bb2cd842a7be26e",
        ),
        (
            "weighted-average",
            false,
            &["256", "80"],
            "82a20679f053af68f05b2c225d952ad55cf4e63e8f0b1e88564d9ac161b8ced0",
            "e4350862b61004eae4810bd8fa369edff5311396a228b0e382d5154b22623e6d",
            "ef048f988caac641",
        ),
        (
            "depth-map",
            true,
            &["256", "80"],
            "9531ff623ade82cb75c62dc754cca9e18088c427546549e3fded20d5761b9bfb",
            "c943df2428018d8dc5f611e25ee40c77fa5272b5d041012b7b460773852f56f5",
            "1bb2cd842a7be26e",
        ),
        (
            "depth-map",
            false,
            &["256", "80"],
            "783a97b7289a8c6036b352c5ebd0a03086842d43c062719fa4067699b34bae76",
            "891c2955dff14aa2317a781241b3bcfaa903ec76ad6ecb68e2e530fa201e9b81",
            "ef048f988caac641",
        ),
    ];
    let frames = common::fixtures_dir().join("mantis-64");
    let mut mismatches = Vec::new();
    for (method, crop, tile_sizes, composite, zmap, export) in PINS {
        for tile_size in tile_sizes {
            let label = format!("{method}, crop {crop}, tile size {tile_size}");
            let cwd = tmp_dir(&format!(
                "stack_cli_warped_read_{method}_{crop}_{tile_size}"
            ));
            let out_dir = cwd.join("out");
            std::fs::create_dir_all(&out_dir).unwrap();
            let mut args = vec![
                "stack",
                frames.to_str().unwrap(),
                "-o",
                out_dir.to_str().unwrap(),
                "--algorithm",
                method,
                "--align-algorithm",
                "dummy-align",
                "--tile-size",
                tile_size,
                "--no-progress",
            ];
            if !crop {
                args.push("--no-crop");
            }
            let result = run_cli_in(&cwd, &common::push_no_gpu(args));
            assert!(result.success, "{label}: stderr {}", result.stderr);
            let project = common::only_project(&out_dir);
            assert!(
                Project::open(&project)
                    .unwrap()
                    .manifest()
                    .registration
                    .transforms
                    .iter()
                    .any(|t| *t != Transform::identity()),
                "{label}: the registration must warp a frame"
            );
            let manifest: serde_json::Value = serde_json::from_slice(
                &Index::read(&project)
                    .unwrap()
                    .read_entry(&project, "manifest.json")
                    .unwrap(),
            )
            .unwrap();

            let exported = cwd.join("frame-02.tif");
            let result = run_cli_in(
                &cwd,
                &[
                    "export",
                    project.to_str().unwrap(),
                    "--frame",
                    "2",
                    "--frame-output",
                    exported.to_str().unwrap(),
                ],
            );
            assert!(result.success, "{label}: export stderr {}", result.stderr);
            // The file's own bytes vary between runs, so the pin is the
            // FNV-1a hash of the decoded extent and samples.
            let (samples, width, height, spp) = read_whole(&exported);
            let export_hash = format!(
                "{:016x}",
                [width, height, spp]
                    .into_iter()
                    .chain(samples.into_iter().map(u32::from))
                    .fold(0xcbf2_9ce4_8422_2325_u64, |h, v| {
                        (h ^ u64::from(v)).wrapping_mul(0x0000_0100_0000_01b3)
                    })
            );

            let got = [
                manifest["composite"]["blob"].as_str().unwrap(),
                manifest["zmap"]["blob"].as_str().unwrap(),
                export_hash.as_str(),
            ];
            if got != [composite, zmap, export] {
                mismatches.push(format!("{label}: {got:?}"));
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
