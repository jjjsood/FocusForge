// SPDX-License-Identifier: GPL-3.0-only

//! Process-level GPU coverage of `focusforge-cli stack`/`align`: each test
//! here spawns `env!("CARGO_BIN_EXE_focusforge-cli")`
//! (`crates/cli/tests/it/stack_cli.rs`'s own pattern) with outputs under
//! `CARGO_TARGET_TMPDIR`. Every assertion is about a separate CLI
//! **process**, which brings up its own device in its own address space --
//! this test binary itself creates no device, so the one-device-per-process
//! rule holds without this file joining
//! `crates/gpu/tests/harness.rs`'s one-binary-one-device convention.
//!
//! Each test here loads the GPU (through the spawned process) and is meant
//! to be run deliberately, alongside the other `--features gpu-tests`
//! runs, not as part of a routine `cargo test` invocation.
//!
//! Every spawn isolates `.scratch/` with its own per-process temp directory
//! and `.current_dir(cwd)`, separate from any `-o` directory it points at.
//! Each `stack` run gets its own fresh `out_dir`; a test needing pixel
//! bytes asks `export` for them, since `stack` writes no composite file.

#![cfg(feature = "gpu-tests")]

use crate::common;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, PoisonError};

use common::{CliOutput, bin, export_both, mantis_512_dir, read_whole};

static DEVICE_LOCK: Mutex<()> = Mutex::new(());

/// Held for a whole test: every spawned CLI probes and fills the one device,
/// and every spawn shares one data directory, so two tests at once starve each
/// other's device budget probe or remove each other's data. A test that fails
/// while holding it does not fail the tests after it.
fn device_lock() -> MutexGuard<'static, ()> {
    DEVICE_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The largest absolute per-sample difference between two same-length
/// sample buffers.
fn max_abs_diff(a: &[u16], b: &[u16]) -> i32 {
    a.iter()
        .zip(b.iter())
        .map(|(&x, &y)| (i32::from(x) - i32::from(y)).abs())
        .max()
        .unwrap_or(0)
}

fn run(dir: &Path, args: &[&str]) -> CliOutput {
    common::run_in(&mut bin(), dir, args)
}

/// Shared `stack` invocation for the `--max-vram` tests below: laplacian +
/// pyramidal-ecc with JSON output against the standard fixture -- `extra`
/// appends whatever each test varies (`--max-vram`, `--cpu`, ...).
/// `output_dir` is the directory `-o` collects this run's project into, not
/// a file path -- `stack`'s own contract.
fn max_vram_stack_args(output_dir: &Path, extra: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "stack".to_string(),
        mantis_512_dir().to_str().unwrap().to_string(),
        "-o".to_string(),
        output_dir.to_str().unwrap().to_string(),
        "--algorithm".to_string(),
        "laplacian".to_string(),
        "--align-algorithm".to_string(),
        "pyramidal-ecc".to_string(),
        "--json".to_string(),
    ];
    args.extend(extra.iter().map(|s| s.to_string()));
    force_gpu_unless_cpu(&mut args);
    args
}

/// Adds `--gpu` to a GPU-side run, so an integrated adapter's measured verdict
/// cannot turn it into a host run; a run that carries `--cpu` is left alone.
fn force_gpu_unless_cpu(args: &mut Vec<String>) {
    if !args.iter().any(|arg| arg == "--cpu") {
        args.push("--gpu".to_string());
    }
}

/// `run`, taking the owned `Vec<String>` `max_vram_stack_args` builds.
fn run_owned(dir: &Path, args: &[String]) -> CliOutput {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run(dir, &refs)
}

/// A fresh subdirectory of `parent`, created for one `stack` run's own `-o`
/// -- `check_output_dir` refuses any `-o` that is not an already-existing
/// directory and never creates one itself.
fn out_dir(parent: &Path, name: &str) -> PathBuf {
    let dir = parent.join(name);
    std::fs::create_dir_all(&dir).expect("test output directory must be creatable");
    dir
}

/// Arguments that plan four tiles of the 512x512 fixture, and the
/// `--max-vram` that admits one such tile on the device at a time, never two,
/// warped or not, while still covering the rect the run asks the device
/// about. `focusforge-gpu`'s `budget` tests pin the cap against the model.
const FOUR_TILE_ARGS: [&str; 4] = ["--tile-size", "576", "--set", "levels=5"];
const ONE_TILE_CAP: &str = "55MB";
/// `ONE_TILE_CAP` for the same plan with range projection on: between one and
/// two tiles' modelled bytes once the projection's buffers are counted.
const ONE_PROJECTED_TILE_CAP: &str = "60MB";

/// `FOUR_TILE_ARGS` followed by `extra`.
fn four_tile_args<'a>(extra: &[&'a str]) -> Vec<&'a str> {
    FOUR_TILE_ARGS
        .iter()
        .copied()
        .chain(extra.iter().copied())
        .collect()
}

/// The composite of `project`, exported beside it as
/// `<project-file-name>.composite.tif` for byte comparison.
fn export_to_composite_tif(cwd: &Path, project: &Path) -> PathBuf {
    let composite = project.with_extension("composite.tif");
    let out = run(
        cwd,
        &[
            "export",
            project.to_str().unwrap(),
            "-o",
            composite.to_str().unwrap(),
        ],
    );
    assert!(out.success, "export stderr: {}", out.stderr);
    composite
}

/// A `stack` run against an absent WGPU backend (`dx12` does not exist on
/// Linux -- `Backends::from_env()`, `crates/gpu/src/device.rs`), so the
/// process-level fallback path is exercised without needing a machine that
/// genuinely lacks a GPU. Only meaningful on Linux: a non-Linux host prints
/// a skip instead of asserting a different platform's `WGPU_BACKEND`
/// vocabulary.
fn run_with_no_adapter(dir: &Path, args: &[&str]) -> Option<CliOutput> {
    if !cfg!(target_os = "linux") {
        println!("SKIP: WGPU_BACKEND=dx12 only names an absent backend on Linux");
        return None;
    }
    let output = bin()
        .args(args)
        .current_dir(dir)
        .env("WGPU_BACKEND", "dx12")
        .output()
        .expect("failed to run binary");
    Some(CliOutput::from(output))
}

/// A `stack` run with a usable adapter (no flag, the GPU path) must produce
/// a composite matching an explicit `--cpu` run on the same input.
///
/// This drives real `pyramidal-ecc` alignment over real `mantis-512`
/// frames, which produces near-tie composite disagreements far above 1 LSB
/// (real alignment, not GPU error); `STACK_TOLERANCE` is that measured bound.
#[test]
fn stack_gpu_matches_stack_no_gpu() {
    let _device = device_lock();
    /// 512 LSB, measured on this fixture/algo combination: real
    /// alignment can flip a near-tied Laplacian-selection winner between GPU
    /// and CPU, and the runner-up can differ by hundreds of LSB.
    const STACK_TOLERANCE: i32 = 512;
    let cwd = common::tmp_dir("cli_gpu_stack_matches_cwd");
    let dir = common::tmp_dir("cli_gpu_stack_matches");
    let gpu_dir = out_dir(&dir, "gpu");
    let cpu_dir = out_dir(&dir, "cpu");

    let gpu = run(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            gpu_dir.to_str().unwrap(),
            "--algorithm",
            "laplacian",
            // Disambiguates the alignment algorithm: this test binary's
            // dev-dependency enables `focusforge-core`'s `test-algorithms`
            // feature, which registers `dummy-align` alongside the real
            // `pyramidal-ecc` -- the same reason `stack_cli.rs`/`align_cli.rs`
            // always pass one of `--align-algorithm`/`--no-align` explicitly.
            "--align-algorithm",
            "pyramidal-ecc",
            "--json",
            "--gpu",
        ],
    );
    assert!(
        gpu.success,
        "gpu run must succeed -- stderr: {}",
        gpu.stderr
    );
    let gpu_report: serde_json::Value =
        serde_json::from_str(&gpu.stdout).expect("gpu run --json must parse");
    assert_ne!(
        gpu_report["backend"], "cpu",
        "a usable adapter must select the GPU path with no flag: {gpu_report}"
    );
    assert!(
        gpu_report["gpu_fallback"].is_null(),
        "a loss-free run reports no fallback: {gpu_report}"
    );
    for key in [
        "max_device_bytes_in_flight",
        "device_budget_provenance",
        "device_peak_in_flight",
    ] {
        assert!(!gpu_report[key].is_null(), "{key} stays: {gpu_report}");
    }

    let cpu = run(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            cpu_dir.to_str().unwrap(),
            "--algorithm",
            "laplacian",
            "--align-algorithm",
            "pyramidal-ecc",
            "--json",
            "--cpu",
        ],
    );
    assert!(
        cpu.success,
        "cpu run must succeed -- stderr: {}",
        cpu.stderr
    );
    let cpu_report: serde_json::Value =
        serde_json::from_str(&cpu.stdout).expect("cpu run --json must parse");
    assert_eq!(cpu_report["backend"], "cpu", "report: {cpu_report}");

    let gpu_composite = export_to_composite_tif(&cwd, &gpu_dir.join("mantis-512.ffp"));
    let cpu_composite = export_to_composite_tif(&cwd, &cpu_dir.join("mantis-512.ffp"));
    let (gpu_samples, gw, gh, gspp) = read_whole(&gpu_composite);
    let (cpu_samples, cw, ch, cspp) = read_whole(&cpu_composite);
    assert_eq!(
        (gw, gh, gspp),
        (cw, ch, cspp),
        "gpu and cpu composites must have the same shape"
    );
    let worst = max_abs_diff(&gpu_samples, &cpu_samples);
    eprintln!("stack_gpu_matches_stack_no_gpu: worst composite delta {worst} LSB");
    assert!(
        worst <= STACK_TOLERANCE,
        "gpu and cpu composites differ by up to {worst} LSB, tolerance is {STACK_TOLERANCE}"
    );
}

