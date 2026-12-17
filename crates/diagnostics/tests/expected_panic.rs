// SPDX-License-Identifier: GPL-3.0-only

//! A panic inside a device call is held back by the panic hook: it is neither
//! printed nor recorded when the caller confirms a device loss after the
//! unwind, and printed and recorded as any panic when the caller does not.
//! The hook is process-wide and stderr is what is read, so the scenario runs
//! in a child process of this binary.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::process::Command;

use focusforge_core::gpu::catch_device_call_panic;

const DATA_DIR: &str = "FF_EXPECTED_PANIC_DATA_DIR";
const TEST: &str = "only_an_unconfirmed_device_call_panic_is_reported";

#[test]
fn only_an_unconfirmed_device_call_panic_is_reported() {
    if let Some(dir) = std::env::var_os(DATA_DIR) {
        raise_three_panics(dir.into());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
        .env(DATA_DIR, dir.path())
        .env("FF_CRASH_MONITOR", "off")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "the scenario failed:\n{stderr}");

    assert!(
        !stderr.contains("buffer destroyed by the loss"),
        "a confirmed loss prints nothing:\n{stderr}"
    );
    assert_eq!(
        stderr.matches("panicked at").count(),
        2,
        "the healthy and the unscoped panic print once each:\n{stderr}"
    );

    let mut reports: Vec<(String, String)> = std::fs::read_dir(dir.path().join("crashes"))
        .expect("the healthy and the unscoped panic write reports")
        .map(|entry| {
            let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
            let report: serde_json::Value = serde_json::from_str(&text).unwrap();
            (
                report["payload"].as_str().unwrap().to_string(),
                report["file"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    reports.sort();
    let here = "crates/diagnostics/tests/expected_panic.rs".to_string();
    assert_eq!(
        reports,
        [
            ("healthy device panic".to_string(), here.clone()),
            ("panic outside any scope".to_string(), here),
        ],
        "the confirmed loss leaves no report and the others keep the site that panicked"
    );
}

fn raise_three_panics(data_dir: PathBuf) {
    focusforge_diagnostics::init(&focusforge_diagnostics::Options {
        log_dir: Some(focusforge_diagnostics::log_dir(&data_dir)),
        crash_dir: Some(focusforge_diagnostics::crash_dir(&data_dir)),
        verbosity: 0,
    });

    // Nothing says the device is lost while the panic is raised: the caller
    // learns it only after the unwind, and drops the panic when it is.
    let lost = catch_unwind(AssertUnwindSafe(|| {
        let panic = catch_device_call_panic(|| panic!("buffer destroyed by the loss"))
            .expect_err("the call panics");
        drop(panic);
    }));
    let healthy = catch_unwind(AssertUnwindSafe(|| {
        let panic = catch_device_call_panic(|| panic!("healthy device panic"))
            .expect_err("the call panics");
        panic.resume()
    }));
    let outside = catch_unwind(AssertUnwindSafe(|| panic!("panic outside any scope")));
    assert!(lost.is_ok(), "a dropped panic ends the scope normally");
    assert!(healthy.is_err() && outside.is_err());
}
