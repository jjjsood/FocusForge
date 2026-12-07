// SPDX-License-Identifier: GPL-3.0-only

//! The capture-log writer shared by the grouping, project-append and
//! rail-position test binaries. A binary includes this file with `#[path]`; it
//! is not part of `common/mod.rs`, which the GPU crate's tests also compile and
//! which has no `serde_json` there.

use std::path::Path;

use focusforge_core::project::capture_log::{
    CAPTURE_LOG, CAPTURE_LOG_VERSION, CaptureRecord, PositionProvenance, ShotRecord,
};

/// Writes a capture log into `dir`: a run record holding `targets_nm`, then
/// one pass-0 shot per `(frame, reported_nm, provenance)`, in the order given.
pub fn write_capture_log(
    dir: &Path,
    targets_nm: &[i64],
    shots: &[(&str, i64, PositionProvenance)],
) {
    let mut text = serde_json::to_string(&CaptureRecord::Run {
        version: CAPTURE_LOG_VERSION,
        targets_nm: targets_nm.to_vec(),
    })
    .unwrap()
        + "\n";
    for (index, (frame, reported_nm, provenance)) in shots.iter().enumerate() {
        text += &serde_json::to_string(&CaptureRecord::Shot(ShotRecord {
            index,
            pass: 0,
            target_nm: *reported_nm,
            reported_nm: *reported_nm,
            provenance: *provenance,
            unix_ms: 1_700_000_000_000 + index as u64,
            frame: Some((*frame).to_string()),
            second_axis: None,
        }))
        .unwrap();
        text.push('\n');
    }
    std::fs::write(dir.join(CAPTURE_LOG), text).unwrap();
}