/// `align --write-warped` with a usable adapter must produce the same
/// warped frames as an explicit `--cpu` run, to within 1 LSB at 16-bit.
///
/// Unlike `stack_gpu_matches_stack_no_gpu`, this is a pure warp comparison
/// with no fusion or Laplacian-selection winner involved, so the
/// per-kernel ≤1 LSB warp parity claim applies directly -- no near-tie
/// concern here.
#[test]
fn align_write_warped_gpu_matches_no_gpu() {
    let _device = device_lock();
    const WARP_TOLERANCE: i32 = 1;
    let cwd = common::tmp_dir("cli_gpu_align_warped_cwd");
    let gpu_dir = common::tmp_dir("cli_gpu_align_warped_gpu");
    let cpu_dir = common::tmp_dir("cli_gpu_align_warped_cpu");

    let gpu = run(
        &cwd,
        &[
            "align",
            mantis_512_dir().to_str().unwrap(),
            // Disambiguates the alignment algorithm -- see the comment on
            // `stack_gpu_matches_stack_no_gpu`'s own `--align-algorithm`.
            "--algorithm",
            "pyramidal-ecc",
            "--write-warped",
            gpu_dir.to_str().unwrap(),
        ],
    );
    assert!(
        gpu.success,
        "gpu align must succeed -- stderr: {}",
        gpu.stderr
    );

    let cpu = run(
        &cwd,
        &[
            "align",
            mantis_512_dir().to_str().unwrap(),
            "--algorithm",
            "pyramidal-ecc",
            "--write-warped",
            cpu_dir.to_str().unwrap(),
            "--cpu",
        ],
    );
    assert!(
        cpu.success,
        "cpu align must succeed -- stderr: {}",
        cpu.stderr
    );

    let mut gpu_entries: Vec<_> = std::fs::read_dir(&*gpu_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    let mut cpu_entries: Vec<_> = std::fs::read_dir(&*cpu_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    gpu_entries.sort();
    cpu_entries.sort();
    assert_eq!(
        gpu_entries, cpu_entries,
        "the same set of frames must be written"
    );

    for name in gpu_entries {
        let (gpu_samples, gw, gh, gspp) = read_whole(&gpu_dir.join(&name));
        let (cpu_samples, cw, ch, cspp) = read_whole(&cpu_dir.join(&name));
        assert_eq!(
            (gw, gh, gspp),
            (cw, ch, cspp),
            "{name:?}: gpu and cpu warped frames must have the same shape"
        );
        let worst = max_abs_diff(&gpu_samples, &cpu_samples);
        eprintln!("align_write_warped_gpu_matches_no_gpu: {name:?} worst delta {worst} LSB");
        assert!(
            worst <= WARP_TOLERANCE,
            "{name:?}: gpu and cpu warped frames differ by up to {worst} LSB, tolerance is {WARP_TOLERANCE}"
        );
    }
}

/// With no usable adapter, a plain `stack` run (no flag) falls back to the
/// CPU path, names the missing adapter and the fallback on stderr, and
/// still exits 0 with a correct result.
#[test]
fn auto_falls_back_without_adapter() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_auto_falls_back_cwd");
    let dir = common::tmp_dir("cli_gpu_auto_falls_back");
    let output = dir.join("mantis-512.ffp");
    let Some(result) = run_with_no_adapter(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            output.parent().unwrap().to_str().unwrap(),
            "--algorithm",
            "laplacian",
            "--align-algorithm",
            "pyramidal-ecc",
            "--json",
        ],
    ) else {
        return;
    };
    assert!(
        result.success,
        "a missing adapter must fall back, not fail -- stderr: {}",
        result.stderr
    );
    assert!(
        result.stderr.to_lowercase().contains("adapter"),
        "stderr must name the missing adapter: {}",
        result.stderr
    );
    assert!(
        result.stderr.to_lowercase().contains("cpu"),
        "stderr must name the cpu fallback: {}",
        result.stderr
    );
    let report: serde_json::Value =
        serde_json::from_str(&result.stdout).expect("--json must parse");
    assert_eq!(report["backend"], "cpu", "report: {report}");
    assert!(output.exists(), "the composite must still be written");
}

/// The fallback is never silent: a run that produced a CPU result with no
/// usable adapter must have printed a message about it.
#[test]
fn fallback_emits_a_message() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_fallback_emits_a_message_cwd");
    let dir = common::tmp_dir("cli_gpu_fallback_emits_a_message");
    let output = dir.join("mantis-512.ffp");
    let Some(result) = run_with_no_adapter(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            output.parent().unwrap().to_str().unwrap(),
            "--algorithm",
            "laplacian",
            "--align-algorithm",
            "pyramidal-ecc",
            "--json",
        ],
    ) else {
        return;
    };
    assert!(result.success, "stderr: {}", result.stderr);
    assert!(
        !result.stderr.trim().is_empty(),
        "a CPU result produced with no usable adapter must not be silent"
    );
}

/// `--cpu` forces the CPU path even when an adapter is available, and
/// never even attempts (let alone reports) adapter selection.
#[test]
fn no_gpu_flag_forces_cpu_even_with_adapter() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_no_gpu_forces_cpu_cwd");
    let dir = common::tmp_dir("cli_gpu_no_gpu_forces_cpu");
    let output = dir.join("mantis-512.ffp");
    let result = run(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            output.parent().unwrap().to_str().unwrap(),
            "--algorithm",
            "laplacian",
            "--align-algorithm",
            "pyramidal-ecc",
            "--json",
            "--cpu",
        ],
    );
    assert!(result.success, "stderr: {}", result.stderr);
    let report: serde_json::Value =
        serde_json::from_str(&result.stdout).expect("--json must parse");
    assert_eq!(report["backend"], "cpu", "report: {report}");
    assert!(
        result.stderr.contains("--cpu"),
        "stderr must name --cpu as the reason: {}",
        result.stderr
    );
    assert!(
        !result.stderr.to_lowercase().contains("adapter selected"),
        "a forced CPU run must never report an adapter as selected: {}",
        result.stderr
    );
}

/// `--max-vram` is a ceiling only: a value below the probed budget lowers it
/// and reports `Explicit`; a value above it changes nothing, including its
/// provenance. `stack --json` reports both `max_device_bytes_in_flight` and
/// `device_budget_provenance` on the GPU path, and `null` for both on the
/// CPU path.
#[test]
fn max_vram_lowers_never_raises_and_json_reports_both_fields() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_max_vram_cwd");
    let dir = common::tmp_dir("cli_gpu_max_vram");

    let probed_dir = out_dir(&dir, "probed");
    let probed = run_owned(&cwd, &max_vram_stack_args(&probed_dir, &[]));
    assert!(probed.success, "stderr: {}", probed.stderr);
    let probed_report: serde_json::Value =
        serde_json::from_str(&probed.stdout).expect("--json must parse");
    if probed_report["backend"] == "cpu" {
        println!("SKIP: no usable adapter on this machine, cannot exercise --max-vram");
        return;
    }
    let probed_bytes = probed_report["max_device_bytes_in_flight"]
        .as_u64()
        .expect("GPU path must report a non-null max_device_bytes_in_flight");
    assert_ne!(
        probed_report["device_budget_provenance"],
        serde_json::Value::Null,
        "GPU path must report a non-null device_budget_provenance: {probed_report}"
    );

    // A ceiling well below the probed value lowers it and reports Explicit.
    let ceiling: u64 = 256 << 20; // 256MiB -- the probe's own floor.
    assert!(
        ceiling < probed_bytes,
        "fixture assumption: probed budget ({probed_bytes}) must exceed the 256MiB ceiling used below"
    );
    let low_dir = out_dir(&dir, "low");
    let low = run_owned(
        &cwd,
        &max_vram_stack_args(&low_dir, &["--max-vram", "256MiB"]),
    );
    assert!(low.success, "stderr: {}", low.stderr);
    let low_report: serde_json::Value =
        serde_json::from_str(&low.stdout).expect("--json must parse");
    assert_eq!(
        low_report["max_device_bytes_in_flight"], ceiling,
        "report: {low_report}"
    );
    assert_eq!(
        low_report["device_budget_provenance"], "Explicit",
        "report: {low_report}"
    );

    // A ceiling above the probed value changes nothing, provenance included.
    let high_dir = out_dir(&dir, "high");
    let high = run_owned(
        &cwd,
        &max_vram_stack_args(&high_dir, &["--max-vram", "64GiB"]),
    );
    assert!(high.success, "stderr: {}", high.stderr);
    let high_report: serde_json::Value =
        serde_json::from_str(&high.stdout).expect("--json must parse");
    assert_eq!(
        high_report["max_device_bytes_in_flight"], probed_report["max_device_bytes_in_flight"],
        "a ceiling above the probed value must not change it: {high_report}"
    );
    assert_eq!(
        high_report["device_budget_provenance"], probed_report["device_budget_provenance"],
        "a ceiling above the probed value must not change its provenance: {high_report}"
    );

    // CPU path: both fields null.
    let cpu_dir = out_dir(&dir, "cpu");
    let cpu = run_owned(&cwd, &max_vram_stack_args(&cpu_dir, &["--cpu"]));
    assert!(cpu.success, "stderr: {}", cpu.stderr);
    let cpu_report: serde_json::Value =
        serde_json::from_str(&cpu.stdout).expect("--json must parse");
    assert_eq!(
        cpu_report["max_device_bytes_in_flight"],
        serde_json::Value::Null,
        "report: {cpu_report}"
    );
    assert_eq!(
        cpu_report["device_budget_provenance"],
        serde_json::Value::Null,
        "report: {cpu_report}"
    );
}

