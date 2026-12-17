// SPDX-License-Identifier: GPL-3.0-only

//! Folders of camera files, each with an `expected.toml` naming the split
//! `propose` must give it.

use std::path::{Path, PathBuf};

use focusforge_core::io::{Group, GroupSignal, Proposal, SequenceKind, SplitReason, propose};
use serde::Deserialize;

use crate::common;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Expected {
    group: Vec<ExpectedGroup>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedGroup {
    files: Vec<String>,
    reason: String,
    confidence: String,
    kind: String,
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap().to_string_lossy().into_owned()
}

/// What opened the group: its own collection, else the cut ahead of its first
/// frame, else the directory.
fn reason(proposal: &Proposal, group: &Group) -> &'static str {
    match group.signal {
        GroupSignal::CameraComposite | GroupSignal::Singles => group.signal.label(),
        _ => proposal
            .boundaries
            .iter()
            .find(|cut| cut.next == group.frames[0])
            .map_or("directory", |cut| match cut.reason {
                SplitReason::CameraSequence { .. } => "camera-sequence",
                SplitReason::Device(_) => "device",
                SplitReason::Exposure(_) => "exposure",
                SplitReason::FocusReset { .. } => "focus-reset",
                SplitReason::FileNumber { .. } => "file-number",
                SplitReason::Rhythm { .. } => "rhythm",
                SplitReason::Cap { .. } => "cap",
            }),
    }
}

fn kind(group: &Group) -> &'static str {
    match group.signal {
        GroupSignal::CameraComposite | GroupSignal::Singles => group.signal.label(),
        _ => match group.sequence.map(|sequence| sequence.kind) {
            None => "manual",
            Some(SequenceKind::FocusBracket) => "focus-bracket",
            Some(SequenceKind::Burst) => "burst",
            Some(SequenceKind::ProCapture) => "pro-capture",
            Some(SequenceKind::ExposureBracket) => "exposure-bracket",
        },
    }
}

/// One line per frame of `group`: what the split rules saw.
fn signals(proposal: &Proposal, group: &Group) -> String {
    group
        .frames
        .iter()
        .map(|frame| {
            let info = &proposal.infos[frame];
            format!(
                "  {}: sequence {:?}, sub-second ms {:?}\n",
                file_name(frame),
                info.sequence,
                info.time.as_ref().and_then(|time| time.sub_millis),
            )
        })
        .collect()
}

/// Proposes `dir` and compares the result, in order, with its `expected.toml`.
fn check_folder(dir: &Path) -> Proposal {
    let path = dir.join("expected.toml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let expected: Expected =
        toml::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let proposal = propose(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));

    for (i, (want, group)) in expected.group.iter().zip(&proposal.groups).enumerate() {
        let files: Vec<String> = group.frames.iter().map(|p| file_name(p)).collect();
        for (field, want, got) in [
            ("files", want.files.join(" "), files.join(" ")),
            (
                "reason",
                want.reason.clone(),
                reason(&proposal, group).into(),
            ),
            (
                "confidence",
                want.confidence.clone(),
                group.confidence.label().into(),
            ),
            ("kind", want.kind.clone(), kind(group).into()),
        ] {
            assert!(
                want == got,
                "{}: group {i}: {field}: expected {want:?}, got {got:?}\n{}",
                dir.display(),
                signals(&proposal, group),
            );
        }
    }
    assert_eq!(
        proposal.groups.len(),
        expected.group.len(),
        "{}: group count",
        dir.display()
    );
    proposal
}

fn subfolders(root: &Path) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = std::fs::read_dir(root)
        .unwrap_or_else(|e| panic!("{}: {e}", root.display()))
        .map(|entry| entry.expect("directory entry must read").path())
        .filter(|path| path.is_dir())
        .collect();
    folders.sort();
    folders
}

#[test]
fn every_scenario_matches_its_expected_split() {
    let root = common::fixtures_dir().join("stack-detection");
    let scenarios = subfolders(&root);
    assert_eq!(scenarios.len(), 19, "{}: scenario count", root.display());
    for dir in scenarios {
        let proposal = check_folder(&dir);
        assert!(proposal.skipped.is_empty(), "{}", dir.display());
    }
}

#[test]
#[ignore = "reads camera samples from FOCUSFORGE_CAMERA_SAMPLES"]
fn camera_samples_match_their_expected_splits() {
    let root = std::env::var_os("FOCUSFORGE_CAMERA_SAMPLES")
        .map(PathBuf::from)
        .filter(|root| root.is_dir())
        .expect("FOCUSFORGE_CAMERA_SAMPLES must name a directory of sample folders");
    let folders = subfolders(&root);
    assert!(
        !folders.is_empty(),
        "FOCUSFORGE_CAMERA_SAMPLES holds no sample folder: {}",
        root.display()
    );
    for dir in folders {
        check_folder(&dir);
    }
}