/// `device_peak_in_flight` is the device budget's own high-water tile count
/// for this run -- distinct from `peak_in_flight`, the host scheduler's own
/// count, which `--max-vram` cannot move. `null` on the CPU path.
#[test]
fn device_peak_in_flight_is_the_device_gates_own_high_water() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_device_peak_in_flight_cwd");
    let dir = common::tmp_dir("cli_gpu_device_peak_in_flight");

    // Uncapped GPU run.
    let uncapped_dir = out_dir(&dir, "uncapped");
    let uncapped = run_owned(
        &cwd,
        &max_vram_stack_args(&uncapped_dir, &four_tile_args(&[])),
    );
    assert!(uncapped.success, "stderr: {}", uncapped.stderr);
    let uncapped_report: serde_json::Value =
        serde_json::from_str(&uncapped.stdout).expect("--json must parse");
    if uncapped_report["backend"] == "cpu" {
        println!("SKIP: no usable adapter on this machine, cannot exercise device_peak_in_flight");
        return;
    }
    let uncapped_peak = uncapped_report["device_peak_in_flight"]
        .as_u64()
        .expect("GPU path must report a non-null device_peak_in_flight");
    assert!(uncapped_peak >= 1, "report: {uncapped_report}");
    let host_peak = uncapped_report["peak_in_flight"]
        .as_u64()
        .expect("report must carry peak_in_flight");
    assert!(
        uncapped_peak <= host_peak,
        "device concurrency must never exceed host concurrency: {uncapped_report}"
    );

    // A cap between one and two tiles' device bytes admits the run to the
    // device one tile at a time, on any machine, without touching the
    // host-side `in_flight_limit`.
    let capped_dir = out_dir(&dir, "capped");
    let capped = run_owned(
        &cwd,
        &max_vram_stack_args(&capped_dir, &four_tile_args(&["--max-vram", ONE_TILE_CAP])),
    );
    assert!(capped.success, "stderr: {}", capped.stderr);
    let capped_report: serde_json::Value =
        serde_json::from_str(&capped.stdout).expect("--json must parse");
    assert_eq!(
        capped_report["device_peak_in_flight"], 1,
        "report: {capped_report}"
    );
    assert_eq!(
        capped_report["in_flight_limit"], uncapped_report["in_flight_limit"],
        "--max-vram must not move the host scheduler's own limit: {capped_report}"
    );

    // `--cpu`: the field is null.
    let cpu_dir = out_dir(&dir, "cpu");
    let cpu = run_owned(
        &cwd,
        &max_vram_stack_args(&cpu_dir, &four_tile_args(&["--cpu"])),
    );
    assert!(cpu.success, "stderr: {}", cpu.stderr);
    let cpu_report: serde_json::Value =
        serde_json::from_str(&cpu.stdout).expect("--json must parse");
    assert_eq!(
        cpu_report["device_peak_in_flight"],
        serde_json::Value::Null,
        "report: {cpu_report}"
    );
}

/// One tile above the device budget runs on the host, chosen at plan time: a
/// run capped at 1 MiB exits 0, reports the CPU backend and no device
/// figures, names the fallback on stderr and in `gpu_fallback`, and writes
/// the planes a `--cpu` run writes.
#[test]
fn a_device_budget_below_one_tile_falls_back_to_the_cpu_path() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_budget_fallback_cwd");
    let dir = common::tmp_dir("cli_gpu_budget_fallback");
    let capped_dir = out_dir(&dir, "capped");
    let cpu_dir = out_dir(&dir, "cpu");

    let capped = run_owned(
        &cwd,
        &max_vram_stack_args(&capped_dir, &["--max-vram", "1MiB"]),
    );
    assert!(capped.success, "stderr: {}", capped.stderr);
    if !capped.stderr.contains("using the GPU path") {
        println!("SKIP: no usable adapter on this machine, cannot exercise the device fallback");
        return;
    }
    let report: serde_json::Value =
        serde_json::from_str(&capped.stdout).expect("--json must parse");
    assert_eq!(report["backend"], "cpu", "report: {report}");
    for key in [
        "max_device_bytes_in_flight",
        "device_budget_provenance",
        "device_peak_in_flight",
    ] {
        assert_eq!(report[key], serde_json::Value::Null, "{key} in {report}");
    }
    let reason = report["gpu_fallback"]
        .as_str()
        .expect("a fallback run must name its reason");
    assert!(reason.contains("CPU path"), "reason: {reason}");
    assert!(
        capped.stderr.contains(reason),
        "stderr must carry the reason: {}",
        capped.stderr
    );

    let cpu = run_owned(&cwd, &max_vram_stack_args(&cpu_dir, &["--cpu"]));
    assert!(cpu.success, "cpu run stderr: {}", cpu.stderr);
    let cpu_report: serde_json::Value =
        serde_json::from_str(&cpu.stdout).expect("--json must parse");
    assert_eq!(
        cpu_report["gpu_fallback"],
        serde_json::Value::Null,
        "report: {cpu_report}"
    );

    let (capped_composite, capped_zmap) = export_both(&cwd, &capped_dir.join("mantis-512.ffp"));
    let (cpu_composite, cpu_zmap) = export_both(&cwd, &cpu_dir.join("mantis-512.ffp"));
    assert_eq!(
        std::fs::read(&capped_composite).expect("read capped composite"),
        std::fs::read(&cpu_composite).expect("read cpu composite"),
        "the fallback composite must equal a --cpu run's"
    );
    assert_eq!(
        std::fs::read(&capped_zmap).expect("read capped zmap"),
        std::fs::read(&cpu_zmap).expect("read cpu zmap"),
        "the fallback Z-Map must equal a --cpu run's"
    );
}

/// Builds a two-group `stack` root: `a-many-tiles/` (the 8 frames of
/// `fixtures/mantis-512/frames`, several tiles at the tile size the tests
/// pass) and `b-one-tile/` (the 3 frames of `fixtures/mantis-64/frames`, one
/// tile at any tile size). No frame carries a capture time, so `propose`
/// groups by directory, and its depth-first bytewise walk yields exactly
/// these two groups, `a-many-tiles` first.
fn build_two_group_root(parent: &Path) -> PathBuf {
    let root = parent.join("in");
    let mantis_64 = mantis_512_dir().with_file_name("mantis-64");
    for (name, source) in [
        ("a-many-tiles", mantis_512_dir()),
        ("b-one-tile", mantis_64),
    ] {
        let group = root.join(name);
        std::fs::create_dir_all(&group).expect("group directory must be creatable");
        for entry in std::fs::read_dir(source.join("frames")).expect("fixture frames dir") {
            let src = entry.expect("fixture frame entry").path();
            if src.extension().and_then(|e| e.to_str()) == Some("tif") {
                let name = src.file_name().expect("fixture frame must have a name");
                std::fs::copy(&src, group.join(name)).expect("frame copy must succeed");
            }
        }
    }
    root
}

/// Two groups in one `stack` invocation report independent device peaks, not
/// a running maximum: the many-tile group admits two or more tiles to the
/// device at once, then the one-tile group, which can never have two in
/// flight, reports exactly 1.
#[test]
fn device_peak_in_flight_is_scoped_to_its_own_group() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_device_peak_two_group_cwd");
    let in_holder = common::tmp_dir("cli_gpu_device_peak_two_group_in");
    let out_holder = common::tmp_dir("cli_gpu_device_peak_two_group_out");
    let root = build_two_group_root(&in_holder);
    let out = out_dir(&out_holder, "out");

    let output = run(
        &cwd,
        &[
            "stack",
            root.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--algorithm",
            "laplacian",
            "--no-align",
            "--no-crop",
            "--tile-size",
            "448",
            "--json",
            "--gpu",
        ],
    );
    assert!(output.success, "stderr: {}", output.stderr);
    let doc: serde_json::Value = serde_json::from_str(&output.stdout).expect("--json must parse");
    assert!(doc.get("format").is_none(), "doc: {doc}");
    let groups = doc["groups"].as_array().expect("groups must be an array");

    if groups[0]["backend"] == "cpu" {
        println!("SKIP: no usable adapter on this machine, cannot exercise device_peak_in_flight");
        return;
    }
    if groups[0]["in_flight_limit"].as_u64().unwrap_or(0) < 2 {
        println!(
            "SKIP: host scheduler caps this machine at one in-flight tile, no per-group difference is observable"
        );
        return;
    }

    assert_eq!(groups.len(), 2, "doc: {doc}");
    let many_peak = groups[0]["device_peak_in_flight"]
        .as_u64()
        .expect("the many-tile group must report a non-null device_peak_in_flight");
    let one_peak = groups[1]["device_peak_in_flight"]
        .as_u64()
        .expect("the one-tile group must report a non-null device_peak_in_flight");
    assert!(
        many_peak >= 2,
        "the many-tile group must admit two tiles at once: {doc}"
    );
    assert_eq!(
        one_peak, 1,
        "the one-tile group's own peak, not a running maximum: {doc}"
    );
}

/// The JSON Lines log a spawned run writes under its own data directory.
fn log_path(data_dir: &Path) -> PathBuf {
    data_dir
        .join("focusforge")
        .join("logs")
        .join("focusforge.jsonl")
}

/// `stack` over the standard fixture with alignment off and a tile size
/// small enough to plan several tiles -- the shape both sides of the
/// device-loss comparison run with. Alignment off means identity transforms
/// on both sides, so the per-kernel one-LSB claim and the exact-Z-Map claim
/// apply directly instead of through real alignment's near-tie
/// disagreements.
fn device_loss_stack_args(output_dir: &Path, extra: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "stack".to_string(),
        mantis_512_dir().to_str().unwrap().to_string(),
        "-o".to_string(),
        output_dir.to_str().unwrap().to_string(),
        "--algorithm".to_string(),
        "laplacian".to_string(),
        "--no-align".to_string(),
        // Four tiles, so destroying the device after the first leaves work
        // for the host.
        "--json".to_string(),
    ];
    args.extend(FOUR_TILE_ARGS.iter().map(|s| s.to_string()));
    args.extend(extra.iter().map(|s| s.to_string()));
    force_gpu_unless_cpu(&mut args);
    args
}

/// A device destroyed after the first fused tile finishes the run on the
/// host: exit 0, the loss and its reason in the log, the frame tiles the
/// host path actually read reported, and both planes equal to a host-only
/// run's.
#[test]
fn device_lost_falls_back() {
    let Some((cwd, dir)) = run_with_device_lost("cli_gpu_device_lost", ONE_TILE_CAP, &[]) else {
        return;
    };
    assert_matches_host_run(&cwd, &out_dir(&dir, "gpu"), &out_dir(&dir, "cpu"));
}

/// [`device_lost_falls_back`] with range projection on: the host finishes the
/// tiles after the first, and they equal a host-only run's byte for byte;
/// the device-fused tile (the top-left quarter of the 2 x 2 plan) stays
/// within 2 LSB of it, the unwarped bound against a CPU run, and the Z-Maps
/// are identical.
#[test]
fn device_lost_with_range_projection_falls_back() {
    let Some((cwd, dir)) = run_with_device_lost(
        "cli_gpu_device_lost_projection",
        ONE_PROJECTED_TILE_CAP,
        &["--set", "range-projection=true"],
    ) else {
        return;
    };
    let (gpu_dir, cpu_dir) = (out_dir(&dir, "gpu"), out_dir(&dir, "cpu"));
    let cpu = run_owned(
        &cwd,
        &device_loss_stack_args(&cpu_dir, &["--cpu", "--set", "range-projection=true"]),
    );
    assert!(cpu.success, "cpu run stderr: {}", cpu.stderr);
    let (gpu_composite, gpu_zmap) = export_both(&cwd, &gpu_dir.join("mantis-512.ffp"));
    let (cpu_composite, cpu_zmap) = export_both(&cwd, &cpu_dir.join("mantis-512.ffp"));
    let (gpu_samples, width, height, spp) = read_whole(&gpu_composite);
    let (cpu_samples, ..) = read_whole(&cpu_composite);
    let (width, spp) = (width as usize, spp as usize);
    let (mut worst, mut differing) = (0i32, 0usize);
    for (i, (&g, &c)) in gpu_samples.iter().zip(&cpu_samples).enumerate() {
        let delta = (i32::from(g) - i32::from(c)).abs();
        if delta == 0 {
            continue;
        }
        let pixel = i / spp;
        let (x, y) = (pixel % width, pixel / width);
        assert!(
            x < width / 2 && y < height as usize / 2,
            "a host-finished tile differs from the host-only run at ({x}, {y})"
        );
        worst = worst.max(delta);
        differing += usize::from(delta > 1);
    }
    println!("device tile: worst |delta| {worst}, {differing} samples beyond 1 LSB");
    assert!(worst <= 2, "device tile worst delta {worst}");
    assert_eq!(
        std::fs::read(&gpu_zmap).expect("read gpu zmap"),
        std::fs::read(&cpu_zmap).expect("read cpu zmap"),
        "the Z-Map must be identical on both sides"
    );
}

/// A run with range projection on that is handed a device fuses every tile
/// there and reports no fallback.
#[test]
fn range_projection_stays_on_the_device() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_projection_device_cwd");
    let dir = common::tmp_dir("cli_gpu_projection_device");
    let frames = mantis_512_dir().with_file_name("mantis-64").join("frames");
    let out = run(
        &cwd,
        &[
            "stack",
            frames.to_str().unwrap(),
            "-o",
            dir.to_str().unwrap(),
            "--algorithm",
            "laplacian",
            "--align-algorithm",
            "dummy-align",
            "--set",
            "range-projection=true",
            "--json",
            "--gpu",
        ],
    );
    let report = json_of(&out);
    assert!(!out.stderr.contains("no GPU kernel"), "{}", out.stderr);
    assert_ne!(report["backend"], "cpu", "{report}");
    assert!(report["gpu_fallback"].is_null(), "{report}");
    assert_eq!(report["frame_tiles_read"], 0, "{report}");
}

/// Runs the four-tile plan with the device destroyed after the first fused
/// tile and `extra` appended, asserts the run finished on the host and
/// reported the loss, and returns the working directory and the one holding
/// the run's `gpu` output directory; `None` where the run cannot be pinned.
fn run_with_device_lost(
    label: &str,
    cap: &str,
    extra: &[&str],
) -> Option<(common::TmpDir, common::TmpDir)> {
    let _device = device_lock();
    if !cfg!(target_os = "linux") {
        println!("SKIP: pinning the run to one CPU uses taskset, which only exists on Linux");
        return None;
    }
    let cwd = common::tmp_dir(&format!("{label}_cwd"));
    let dir = common::tmp_dir(label);
    let gpu_dir = out_dir(&dir, "gpu");

    // One CPU leaves the tile scheduler one worker, and a 2x2 plan has no
    // middle tile or row, so the tiles run in plan order: tile 0 is the one fused on the device before it is lost, and
    // it is the tile whose composite stays within 1 LSB of the host's.
    let cli = common::cli_bin(label);
    let data_dir = common::data_dir_of(&cli);
    let mut cmd = Command::new("taskset");
    cmd.args(["-c", "0"]).arg(cli.get_program()).envs(
        cli.get_envs()
            .filter_map(|(key, value)| Some((key, value?))),
    );
    // A device budget between one and two tiles' footprints keeps one tile
    // in flight, so the first tile is genuinely finished -- and the device
    // genuinely destroyed -- before the second is dispatched. Without it all
    // four tiles are in flight at once and the destroy lands after the last
    // of them has already been fused.
    let gpu_args = device_loss_stack_args(&gpu_dir, &[&["--max-vram", cap], extra].concat());
    let gpu = CliOutput::from(
        cmd.args(gpu_args.iter().map(String::as_str))
            .current_dir(&*cwd)
            .env("FF_FORCE_DEVICE_LOST", "1")
            .output()
            .expect("failed to run the CLI under taskset"),
    );
    assert!(
        gpu.success,
        "a lost device must still finish the run -- stderr: {}",
        gpu.stderr
    );
    let gpu_report: serde_json::Value =
        serde_json::from_str(&gpu.stdout).expect("gpu run --json must parse");
    assert_ne!(
        gpu_report["backend"], "cpu",
        "the run must have started on the GPU path: {gpu_report}"
    );
    assert!(
        gpu_report["frame_tiles_read"]
            .as_u64()
            .is_some_and(|read| read > 0),
        "the tiles finished on the host must be counted: {gpu_report}"
    );
    let fallback = gpu_report["gpu_fallback"]
        .as_str()
        .unwrap_or_else(|| panic!("a mid-run loss must be reported: {gpu_report}"));
    for part in [
        "graphics device lost in fuse at tile index 1",
        "Destroyed",
        "the host fused 3 of 4 tiles",
    ] {
        assert!(fallback.contains(part), "{part:?} not in {fallback:?}");
    }
    for key in [
        "max_device_bytes_in_flight",
        "device_budget_provenance",
        "device_peak_in_flight",
    ] {
        assert!(
            !gpu_report[key].is_null(),
            "tile 0 fused on the device, so {key} stays: {gpu_report}"
        );
    }

    let log = std::fs::read_to_string(log_path(&data_dir)).expect("the run must write a log");
    assert!(
        log.contains("graphics device lost"),
        "the log must name the device loss: {log}"
    );
    assert!(
        log.contains("Destroyed"),
        "the log must carry the loss's reason: {log}"
    );

    Some((cwd, dir))
}

/// A device destroyed inside a fuse tile's readback, between its map and its
/// read, while all four tiles are in flight on several threads: the tile that
/// was reading and every tile after it finish on the host. The run exits 0
/// with no panic text and no crash report, and matches a host-only run.
#[test]
fn device_lost_mid_readback() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_device_lost_readback_cwd");
    let dir = common::tmp_dir("cli_gpu_device_lost_readback");
    let gpu_dir = out_dir(&dir, "gpu");
    let cpu_dir = out_dir(&dir, "cpu");

    let mut cmd = common::cli_bin("cli_gpu_device_lost_readback");
    let data_dir = common::data_dir_of(&cmd);
    let gpu = CliOutput::from(
        cmd.args(
            device_loss_stack_args(&gpu_dir, &[])
                .iter()
                .map(String::as_str),
        )
        .current_dir(&*cwd)
        .env("FF_FORCE_DEVICE_LOST_IN_READBACK", "2")
        .output()
        .expect("failed to run binary"),
    );
    assert!(
        gpu.success,
        "a device lost inside a readback must still finish the run -- stderr: {}",
        gpu.stderr
    );
    assert!(
        !gpu.stderr.contains("panicked"),
        "the readback panic must stay silent: {}",
        gpu.stderr
    );
    let crashes = data_dir.join("focusforge").join("crashes");
    assert!(
        !crashes.exists() || std::fs::read_dir(&crashes).unwrap().next().is_none(),
        "no crash report may be written: {crashes:?}"
    );

    let log = std::fs::read_to_string(log_path(&data_dir)).expect("the run must write a log");
    assert!(
        log.contains("graphics device lost; the tiles still to do run on the host"),
        "the log must say the tiles continue on the host: {log}"
    );

    assert_matches_host_run(&cwd, &gpu_dir, &cpu_dir);
}

/// A device destroyed inside a fuse tile's queue write, where wgpu panics,
/// while all four tiles are in flight on several threads: the tile that was
/// writing and every tile after it finish on the host. The run exits 0 with no
/// panic text and no crash report, and matches a host-only run.
#[test]
fn device_lost_mid_upload() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_device_lost_upload_cwd");
    let dir = common::tmp_dir("cli_gpu_device_lost_upload");
    let gpu_dir = out_dir(&dir, "gpu");
    let cpu_dir = out_dir(&dir, "cpu");

    let mut cmd = common::cli_bin("cli_gpu_device_lost_upload");
    let data_dir = common::data_dir_of(&cmd);
    let gpu = CliOutput::from(
        cmd.args(
            device_loss_stack_args(&gpu_dir, &[])
                .iter()
                .map(String::as_str),
        )
        .current_dir(&*cwd)
        .env("FF_FORCE_DEVICE_LOST_IN_UPLOAD", "2")
        .output()
        .expect("failed to run binary"),
    );
    assert!(
        gpu.success,
        "a device lost inside a queue write must still finish the run -- stderr: {}",
        gpu.stderr
    );
    assert!(
        !gpu.stderr.contains("panicked"),
        "the queue-write panic must stay silent: {}",
        gpu.stderr
    );
    assert!(
        !gpu.stderr.contains("job segment thread must not panic"),
        "a tile thread must not take the job down: {}",
        gpu.stderr
    );
    let crashes = data_dir.join("focusforge").join("crashes");
    assert!(
        !crashes.exists() || std::fs::read_dir(&crashes).unwrap().next().is_none(),
        "no crash report may be written: {crashes:?}"
    );

    let log = std::fs::read_to_string(log_path(&data_dir)).expect("the run must write a log");
    assert!(
        log.contains("graphics device lost; the tiles still to do run on the host"),
        "the log must say the tiles continue on the host: {log}"
    );
    let records: Vec<serde_json::Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).expect("every log line is a JSON record"))
        .collect();
    let message_has = |record: &serde_json::Value, text: &str| {
        record["message"].as_str().is_some_and(|m| m.contains(text))
    };
    let lost: Vec<usize> = (0..records.len())
        .filter(|&i| message_has(&records[i], "graphics device lost;"))
        .collect();
    assert_eq!(lost.len(), 1, "exactly one loss line: {log}");
    assert!(
        !records[lost[0]..].iter().any(|record| {
            record["level"] == "ERROR" && message_has(record, "graphics kernel failed validation")
        }),
        "no validation error is logged at ERROR after the loss: {log}"
    );

    assert_matches_host_run(&cwd, &gpu_dir, &cpu_dir);
}

/// Runs the `--cpu` twin of a device-loss run into `cpu_dir` and asserts that
/// the run in `gpu_dir` has a composite within 1 LSB of it and an identical
/// Z-Map.
fn assert_matches_host_run(cwd: &Path, gpu_dir: &Path, cpu_dir: &Path) {
    let cpu = run_owned(cwd, &device_loss_stack_args(cpu_dir, &["--cpu"]));
    assert!(cpu.success, "cpu run stderr: {}", cpu.stderr);

    let (gpu_composite, gpu_zmap) = export_both(cwd, &gpu_dir.join("mantis-512.ffp"));
    let (cpu_composite, cpu_zmap) = export_both(cwd, &cpu_dir.join("mantis-512.ffp"));

    let (gpu_samples, gpu_w, gpu_h, gpu_spp) = read_whole(&gpu_composite);
    let (cpu_samples, cpu_w, cpu_h, cpu_spp) = read_whole(&cpu_composite);
    assert_eq!((gpu_w, gpu_h, gpu_spp), (cpu_w, cpu_h, cpu_spp));
    let diff = max_abs_diff(&gpu_samples, &cpu_samples);
    assert!(
        diff <= 1,
        "a run finished on the host must stay within 1 LSB of a host-only run, got {diff}"
    );

    assert_eq!(
        std::fs::read(&gpu_zmap).expect("read gpu zmap"),
        std::fs::read(&cpu_zmap).expect("read cpu zmap"),
        "the Z-Map must be identical on both sides"
    );
}

/// An equalized run on a real adapter applies the same gains as with
/// `--cpu`. Near-tie winners move single samples by hundreds of LSB, so
/// parity is judged on the mean level equalization shifts each composite
/// by, with a target above the stack's own mean so the shift is real; a path
/// whose reader lacks the gain shifts by zero.
#[test]
fn equalized_stack_gpu_matches_no_gpu() {
    let _device = device_lock();
    /// Per-sample bound between the two equalized composites, the same
    /// measured near-tie bound as `stack_gpu_matches_stack_no_gpu`.
    const TOLERANCE: i32 = 512;
    /// At a target of +0.2 stops the CPU path's equalized mean sat 5 420.4 LSB
    /// above its unequalized one; a shift under this is not equalization.
    const MIN_SHIFT: f64 = 1000.0;
    /// How far the two paths' shifts may differ, as a share of the CPU's.
    const SHIFT_AGREEMENT: f64 = 0.1;

    let cwd = common::tmp_dir("cli_gpu_equalized_cwd");
    let dir = common::tmp_dir("cli_gpu_equalized");
    let composite = |name: &str, extra: &[&str]| {
        let out = out_dir(&dir, name);
        let result = run_owned(&cwd, &device_loss_stack_args(&out, extra));
        assert!(result.success, "{name} run stderr: {}", result.stderr);
        let report: serde_json::Value =
            serde_json::from_str(&result.stdout).expect("--json must parse");
        let (samples, ..) = read_whole(&export_to_composite_tif(&cwd, &out.join("mantis-512.ffp")));
        (samples, report)
    };
    let mean =
        |samples: &[u16]| samples.iter().map(|&s| f64::from(s)).sum::<f64>() / samples.len() as f64;
    let on = ["--set", "equalize=true", "--set", "equalize-target=0.2"];

    let (gpu_off, gpu_off_report) = composite("gpu-off", &[]);
    let (gpu_on, gpu_on_report) = composite("gpu-on", &on);
    let (cpu_off, _) = composite("cpu-off", &["--cpu"]);
    let (cpu_on, cpu_on_report) = composite("cpu-on", &[&["--cpu"], &on[..]].concat());

    assert_ne!(gpu_on_report["backend"], "cpu", "{gpu_on_report}");
    assert_ne!(gpu_off_report["backend"], "cpu", "{gpu_off_report}");
    assert!(!gpu_on_report["equalization"].is_null(), "{gpu_on_report}");
    assert_eq!(gpu_on_report["equalization"], cpu_on_report["equalization"]);

    let shift_cpu = mean(&cpu_on) - mean(&cpu_off);
    let shift_gpu = mean(&gpu_on) - mean(&gpu_off);
    eprintln!(
        "equalization shifts the composite mean by {shift_cpu:.2} (cpu), {shift_gpu:.2} (gpu)"
    );
    assert!(
        shift_cpu.abs() >= MIN_SHIFT,
        "the cpu run's equalization shifted its composite by only {shift_cpu:.2}"
    );
    assert!(
        (shift_gpu - shift_cpu).abs() <= SHIFT_AGREEMENT * shift_cpu.abs(),
        "equalization shifted the gpu composite by {shift_gpu:.2}, the cpu one by {shift_cpu:.2}"
    );
    let worst = max_abs_diff(&gpu_on, &cpu_on);
    assert!(
        worst <= TOLERANCE,
        "equalized gpu and cpu composites differ by up to {worst} LSB, tolerance is {TOLERANCE}"
    );
}

/// The adapter and its limits are recorded once per process, whatever the
/// number of stacks, and neither record reaches stderr -- the one
/// `adapter selected: ` line stays the whole of a run's adapter output
/// there.
#[test]
fn adapter_logged_once() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_adapter_logged_cwd");
    let in_holder = common::tmp_dir("cli_gpu_adapter_logged_in");
    let out_holder = common::tmp_dir("cli_gpu_adapter_logged_out");
    let root = build_two_group_root(&in_holder);
    let out = out_dir(&out_holder, "out");

    let mut cmd = common::cli_bin("cli_gpu_adapter_logged");
    let data_dir = common::data_dir_of(&cmd);
    let output = CliOutput::from(
        cmd.args([
            "stack",
            root.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--algorithm",
            "laplacian",
            "--no-align",
            "--json",
            "--gpu",
        ])
        .current_dir(&*cwd)
        .output()
        .expect("failed to run binary"),
    );
    assert!(output.success, "stderr: {}", output.stderr);

    let log = std::fs::read_to_string(log_path(&data_dir)).expect("the run must write a log");
    assert_eq!(
        log.matches("graphics adapter selected").count(),
        1,
        "a two-group batch must record the adapter exactly once: {log}"
    );
    assert_eq!(
        log.matches("graphics adapter and device limits").count(),
        1,
        "a two-group batch must record the limits exactly once: {log}"
    );
    assert_eq!(
        output.stderr.matches("adapter selected: ").count(),
        1,
        "stderr must still carry exactly one adapter line: {}",
        output.stderr
    );
}

/// Frame shifts of the synthetic align stacks, in pixels.
const ALIGN_SHIFTS: [(f64, f64); 3] = [(0.0, 0.0), (3.5, -2.25), (-4.75, 6.5)];

/// A 3-frame 1400x1400 stack: its level-0 solve region clears the 1,000,000 px
/// threshold for the GPU path.
fn large_synthetic_stack(name: &str) -> common::TmpDir {
    let dir = common::tmp_dir(name);
    common::write_synthetic_stack(&dir, 1400, 1400, &ALIGN_SHIFTS);
    dir
}

/// `align --json --algorithm pyramidal-ecc` over `input` plus `extra`;
/// `cmd` carries any env the test sets.
fn align_json(
    mut cmd: Command,
    cwd: &Path,
    input: &Path,
    extra: &[&str],
) -> (CliOutput, serde_json::Value) {
    let mut args = vec![
        "align",
        input.to_str().unwrap(),
        "--algorithm",
        "pyramidal-ecc",
        "--json",
    ];
    args.extend_from_slice(extra);
    let out = common::run_in(&mut cmd, cwd, &args);
    let report = serde_json::from_str(&out.stdout).unwrap_or(serde_json::Value::Null);
    (out, report)
}

/// Translation mode keeps the debug-build CPU side of the synthetic runs short.
const TRANSLATION: [&str; 2] = ["--set", "mode=translation"];

/// A level large enough for the GPU path runs on the adapter, and the
/// alignment agrees with the CPU run to the geometric budget.
#[test]
fn align_large_synthetic_stack_uses_the_gpu() {
    let _device = device_lock();
    const CORNER_BUDGET: f64 = 0.04;
    let cwd = common::tmp_dir("cli_gpu_align_large_cwd");
    let input = large_synthetic_stack("cli_gpu_align_large_in");

    let (gpu, gpu_report) = align_json(bin(), &cwd, &input, &TRANSLATION);
    assert!(gpu.success, "gpu align stderr: {}", gpu.stderr);
    let mut cpu_args = TRANSLATION.to_vec();
    cpu_args.push("--cpu");
    let (cpu, cpu_report) = align_json(bin(), &cwd, &input, &cpu_args);
    assert!(cpu.success, "cpu align stderr: {}", cpu.stderr);

    let backend = gpu_report["align_backend"]
        .as_str()
        .expect("the report must name the align backend");
    assert_ne!(backend, "cpu", "a 1400x1400 stack must run on the adapter");
    assert_eq!(cpu_report["align_backend"], "cpu");

    let (gpu_frames, cpu_frames) = (
        gpu_report["alignments"].as_array().unwrap(),
        cpu_report["alignments"].as_array().unwrap(),
    );
    assert_eq!(gpu_frames.len(), cpu_frames.len());
    for (g, c) in gpu_frames.iter().zip(cpu_frames) {
        assert_eq!(g["status"], c["status"], "statuses must agree: {g} vs {c}");
        for key in ["tx", "ty"] {
            let (g, c) = (g[key].as_f64().unwrap(), c[key].as_f64().unwrap());
            assert!(
                (g - c).abs() <= CORNER_BUDGET,
                "{key}: gpu {g} against cpu {c} exceeds {CORNER_BUDGET} px"
            );
        }
    }
}

/// A device destroyed during the first ECC iteration reruns the whole stage
/// on the CPU: the result is the `--cpu` result, exactly.
#[test]
fn align_reruns_on_cpu_after_device_loss() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_align_loss_cwd");
    let input = large_synthetic_stack("cli_gpu_align_loss_in");

    let mut lossy = bin();
    lossy.env("FF_FORCE_DEVICE_LOST", "1");
    let (lost, lost_report) = align_json(lossy, &cwd, &input, &TRANSLATION);
    assert!(
        lost.success,
        "a lost device must still finish: {}",
        lost.stderr
    );
    assert_eq!(
        lost_report["align_backend"], "cpu",
        "stderr: {}\nreport: {lost_report}",
        lost.stderr
    );
    assert!(
        lost.stderr.contains("reran on the CPU"),
        "stderr must give the loss reason: {}",
        lost.stderr
    );

    let mut cpu_args = TRANSLATION.to_vec();
    cpu_args.push("--cpu");
    let (cpu, cpu_report) = align_json(bin(), &cwd, &input, &cpu_args);
    assert!(cpu.success, "cpu align stderr: {}", cpu.stderr);
    assert_eq!(
        lost_report["alignments"], cpu_report["alignments"],
        "every transform must equal the CPU run's"
    );
}

/// `run_owned` with `FF_FORCE_OUT_OF_MEMORY` set to `forced`.
fn run_forced_out_of_memory(cwd: &Path, args: &[String], forced: &str) -> CliOutput {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut cmd = bin();
    cmd.env("FF_FORCE_OUT_OF_MEMORY", forced);
    common::run_in(&mut cmd, cwd, &refs)
}

/// A four-tile `stack` of `algorithm` into `output_dir`, aligned or not, with
/// the device budget `cap` and `extra` appended.
fn out_of_memory_stack_args(
    output_dir: &Path,
    algorithm: &str,
    aligned: bool,
    cap: &str,
    extra: &[&str],
) -> Vec<String> {
    let mut args = device_loss_stack_args(output_dir, &["--max-vram", cap]);
    let position = args
        .iter()
        .position(|arg| arg == "laplacian")
        .expect("the device-loss arguments name laplacian");
    args[position] = algorithm.to_string();
    if aligned {
        args.retain(|arg| arg != "--no-align");
    }
    if algorithm != "laplacian" {
        // Only the Laplacian pyramid has a `levels` setting, and only it
        // needs a tile past the 512 px frame to clear its margin: a
        // smaller tile plans four tiles.
        let levels = args
            .iter()
            .position(|arg| arg == "levels=5")
            .expect("the four-tile arguments set the pyramid levels");
        args.drain(levels - 1..=levels);
        let size = args
            .iter()
            .position(|arg| arg == "576")
            .expect("the four-tile arguments set the tile size");
        args[size] = "256".to_string();
    }
    args.extend(extra.iter().map(|s| s.to_string()));
    args
}

fn json_of(run: &CliOutput) -> serde_json::Value {
    assert!(run.success, "run failed: {}", run.stderr);
    serde_json::from_str(&run.stdout).expect("--json must parse")
}

/// The second device attempt of a run refused once: the tiles in flight fall
/// from their count, the refused tile runs again on the device, every tile is
/// fused there, and the exported composite and Z-Map are the unforced run's
/// byte for byte.
#[test]
fn forced_out_of_memory_recovers_on_the_device() {
    assert_recovers_on_the_device(
        "cli_gpu_oom_recovers",
        &[
            ("laplacian", &[], ONE_TILE_CAP),
            ("weighted-average", &[], ONE_TILE_CAP),
            ("depth-map", &[], ONE_TILE_CAP),
        ],
    );
}

/// [`forced_out_of_memory_recovers_on_the_device`] with range projection on.
#[test]
fn forced_out_of_memory_with_range_projection_recovers_on_the_device() {
    assert_recovers_on_the_device(
        "cli_gpu_oom_recovers_projection",
        &[(
            "laplacian",
            &["--set", "range-projection=true"],
            ONE_PROJECTED_TILE_CAP,
        )],
    );
}

/// Runs each `(algorithm, extra arguments, device cap)` of `variants`, aligned
/// and not, once unforced and once with the second device attempt refused.
fn assert_recovers_on_the_device(label: &str, variants: &[(&str, &[&str], &str)]) {
    let _device = device_lock();
    let cwd = common::tmp_dir(&format!("{label}_cwd"));
    let dir = common::tmp_dir(label);
    for (n, &(algorithm, extra, cap)) in variants.iter().enumerate() {
        for aligned in [false, true] {
            let label = format!("{algorithm} {extra:?} aligned={aligned}");
            let (base_dir, forced_dir) = (
                out_dir(&dir, &format!("base-{n}-{aligned}")),
                out_dir(&dir, &format!("forced-{n}-{aligned}")),
            );
            let base = run_owned(
                &cwd,
                &out_of_memory_stack_args(&base_dir, algorithm, aligned, cap, extra),
            );
            let forced = run_forced_out_of_memory(
                &cwd,
                &out_of_memory_stack_args(&forced_dir, algorithm, aligned, cap, extra),
                "2",
            );
            let (base_report, forced_report) = (json_of(&base), json_of(&forced));
            assert!(
                !base.stderr.contains("ran out of device memory"),
                "{label}: the unforced run names a reduction: {}",
                base.stderr
            );
            assert!(
                forced
                    .stderr
                    .contains("GPU ran out of device memory in fuse; tiles in flight"),
                "{label}: stderr names no reduction: {}",
                forced.stderr
            );
            assert!(
                forced_report["gpu_fallback"].is_null(),
                "{label}: a device recovery is no fallback: {forced_report}"
            );
            for report in [&base_report, &forced_report] {
                assert_ne!(report["backend"], "cpu", "{label}: {report}");
                assert_eq!(report["frame_tiles_read"], 0, "{label}: a host tile ran");
            }
            let (base_composite, base_zmap) = export_both(&cwd, &base_dir.join("mantis-512.ffp"));
            let (forced_composite, forced_zmap) =
                export_both(&cwd, &forced_dir.join("mantis-512.ffp"));
            for (what, a, b) in [
                ("composite", &base_composite, &forced_composite),
                ("Z-Map", &base_zmap, &forced_zmap),
            ] {
                assert_eq!(
                    std::fs::read(a).expect("read unforced output"),
                    std::fs::read(b).expect("read forced output"),
                    "{label}: the {what} differs from the unforced run's"
                );
            }
        }
    }
}

/// Every attempt from the second on refused: the refused tile and every later
/// one finish on the host, the run exits 0, and the result stays within 1 LSB
/// of the host run with an identical Z-Map. A run that never touches the
/// device is not affected by the hook.
#[test]
fn forced_out_of_memory_at_one_tile_finishes_on_the_cpu() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_oom_one_tile_cwd");
    let dir = common::tmp_dir("cli_gpu_oom_one_tile");
    let gpu_dir = out_dir(&dir, "gpu");
    let args = out_of_memory_stack_args(&gpu_dir, "laplacian", false, ONE_TILE_CAP, &[]);
    let gpu = run_forced_out_of_memory(&cwd, &args, "2..");
    let report = json_of(&gpu);
    let fallback = report["gpu_fallback"]
        .as_str()
        .unwrap_or_else(|| panic!("a host finish is reported: {report}\n{}", gpu.stderr));
    for part in [
        "GPU ran out of device memory in fuse",
        "the host fused 3 of 4 tiles",
    ] {
        assert!(fallback.contains(part), "{part:?} not in {fallback:?}");
        assert!(gpu.stderr.contains(part), "{part:?} not in {}", gpu.stderr);
    }
    assert!(
        report["frame_tiles_read"].as_u64().is_some_and(|n| n > 0),
        "the host tiles are counted: {report}"
    );
    assert_matches_host_run(&cwd, &gpu_dir, &out_dir(&dir, "cpu"));

    let cpu_args = device_loss_stack_args(&out_dir(&dir, "cpu-forced"), &["--cpu"]);
    let cpu = run_forced_out_of_memory(&cwd, &cpu_args, "1..");
    assert_eq!(json_of(&cpu)["backend"], "cpu");
    assert!(!cpu.stderr.contains("ran out of device memory"));
}

/// A refusal in the alignment's device work reruns the whole stage on the CPU
/// and says so; the result is the `--cpu` result, exactly. Prints the forced
/// and the unforced align-stage seconds.
#[test]
fn forced_out_of_memory_in_alignment_reruns_on_the_cpu() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_align_oom_cwd");
    let input = large_synthetic_stack("cli_gpu_align_oom_in");

    let mut refused = bin();
    refused.env("FF_FORCE_OUT_OF_MEMORY", "1");
    let (forced, forced_report) = align_json(refused, &cwd, &input, &TRANSLATION);
    assert!(
        forced.success,
        "a refusal must still finish: {}",
        forced.stderr
    );
    assert_eq!(
        forced_report["align_backend"], "cpu",
        "stderr: {}\nreport: {forced_report}",
        forced.stderr
    );
    assert!(
        forced.stderr.contains("reran on the CPU"),
        "stderr must say the stage reran: {}",
        forced.stderr
    );
    let (plain, plain_report) = align_json(bin(), &cwd, &input, &TRANSLATION);
    assert!(plain.success, "unforced align stderr: {}", plain.stderr);
    println!(
        "align stage seconds: forced {}, unforced {}",
        forced_report["stages"]["align"], plain_report["stages"]["align"]
    );

    let mut cpu_args = TRANSLATION.to_vec();
    cpu_args.push("--cpu");
    let (cpu, cpu_report) = align_json(bin(), &cwd, &input, &cpu_args);
    assert!(cpu.success, "cpu align stderr: {}", cpu.stderr);
    assert_eq!(forced_report["alignments"], cpu_report["alignments"]);
}

/// A device destroyed inside the first ECC queue write, where wgpu panics,
/// reruns the whole stage on the CPU: the result is the `--cpu` result,
/// exactly, and the panic stays silent.
#[test]
fn align_reruns_on_cpu_after_upload_loss() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_align_upload_loss_cwd");
    let input = large_synthetic_stack("cli_gpu_align_upload_loss_in");

    let mut lossy = bin();
    lossy.env("FF_FORCE_DEVICE_LOST_IN_UPLOAD", "1");
    let (lost, lost_report) = align_json(lossy, &cwd, &input, &TRANSLATION);
    assert!(
        lost.success,
        "a device lost inside a queue write must still finish: {}",
        lost.stderr
    );
    assert_eq!(
        lost_report["align_backend"], "cpu",
        "stderr: {}\nreport: {lost_report}",
        lost.stderr
    );
    assert!(
        lost.stderr.contains("reran on the CPU"),
        "stderr must give the loss reason: {}",
        lost.stderr
    );
    assert!(
        !lost.stderr.contains("panicked"),
        "the queue-write panic must stay silent: {}",
        lost.stderr
    );

    let mut cpu_args = TRANSLATION.to_vec();
    cpu_args.push("--cpu");
    let (cpu, cpu_report) = align_json(bin(), &cwd, &input, &cpu_args);
    assert!(cpu.success, "cpu align stderr: {}", cpu.stderr);
    assert_eq!(
        lost_report["alignments"], cpu_report["alignments"],
        "every transform must equal the CPU run's"
    );
}

/// A device destroyed inside the first ECC queue write of a `stack` run is
/// reported in `gpu_fallback` as lost during alignment; no fusion tile
/// touched the device, so the run reports the CPU and no device figures.
#[test]
fn stack_reports_a_loss_during_alignment() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_stack_align_loss_cwd");
    let input = large_synthetic_stack("cli_gpu_stack_align_loss_in");
    let dir = common::tmp_dir("cli_gpu_stack_align_loss");
    let output = out_dir(&dir, "gpu");

    let mut cmd = bin();
    cmd.env("FF_FORCE_DEVICE_LOST_IN_UPLOAD", "1");
    let out = common::run_in(
        &mut cmd,
        &cwd,
        &[
            "stack",
            input.to_str().unwrap(),
            "-o",
            output.to_str().unwrap(),
            "--algorithm",
            "laplacian",
            "--align-algorithm",
            "pyramidal-ecc",
            "--align-set",
            "mode=translation",
            "--json",
            "--gpu",
        ],
    );
    assert!(
        out.success,
        "a lost device must still finish: {}",
        out.stderr
    );
    let report: serde_json::Value = serde_json::from_str(&out.stdout).expect("--json must parse");
    assert_eq!(report["align_backend"], "cpu", "report: {report}");
    let fallback = report["gpu_fallback"]
        .as_str()
        .unwrap_or_else(|| panic!("an alignment loss must be reported: {report}"));
    assert!(
        fallback.contains("graphics device lost in align"),
        "gpu_fallback: {fallback}"
    );
    assert_eq!(report["backend"], "cpu", "report: {report}");
    for key in [
        "max_device_bytes_in_flight",
        "device_budget_provenance",
        "device_peak_in_flight",
    ] {
        assert!(
            report[key].is_null(),
            "no tile touched the device: {report}"
        );
    }
}

/// `--cpu` never brings up an adapter: the log holds no adapter record.
#[test]
fn align_no_gpu_never_probes_an_adapter() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_align_no_gpu_cwd");
    let mut cmd = bin();
    let data_dir = common::data_dir_of(&cmd);
    cmd.args([
        "align",
        mantis_512_dir().to_str().unwrap(),
        "--algorithm",
        "pyramidal-ecc",
        "--cpu",
        "--json",
    ]);
    let out = CliOutput::from(
        cmd.current_dir(&*cwd)
            .output()
            .expect("failed to run binary"),
    );
    assert!(out.success, "stderr: {}", out.stderr);
    let log = std::fs::read_to_string(log_path(&data_dir)).unwrap_or_default();
    assert!(
        !log.contains("graphics adapter selected"),
        "--cpu must not probe an adapter: {log}"
    );
    assert!(
        out.stderr.contains("--cpu given: aligning on the CPU"),
        "stderr must give the reason: {}",
        out.stderr
    );
}

/// A run with no level reaching the GPU threshold never opens the adapter:
/// the log holds no adapter record and stderr no selection line.
#[test]
fn align_without_eligible_region_never_probes_an_adapter() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_align_small_cwd");
    let mut cmd = bin();
    let data_dir = common::data_dir_of(&cmd);
    cmd.args([
        "align",
        mantis_512_dir().to_str().unwrap(),
        "--algorithm",
        "pyramidal-ecc",
        "--json",
    ]);
    let out = CliOutput::from(
        cmd.current_dir(&*cwd)
            .output()
            .expect("failed to run binary"),
    );
    assert!(out.success, "stderr: {}", out.stderr);
    let log = std::fs::read_to_string(log_path(&data_dir)).unwrap_or_default();
    assert!(
        !log.contains("graphics adapter selected"),
        "a run with no eligible region must not probe an adapter: {log}"
    );
    assert!(
        !out.stderr.contains("(backend="),
        "stderr must carry no adapter line: {}",
        out.stderr
    );
}

/// With no adapter the alignment runs on the CPU and says why.
#[test]
fn align_without_adapter_runs_on_cpu() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_align_no_adapter_cwd");
    let input = large_synthetic_stack("cli_gpu_align_no_adapter_in");
    let Some(out) = run_with_no_adapter(
        &cwd,
        &[
            "align",
            input.to_str().unwrap(),
            "--algorithm",
            "pyramidal-ecc",
            "--json",
            "--set",
            "mode=translation",
        ],
    ) else {
        return;
    };
    assert!(out.success, "stderr: {}", out.stderr);
    assert!(
        out.stderr.contains("no usable GPU adapter"),
        "stderr must give the reason: {}",
        out.stderr
    );
    let report: serde_json::Value = serde_json::from_str(&out.stdout).expect("--json must parse");
    assert_eq!(report["align_backend"], "cpu");
}

/// A software rasterizer (lavapipe is the only Vulkan driver visible) is
/// never used for compute: fusion and alignment both run on the CPU and say
/// which adapter they declined.
#[test]
fn software_adapter_stacks_on_the_cpu() {
    let _device = device_lock();
    const LAVAPIPE_ICD: &str = "/usr/share/vulkan/icd.d/lvp_icd.json";
    if !cfg!(target_os = "linux") || !Path::new(LAVAPIPE_ICD).exists() {
        println!("SKIP: needs the lavapipe Vulkan driver");
        return;
    }
    let cwd = common::tmp_dir("cli_gpu_software_adapter_cwd");
    let input = large_synthetic_stack("cli_gpu_software_adapter_in");
    let work = common::tmp_dir("cli_gpu_software_adapter");
    let out = out_dir(&work, "out");
    let result = common::run_in(
        bin()
            .env("VK_DRIVER_FILES", LAVAPIPE_ICD)
            .env("WGPU_BACKEND", "vulkan"),
        &cwd,
        &[
            "stack",
            input.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--algorithm",
            "laplacian",
            "--align-algorithm",
            "pyramidal-ecc",
            "--align-set",
            "mode=translation",
            "--json",
        ],
    );
    assert!(result.success, "stderr: {}", result.stderr);
    let stderr = result.stderr.to_lowercase();
    assert_eq!(
        stderr.matches("only a software adapter (").count(),
        2,
        "fusion and alignment each name the software adapter: {}",
        result.stderr
    );
    assert!(stderr.contains("llvmpipe"), "stderr: {}", result.stderr);
    assert!(
        stderr.matches("continuing on the cpu path").count() >= 2,
        "stderr: {}",
        result.stderr
    );
    assert!(
        !stderr.contains("using the gpu path"),
        "stderr: {}",
        result.stderr
    );
    assert!(
        !stderr.contains("alignment offloads"),
        "stderr: {}",
        result.stderr
    );
    let report: serde_json::Value =
        serde_json::from_str(&result.stdout).expect("--json must parse");
    assert_eq!(report["backend"], "cpu", "report: {report}");
    assert_eq!(report["align_backend"], "cpu", "report: {report}");
}

/// `--max-vram` caps the align backend's device budget, and a capped backend
/// still serves the level.
#[test]
fn align_max_vram_caps_the_gpu_backend() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_align_cap_cwd");
    let input = large_synthetic_stack("cli_gpu_align_cap_in");
    let mut args = TRANSLATION.to_vec();
    args.extend(["--max-vram", "1MiB"]);
    let (out, report) = align_json(bin(), &cwd, &input, &args);
    assert!(out.success, "stderr: {}", out.stderr);
    assert!(
        out.stderr.contains("device budget 1048576 bytes"),
        "stderr must name the capped budget: {}",
        out.stderr
    );
    assert_ne!(report["align_backend"], "cpu", "report: {report}");
}

/// The selection line is printed once, at first use, and names the adapter
/// the report names; a stack with no eligible region reports `cpu`.
#[test]
fn align_report_names_the_backend() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_align_names_cwd");
    let input = large_synthetic_stack("cli_gpu_align_names_in");
    let (out, report) = align_json(bin(), &cwd, &input, &TRANSLATION);
    assert!(out.success, "stderr: {}", out.stderr);
    let lines: Vec<&str> = out
        .stderr
        .lines()
        .filter(|line| line.contains("(backend="))
        .collect();
    assert_eq!(lines.len(), 1, "one selection line: {}", out.stderr);
    assert!(
        !lines[0].contains("adapter selected: "),
        "the selection line must not repeat the fuse path's prefix: {}",
        lines[0]
    );
    let adapter = report["align_backend"].as_str().expect("align_backend");
    assert_ne!(adapter, "cpu");
    assert!(
        lines[0].contains(adapter),
        "the line must name {adapter}: {}",
        lines[0]
    );

    let (small, small_report) = align_json(bin(), &cwd, &mantis_512_dir(), &[]);
    assert!(small.success, "stderr: {}", small.stderr);
    assert_eq!(small_report["align_backend"], "cpu");
}

/// `--cpu` and `--gpu` each skip the measurement for every method: no verdict
/// line, no cache file; both together are refused by the parser.
#[test]
fn device_choice_flags() {
    let _device = device_lock();
    let cwd = common::tmp_dir("cli_gpu_device_flags_cwd");
    let dir = common::tmp_dir("cli_gpu_device_flags");
    let cache = common::data_dir_of(&common::bin())
        .join("focusforge")
        .join("device-choice");
    for method in ["laplacian", "weighted-average", "depth-map"] {
        for flag in ["--cpu", "--gpu"] {
            let out_dir = out_dir(&dir, &format!("{method}{flag}"));
            let out = run(
                &cwd,
                &[
                    "stack",
                    mantis_512_dir().to_str().unwrap(),
                    "-o",
                    out_dir.to_str().unwrap(),
                    "--algorithm",
                    method,
                    "--no-align",
                    "--json",
                    flag,
                ],
            );
            assert!(out.success, "{method} {flag}: {}", out.stderr);
            let report: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
            assert!(
                report["device_choice"].is_null(),
                "{method} {flag}: {report}"
            );
            assert!(
                !out.stderr.contains("measured"),
                "{method} {flag}: {}",
                out.stderr
            );
            assert_eq!(
                report["backend"] == "cpu",
                flag == "--cpu",
                "{method} {flag}: {report}"
            );
            assert!(!cache.exists(), "{method} {flag} measured and cached");
        }
    }
    let both = run(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            dir.to_str().unwrap(),
            "--cpu",
            "--gpu",
        ],
    );
    assert_eq!(both.code, Some(2), "{}", both.stderr);
    assert!(
        both.stderr.contains("--cpu") && both.stderr.contains("--gpu"),
        "{}",
        both.stderr
    );
}

/// `--gpu` with no usable adapter fails, naming the adapter failure, and does
/// not run on the CPU.
#[test]
fn explicit_gpu_without_adapter() {
    let cwd = common::tmp_dir("cli_gpu_explicit_cwd");
    let dir = common::tmp_dir("cli_gpu_explicit");
    let out_dir = out_dir(&dir, "out");
    let Some(out) = run_with_no_adapter(
        &cwd,
        &[
            "stack",
            mantis_512_dir().to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "laplacian",
            "--no-align",
            "--gpu",
        ],
    ) else {
        return;
    };
    assert!(!out.success, "stdout: {}", out.stdout);
    assert!(
        out.stderr.contains("--gpu given") && out.stderr.contains("no usable GPU adapter"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("continuing on the CPU"),
        "{}",
        out.stderr
    );
}
