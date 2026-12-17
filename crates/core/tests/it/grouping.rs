// SPDX-License-Identifier: GPL-3.0-only

//! The grouping rule: both signals in isolation, their precedence, the
//! degraded inputs, and the naming.
//!
//! A tree that asserts on a split is **built by the test**, since
//! `TiffWriter` cannot write a capture time: its frames come from
//! `focusforge_core::io::test_frames`, behind the `test-algorithms` feature
//! this crate's own dev-dependency enables. The committed
//! `fixtures/stack-detection` folders carry camera-style EXIF and MakerNotes.

use crate::common;

use std::path::{Path, PathBuf};

use crate::capture_log::write_capture_log;
use crate::raw_dng::{DngSpec, write_dng};
use focusforge_core::io::test_frames::{
    FrameMetadata, ascii_entry, rational_bo, write_frame_with_capture_time,
    write_frame_with_metadata, write_frame_with_only_tag_306,
};
use focusforge_core::io::{
    Boundary, ByteOrder, Confidence, ExposureChange, GROUP_GAP, GroupSequence, GroupSignal,
    Proposal, SequenceKind, SplitReason, TiffError, capture_info, capture_time, one_group, propose,
};
use focusforge_core::project::capture_log::PositionProvenance::Counted;

fn tree(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp tree must be creatable");
    dir
}

/// One 8x4 frame named `name` in `dir`, carrying `when` as
/// `DateTimeOriginal` (or no date tag at all when `when` is `None`).
fn frame(dir: &Path, name: &str, when: Option<&str>) {
    std::fs::create_dir_all(dir).expect("frame directory must be creatable");
    write_frame_with_capture_time(&dir.join(name), 8, 4, when).expect("test frame must write");
}

fn raw_frame(dir: &Path, name: &str, when: Option<&str>) {
    std::fs::create_dir_all(dir).expect("RAW frame directory must be creatable");
    let mut spec = DngSpec::new(12, 64, 4095, [0, 1, 1, 2], vec![64; 64]);
    spec.capture_time = when.map(str::to_string);
    let source = write_dng(&spec, true);
    std::fs::copy(source.path(), dir.join(name)).expect("RAW frame must copy");
}

fn raw_frame_with_modify_time(dir: &Path, name: &str, original: Option<&str>, modified: &str) {
    std::fs::create_dir_all(dir).expect("RAW frame directory must be creatable");
    let mut spec = DngSpec::new(12, 64, 4095, [0, 1, 1, 2], vec![64; 64]);
    spec.capture_time = original.map(str::to_string);
    spec.modify_time = Some(modified.to_string());
    let source = write_dng(&spec, true);
    std::fs::copy(source.path(), dir.join(name)).expect("RAW frame must copy");
}

/// A frame with sub-second time, f-number and a MakerNote.
fn tagged_frame(dir: &Path, name: &str, when: &str, sub_seconds: &str, f_number: u32) {
    std::fs::create_dir_all(dir).expect("frame directory must be creatable");
    let meta = FrameMetadata {
        exif: vec![
            (33437, 5, rational_bo(ByteOrder::Little, f_number, 1)),
            (36867, 2, ascii_entry(when)),
            (37500, 7, b"a vendor note".to_vec()),
            (37521, 2, ascii_entry(sub_seconds)),
        ],
        ..FrameMetadata::default()
    };
    write_frame_with_metadata(&dir.join(name), 8, 4, &meta).expect("test frame must write");
}

fn names(group: &focusforge_core::io::Group) -> Vec<String> {
    group
        .frames
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn flat_directory_splits_on_the_capture_time_gap() {
    let dir = tree("grouping_flat_directory");
    for (name, when) in [
        ("IMG_9801.tif", "2026:08:29 18:42:41"),
        ("IMG_9802.tif", "2026:08:29 18:42:42"),
        ("IMG_9803.tif", "2026:08:29 18:42:43"),
        ("IMG_9910.tif", "2026:08:29 19:02:55"),
        ("IMG_9911.tif", "2026:08:29 19:02:56"),
    ] {
        frame(&dir, name, Some(when));
    }

    let proposal = propose(&dir).expect("a flat card dump must propose");
    assert_eq!(proposal.groups.len(), 2, "two subjects, two groups");
    assert_eq!(proposal.gap, GROUP_GAP);
    assert_eq!(
        names(&proposal.groups[0]),
        vec!["IMG_9801.tif", "IMG_9802.tif", "IMG_9803.tif"]
    );
    assert_eq!(
        names(&proposal.groups[1]),
        vec!["IMG_9910.tif", "IMG_9911.tif"]
    );
    assert_eq!(proposal.groups[0].signal, GroupSignal::CaptureTime);
    assert_eq!(
        proposal.groups[0].first_time.as_ref().unwrap().text,
        "2026:08:29 18:42:41"
    );
    assert_eq!(
        proposal.groups[0].last_time.as_ref().unwrap().text,
        "2026:08:29 18:42:43"
    );
}

#[test]
fn raw_frames_group_by_capture_time() {
    let dir = tree("grouping_raw_capture_time");
    raw_frame(&dir, "IMG_0001.dng", Some("2026:08:29 18:42:41"));
    raw_frame(&dir, "IMG_0002.dng", Some("2026:08:29 18:42:42"));
    raw_frame(&dir, "IMG_0010.dng", Some("2026:08:29 19:02:55"));

    let proposal = propose(&dir).expect("RAW frames must propose");
    assert_eq!(proposal.groups.len(), 2);
    assert_eq!(
        names(&proposal.groups[0]),
        vec!["IMG_0001.dng", "IMG_0002.dng"]
    );
    assert_eq!(names(&proposal.groups[1]), vec!["IMG_0010.dng"]);
    assert_eq!(proposal.groups[1].signal, GroupSignal::Singles);
}

#[test]
fn mixed_formats_partition_before_capture_time() {
    let dir = tree("grouping_mixed_formats");
    raw_frame(&dir, "raw.dng", Some("2026:08:29 18:42:41"));
    frame(&dir, "tiff.tif", Some("2026:08:29 18:42:41"));

    let proposal = propose(&dir).expect("mixed directory must propose partitions");
    assert_eq!(proposal.groups.len(), 2);
    assert_eq!(proposal.groups[0].signal, GroupSignal::RawBoth);
    assert_eq!(proposal.groups[1].signal, GroupSignal::TiffBoth);
    assert_eq!(
        proposal.groups[0].signal.label(),
        "raw/directory+capture-time"
    );
    assert_eq!(
        proposal.groups[1].signal.label(),
        "tiff/directory+capture-time"
    );
    assert_ne!(proposal.groups[0].name, proposal.groups[1].name);
}

#[test]
fn raw_jpeg_and_tiff_files_of_one_directory_are_separate_stacks() {
    let dir = tree("grouping_three_formats");
    for name in ["a.tif", "b.tiff"] {
        frame(&dir, name, None);
    }
    // Grouping reads headers only: an empty JPEG is an untimed one.
    for name in ["a.jpg", "b.jpeg"] {
        std::fs::write(dir.join(name), []).expect("JPEG frame must write");
    }
    let stacks = |dir: &Path| {
        let proposal = propose(dir).expect("mixed directory must propose partitions");
        proposal
            .groups
            .iter()
            .map(|group| (group.signal.label(), names(group)))
            .collect::<Vec<_>>()
    };
    let owned = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    let jpeg = ("jpeg/directory", owned(&["a.jpg", "b.jpeg"]));
    let tiff = ("tiff/directory", owned(&["a.tif", "b.tiff"]));

    assert_eq!(stacks(&dir), [jpeg.clone(), tiff.clone()]);

    raw_frame(&dir, "a.dng", None);
    let raw = ("raw/directory", owned(&["a.dng"]));
    assert_eq!(stacks(&dir), [raw, jpeg, tiff]);
}

#[test]
fn directory_structure_produces_one_group_per_frame_bearing_directory() {
    let root = tree("grouping_directory_structure");
    // Both subjects are contiguous in time -- one second apart across the
    // directory boundary -- so only the directory signal can separate them.
    frame(
        &root.join("subject-a"),
        "00.tif",
        Some("2026:08:29 18:42:41"),
    );
    frame(
        &root.join("subject-a"),
        "01.tif",
        Some("2026:08:29 18:42:42"),
    );
    frame(
        &root.join("subject-b"),
        "00.tif",
        Some("2026:08:29 18:42:43"),
    );
    frame(
        &root.join("subject-b"),
        "01.tif",
        Some("2026:08:29 18:42:44"),
    );

    let proposal = propose(&root).expect("a sorted tree must propose");
    assert_eq!(proposal.groups.len(), 2, "one group per directory");
    assert_eq!(proposal.groups[0].dir, root.join("subject-a"));
    assert_eq!(proposal.groups[1].dir, root.join("subject-b"));
    for group in &proposal.groups {
        assert_eq!(group.signal, GroupSignal::Both);
        assert_eq!(group.frames.len(), 2);
    }
}

/// Precedence holds in **both** directions: a capture-time gap inside one
/// directory still subdivides it, and a contiguous-in-time pair of
/// directories is never joined.
#[test]
fn directories_partition_before_capture_time_subdivides() {
    let root = tree("grouping_precedence");
    frame(&root.join("a"), "00.tif", Some("2026:08:29 18:42:41"));
    frame(&root.join("a"), "01.tif", Some("2026:08:29 18:52:41"));
    frame(&root.join("b"), "00.tif", Some("2026:08:29 18:42:42"));

    let proposal = propose(&root).expect("the tree must propose");
    assert_eq!(
        proposal.groups.len(),
        2,
        "`a` subdivides into two singles; `b` is never joined to `a`"
    );
    assert_eq!(proposal.groups[0].dir, root.join("a"));
    assert_eq!(proposal.groups[1].dir, root.join("b"));
    assert_eq!(proposal.groups[0].signal, GroupSignal::Singles);
    assert_eq!(names(&proposal.groups[0]), vec!["00.tif", "01.tif"]);
}

#[test]
fn missing_capture_time_falls_back_and_reports_it() {
    let dir = tree("grouping_missing_capture_time");
    frame(&dir, "00.tif", None);
    frame(&dir, "01.tif", Some("not-a-timestamp"));
    frame(&dir, "02.tif", None);

    let proposal = propose(&dir).expect("untimed frames must still group");
    assert_eq!(proposal.groups.len(), 1, "directory structure alone");
    assert_eq!(proposal.groups[0].signal, GroupSignal::Directory);
    assert_eq!(proposal.groups[0].frames.len(), 3);
    assert!(
        !proposal.time_signal_available,
        "the proposal must say the time signal was unavailable"
    );
}

#[test]
fn raw_missing_or_malformed_original_time_ignores_modify_time() {
    let dir = tree("grouping_raw_missing_original_time");
    raw_frame_with_modify_time(&dir, "00.dng", None, "2026:09:11 23:20:52");
    raw_frame_with_modify_time(
        &dir,
        "01.dng",
        Some("not-a-timestamp"),
        "2026:09:11 23:20:53",
    );

    let proposal = propose(&dir).expect("untimed RAW frames must still group");
    assert_eq!(proposal.groups.len(), 1);
    assert_eq!(proposal.groups[0].signal, GroupSignal::Directory);
    assert_eq!(names(&proposal.groups[0]), ["00.dng", "01.dng"]);
    assert!(!proposal.time_signal_available);
}

#[test]
fn an_untimed_frame_never_joins_a_timed_group() {
    let dir = tree("grouping_untimed_sibling");
    frame(&dir, "00.tif", Some("2026:08:29 18:42:41"));
    frame(&dir, "01.tif", Some("2026:08:29 18:42:42"));
    frame(&dir, "result.tif", None);

    let proposal = propose(&dir).expect("the directory must propose");
    assert_eq!(proposal.groups.len(), 2);
    assert_eq!(proposal.groups[0].signal, GroupSignal::CaptureTime);
    assert_eq!(names(&proposal.groups[0]), vec!["00.tif", "01.tif"]);
    assert_eq!(proposal.groups[1].signal, GroupSignal::Untimed);
    assert_eq!(names(&proposal.groups[1]), vec!["result.tif"]);
    assert!(proposal.time_signal_available);
}

/// `DateTime` (306) is darktable's export time, not capture time, and is
/// never consulted: a frame carrying only 306 groups as untimed.
#[test]
fn tag_306_does_not_group() {
    let dir = tree("grouping_tag_306");
    frame(&dir, "00.tif", Some("2026:08:29 18:42:41"));
    write_frame_with_only_tag_306(&dir.join("01.tif"), 8, 4, "2026:09:11 23:20:52")
        .expect("test frame must write");

    let proposal = propose(&dir).expect("the directory must propose");
    assert_eq!(proposal.groups.len(), 2);
    assert_eq!(proposal.groups[1].signal, GroupSignal::Untimed);
    assert_eq!(names(&proposal.groups[1]), vec!["01.tif"]);
}

#[test]
fn no_frames_in_a_subdirectory_is_a_negative_not_an_error() {
    let root = tree("grouping_empty_subdirectory");
    frame(&root.join("subject"), "00.tif", Some("2026:08:29 18:42:41"));
    std::fs::create_dir_all(root.join("thumbnails")).unwrap();
    std::fs::write(root.join("thumbnails").join("readme.txt"), b"not a frame").unwrap();
    std::fs::create_dir_all(root.join("export")).unwrap();

    let proposal = propose(&root).expect("a frameless subdirectory must not abort the walk");
    assert_eq!(proposal.groups.len(), 1);
    assert_eq!(proposal.groups[0].dir, root.join("subject"));
    let mut skipped = proposal.skipped.clone();
    skipped.sort();
    assert_eq!(
        skipped,
        vec![root.join("export"), root.join("thumbnails")],
        "both frameless subdirectories must be reported, not swallowed"
    );
}

/// The progress-observing walk reports the same [`focusforge_core::io::Proposal`]
/// `propose` does and counts every frame exactly once, on a tree with two
/// frame-bearing subfolders and a skipped one.
#[test]
fn progress_observing_walk_matches_propose_and_counts_every_frame_once() {
    use focusforge_core::io::propose_with_progress;

    let root = tree("grouping_progress");
    frame(
        &root.join("subject-a"),
        "00.tif",
        Some("2026:08:29 18:42:41"),
    );
    frame(
        &root.join("subject-a"),
        "01.tif",
        Some("2026:08:29 18:42:42"),
    );
    frame(
        &root.join("subject-b"),
        "00.tif",
        Some("2026:08:29 18:42:43"),
    );
    std::fs::create_dir_all(root.join("thumbnails")).unwrap();
    std::fs::write(root.join("thumbnails").join("readme.txt"), b"not a frame").unwrap();

    let reference = propose(&root).expect("the tree must propose");

    let mut ticks: Vec<(usize, usize)> = Vec::new();
    let observed = propose_with_progress(&root, |frames_read, frame_total| {
        ticks.push((frames_read, frame_total));
    })
    .expect("the observed walk must propose the same tree");

    assert_eq!(observed.root, reference.root);
    assert_eq!(observed.gap, reference.gap);
    assert_eq!(
        observed.time_signal_available,
        reference.time_signal_available
    );
    let mut observed_skipped = observed.skipped.clone();
    observed_skipped.sort();
    let mut reference_skipped = reference.skipped.clone();
    reference_skipped.sort();
    assert_eq!(observed_skipped, reference_skipped);
    assert_eq!(observed.groups.len(), reference.groups.len());
    for (o, r) in observed.groups.iter().zip(reference.groups.iter()) {
        assert_eq!(o.name, r.name);
        assert_eq!(o.dir, r.dir);
        assert_eq!(o.frames, r.frames);
        assert_eq!(o.signal, r.signal);
    }

    // Three real frames across the tree -- the skipped `thumbnails`
    // subdirectory holds none, so it contributes no report.
    assert_eq!(
        ticks.len(),
        3,
        "one report per frame read, not per group or per directory: {ticks:?}"
    );
    let frame_total = 3;
    for (i, &(frames_read, total)) in ticks.iter().enumerate() {
        assert_eq!(
            total, frame_total,
            "frame_total must stay fixed across every report"
        );
        assert_eq!(
            frames_read,
            i + 1,
            "frames_read must count up by exactly one per report, never skip or repeat"
        );
    }
}

#[test]
fn an_empty_tree_is_no_frames() {
    let root = tree("grouping_empty_tree");
    std::fs::create_dir_all(root.join("nothing")).unwrap();
    match propose(&root) {
        Err(TiffError::NoFrames { path }) => assert_eq!(path, root),
        other => panic!("expected NoFrames, got {other:?}"),
    }
}

#[test]
fn group_names_are_derived_readably() {
    let dir = tree("grouping_names");
    // Consecutive numbers: a gap in the file numbers would cut the stack.
    for (name, when) in [
        ("20260829-IMG_9859.tif", "2026:08:29 18:42:41"),
        ("20260829-IMG_9860.tif", "2026:08:29 18:42:42"),
        ("20260829-IMG_9861.tif", "2026:08:29 18:42:43"),
    ] {
        frame(&dir, name, Some(when));
    }
    let proposal = propose(&dir).expect("the directory must propose");
    assert_eq!(proposal.groups.len(), 1);
    assert_eq!(proposal.groups[0].name, "20260829-IMG_9859-9861");

    // A group from a directory whose stems share no prefix falls back to
    // the directory's own name.
    let mixed = tree("grouping_names_mixed");
    frame(&mixed.join("subject-a"), "alpha.tif", None);
    frame(&mixed.join("subject-a"), "zulu.tif", None);
    let proposal = propose(&mixed).expect("the tree must propose");
    assert_eq!(proposal.groups[0].name, "subject-a");
}

#[test]
fn duplicate_group_names_are_disambiguated() {
    let root = tree("grouping_duplicate_names");
    // Same file names in two directories: rule 1 gives both the same name.
    frame(&root.join("a"), "00.tif", Some("2026:08:29 18:42:41"));
    frame(&root.join("b"), "00.tif", Some("2026:08:29 18:42:41"));
    // And two time-split groups inside one directory whose single frames
    // would otherwise both be "solo".
    frame(&root.join("c"), "solo.tif", Some("2026:08:29 18:42:41"));
    frame(&root.join("c"), "solo2.tif", Some("2026:08:29 19:42:41"));

    let proposal = propose(&root).expect("the tree must propose");
    let all: Vec<&str> = proposal.groups.iter().map(|g| g.name.as_str()).collect();
    let mut unique = all.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        all.len(),
        unique.len(),
        "no two groups may share a name -- a name becomes an output path: {all:?}"
    );
    assert!(
        all.contains(&"a-00") && all.contains(&"b-00"),
        "rule 2 prefixes the directory basename: {all:?}"
    );
}

/// The signature carries no CLI type -- `Path`, `PathBuf`, `Duration`,
/// `String` and this crate's own `TiffError` only. This test *is* the check:
/// it links `focusforge-core` alone, the same call a GUI consumer makes.
#[test]
fn grouping_is_callable_without_cli_types() {
    let dir = tree("grouping_library_call");
    frame(&dir, "00.tif", Some("2026:08:29 18:42:41"));
    let proposal: focusforge_core::io::Proposal = propose(dir.as_path()).expect("must propose");
    let _: &Path = proposal.root.as_path();
    let _: std::time::Duration = proposal.gap;
    let _: &str = proposal.groups[0].name.as_str();
    let _: &[PathBuf] = &proposal.groups[0].frames;
}

/// The whole rule reads header tags and directory entries. Nothing here
/// opens a `TiffStack`, reads a tile or touches a pixel -- a boundary kept
/// checkable by a source-level grep as well as by this test's own cost.
#[test]
fn proposing_reads_no_pixels() {
    let dir = tree("grouping_no_pixels");
    frame(&dir, "00.tif", Some("2026:08:29 18:42:41"));
    let start = std::time::Instant::now();
    let proposal = propose(&dir).expect("must propose");
    assert_eq!(proposal.groups.len(), 1);
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
}

/// `propose()` over the real reference stack: **two** groups, the 61 frames,
/// which carry no EXIF capture time, and `Mantis_Stacked.tif` from its own
/// subdirectory. It reads at most 62 headers.
#[test]
#[ignore = "reads the 16 GB reference stack"]
fn proposal_over_the_reference_stack() {
    let Some(dir) = common::reference_stack_dir() else {
        return;
    };
    let start = std::time::Instant::now();
    let proposal = propose(&dir).expect("the reference stack must propose");
    eprintln!(
        "proposal_over_the_reference_stack: {} groups in {:?}",
        proposal.groups.len(),
        start.elapsed(),
    );
    for group in &proposal.groups {
        eprintln!(
            "  {} {} frames {:?}",
            group.name,
            group.frames.len(),
            group.signal
        );
    }

    assert_eq!(proposal.groups.len(), 2);
    assert_eq!(proposal.groups[0].frames.len(), 61);
    assert_eq!(proposal.groups[0].signal, GroupSignal::Directory);
    assert!(proposal.groups[0].name.contains("20260829-IMG_98"));
    assert_eq!(proposal.groups[1].signal, GroupSignal::Directory);
    assert_eq!(names(&proposal.groups[1]), vec!["Mantis_Stacked.tif"]);
    assert!(proposal.boundaries.is_empty(), "{:?}", proposal.boundaries);
}

#[test]
fn captured_folder_groups_once_in_rail_order() {
    // Capture times sit minutes apart, far beyond GROUP_GAP.
    let times = [
        ("f-00.tif", "2026:08:29 10:00:00"),
        ("f-01.tif", "2026:08:29 10:10:00"),
        ("f-02.tif", "2026:08:29 10:20:00"),
        ("f-03.tif", "2026:08:29 10:30:00"),
        ("f-04.tif", "2026:08:29 10:40:00"),
    ];
    let dir = tree("grouping_captured_rail_order");
    for (name, when) in times {
        frame(&dir, name, Some(when));
    }
    // A descending run; `f-04.tif` is a re-shot frame with a mid position.
    write_capture_log(
        &dir,
        &[3_000_000, 2_000_000, 1_000_000, 0],
        &[
            ("f-00.tif", 3_000_000, Counted),
            ("f-01.tif", 2_000_000, Counted),
            ("f-02.tif", 1_000_000, Counted),
            ("f-03.tif", 0, Counted),
            ("f-04.tif", 1_500_000, Counted),
        ],
    );
    let proposal = propose(&dir).expect("a captured folder must propose");
    assert_eq!(proposal.groups.len(), 1);
    let group = &proposal.groups[0];
    assert_eq!(group.signal, GroupSignal::CaptureLog);
    assert_eq!(group.signal.label(), "capture-log");
    assert_eq!(
        names(group),
        vec!["f-00.tif", "f-01.tif", "f-04.tif", "f-02.tif", "f-03.tif"]
    );
    assert_eq!(
        group.first_time.as_ref().unwrap().text,
        "2026:08:29 10:00:00"
    );
    assert_eq!(
        group.last_time.as_ref().unwrap().text,
        "2026:08:29 10:40:00"
    );

    // An ascending run keeps file-name order for the main pass.
    write_capture_log(
        &dir,
        &[0, 1_000_000],
        &[
            ("f-00.tif", 0, Counted),
            ("f-01.tif", 1_000_000, Counted),
            ("f-02.tif", 2_000_000, Counted),
            ("f-03.tif", 3_000_000, Counted),
            ("f-04.tif", 1_500_000, Counted),
        ],
    );
    let proposal = propose(&dir).unwrap();
    assert_eq!(proposal.groups.len(), 1);
    assert_eq!(
        names(&proposal.groups[0]),
        vec!["f-00.tif", "f-01.tif", "f-04.tif", "f-02.tif", "f-03.tif"]
    );

    // A log that misses a frame leaves the time-gap grouping alone.
    write_capture_log(
        &dir,
        &[0, 1_000_000],
        &[
            ("f-00.tif", 0, Counted),
            ("f-01.tif", 1_000_000, Counted),
            ("f-02.tif", 2_000_000, Counted),
            ("f-03.tif", 3_000_000, Counted),
        ],
    );
    let proposal = propose(&dir).unwrap();
    assert_eq!(proposal.groups.len(), 1);
    assert_eq!(proposal.groups[0].signal, GroupSignal::Singles);
    assert_eq!(proposal.groups[0].frames.len(), 5);
}

#[test]
fn capture_times_hold_every_proposed_frame() {
    let root = tree("grouping_capture_times");
    frame(&root.join("a"), "00.tif", Some("2026:08:29 18:42:41"));
    frame(&root.join("a"), "01.tif", Some("2026:08:29 18:42:43"));
    frame(&root.join("b"), "00.tif", Some("2026:08:29 19:10:00"));
    frame(&root.join("b"), "01.tif", None);

    let proposal = propose(&root).expect("the tree proposes");
    let frames: Vec<&PathBuf> = proposal.groups.iter().flat_map(|g| &g.frames).collect();
    assert_eq!(frames.len(), 4, "every frame is proposed");
    assert_eq!(
        proposal.capture_times.len(),
        frames.len(),
        "one capture time per proposed frame"
    );
    for path in frames {
        assert_eq!(
            proposal.capture_times.get(path),
            Some(&focusforge_core::io::capture_time(path)),
            "{} carries the time its header holds",
            path.display()
        );
    }
    assert_eq!(
        proposal.capture_times[&root.join("b").join("01.tif")],
        None,
        "the untimed frame is recorded as untimed"
    );
}

#[test]
fn propose_records_every_cut_as_a_boundary_with_its_reason() {
    let root = tree("grouping_boundaries");
    let (a, b, c) = (root.join("a"), root.join("b"), root.join("c"));
    for (number, second, sub_seconds, f_number) in [
        (1, 41, "000", 4),
        (2, 41, "200", 4),
        (3, 41, "400", 4),
        (4, 41, "600", 8),
        (5, 41, "800", 8),
        (6, 50, "000", 8),
        (7, 50, "200", 8),
    ] {
        let name = format!("IMG_000{number}.tif");
        let when = format!("2026:08:29 18:42:{second}");
        tagged_frame(&a, &name, &when, sub_seconds, f_number);
    }
    frame(&a, "result.tif", None);
    frame(&b, "00.tif", Some("2026:08:29 19:00:00"));
    frame(&b, "01.tif", Some("2026:08:29 19:00:01"));
    // Far enough apart to be cut, were the capture log not in charge.
    frame(&c, "f-00.tif", Some("2026:08:29 20:00:00"));
    frame(&c, "f-01.tif", Some("2026:08:29 20:10:00"));
    write_capture_log(
        &c,
        &[0, 1_000_000],
        &[("f-00.tif", 0, Counted), ("f-01.tif", 1_000_000, Counted)],
    );

    let proposal = propose(&root).expect("the tree proposes");
    assert_eq!(proposal.groups.len(), 6);
    assert_eq!(
        proposal.boundaries,
        [
            Boundary {
                after: a.join("IMG_0003.tif"),
                next: a.join("IMG_0004.tif"),
                reason: SplitReason::Exposure(ExposureChange::Aperture {
                    before: 4.0,
                    after: 8.0,
                }),
            },
            Boundary {
                after: a.join("IMG_0005.tif"),
                next: a.join("IMG_0006.tif"),
                reason: SplitReason::Rhythm {
                    gap: std::time::Duration::from_millis(8_200),
                    pace: std::time::Duration::from_millis(200),
                },
            },
        ]
    );

    let frames: Vec<&PathBuf> = proposal.groups.iter().flat_map(|g| &g.frames).collect();
    assert_eq!(proposal.infos.len(), frames.len());
    for path in frames {
        let info = &proposal.infos[path];
        assert_eq!(info.maker_note, None, "{}", path.display());
        assert_eq!(info.time, capture_time(path), "{}", path.display());
        assert_eq!(proposal.capture_times[path], info.time);
    }
    let first = a.join("IMG_0001.tif");
    assert!(capture_info(&first).maker_note.is_some());
    assert_eq!(proposal.infos[&first].f_number, Some(4.0));
}

#[test]
fn unreadable_and_untimed_frames_make_no_boundary() {
    let dir = tree("grouping_damaged");
    std::fs::write(dir.join("IMG_0000.tif"), b"II*\0\xff\xff\xff\xff").expect("must write");
    frame(&dir, "IMG_0004.tif", None);
    frame(&dir, "IMG_0001.tif", Some("2026:08:29 18:42:41"));
    frame(&dir, "IMG_0002.tif", Some("2026:08:29 18:42:42"));
    frame(&dir, "IMG_0003.tif", Some("2026:08:29 18:46:00"));

    let proposal = propose(&dir).expect("damaged headers are untimed, not fatal");
    let groups: Vec<Vec<String>> = proposal.groups.iter().map(names).collect();
    assert_eq!(
        groups,
        [
            vec!["IMG_0001.tif", "IMG_0002.tif"],
            vec!["IMG_0003.tif"],
            vec!["IMG_0000.tif", "IMG_0004.tif"],
        ]
    );
    assert_eq!(proposal.groups[2].signal, GroupSignal::Untimed);
    let after: Vec<&PathBuf> = proposal.boundaries.iter().map(|b| &b.after).collect();
    assert_eq!(after, [&dir.join("IMG_0002.tif")]);
    assert_eq!(proposal.infos.len(), 5);
}

#[test]
fn a_rollover_group_keeps_capture_order() {
    let dir = tree("grouping_rollover");
    let order = [
        "P5149998.tif",
        "P5149999.tif",
        "P5140001.tif",
        "P5140002.tif",
    ];
    for (second, name) in order.iter().enumerate() {
        frame(&dir, name, Some(&format!("2026:08:29 18:42:4{second}")));
    }

    let proposal = propose(&dir).expect("must propose");
    assert_eq!(proposal.groups.len(), 1);
    assert_eq!(names(&proposal.groups[0]), order);
    assert!(proposal.boundaries.is_empty(), "{:?}", proposal.boundaries);
}

/// A frame carrying `CompositeImage` 3, timed when `when` is given.
fn composite_frame(dir: &Path, name: &str, when: Option<&str>) {
    let mut exif = vec![(42080, 3, 3u16.to_le_bytes().to_vec())];
    exif.extend(when.map(|when| (36867, 2, ascii_entry(when))));
    let meta = FrameMetadata {
        exif,
        ..FrameMetadata::default()
    };
    write_frame_with_metadata(&dir.join(name), 8, 4, &meta).expect("test frame must write");
}

fn scenario(name: &str) -> PathBuf {
    common::fixtures_dir().join("stack-detection").join(name)
}

/// The file names and signal of every group, in proposal order.
fn split(proposal: &Proposal) -> Vec<(Vec<String>, GroupSignal)> {
    proposal
        .groups
        .iter()
        .map(|group| (names(group), group.signal))
        .collect()
}

fn files(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

#[test]
fn in_camera_composites_form_their_own_group() {
    let dir = tree("grouping_composite_tag");
    for second in 1..=3 {
        let when = format!("2026:08:29 18:42:0{second}");
        frame(&dir, &format!("IMG_000{second}.tif"), Some(&when));
    }
    composite_frame(&dir, "IMG_0004.tif", None);
    // Timed between two stack frames: left in the flow, it would cut there.
    composite_frame(&dir, "IMG_0009.tif", Some("2026:08:29 18:42:02"));

    let proposal = propose(&dir).expect("must propose");
    assert_eq!(
        split(&proposal),
        [
            (
                files(&["IMG_0001.tif", "IMG_0002.tif", "IMG_0003.tif"]),
                GroupSignal::Both
            ),
            (
                files(&["IMG_0004.tif", "IMG_0009.tif"]),
                GroupSignal::CameraComposite
            ),
        ]
    );
    assert!(proposal.boundaries.is_empty(), "{:?}", proposal.boundaries);
    let composite = &proposal.groups[1];
    assert_eq!(composite.signal.label(), "composite");
    assert_eq!(composite.confidence, Confidence::Confident);
    assert_eq!(composite.sequence, None);
    assert_eq!(
        composite.first_time.as_ref().unwrap().text,
        "2026:08:29 18:42:02"
    );
    assert_eq!(composite.last_time, composite.first_time);

    // A composite marked by the MakerNote alone, once per format.
    let dir = tree("grouping_composite_makernote");
    raw_frame(&dir, "IMG_0001.dng", Some("2026:08:29 18:42:41"));
    raw_frame(&dir, "IMG_0002.dng", Some("2026:08:29 18:42:42"));
    let stacked = scenario("om-mixed-day").join("P5140116.tif");
    for name in ["P5140116.dng", "P5140116.tif"] {
        std::fs::copy(&stacked, dir.join(name)).expect("composite frame must copy");
    }

    let proposal = propose(&dir).expect("must propose");
    assert_eq!(
        split(&proposal),
        [
            (
                files(&["IMG_0001.dng", "IMG_0002.dng"]),
                GroupSignal::RawBoth
            ),
            (files(&["P5140116.dng"]), GroupSignal::CameraComposite),
            (files(&["P5140116.tif"]), GroupSignal::CameraComposite),
        ]
    );
}

#[test]
fn single_frame_groups_collect_per_partition() {
    let dir = tree("grouping_singles");
    for (number, when) in [
        (1, "10:00:00"),
        (2, "10:20:00"),
        (3, "10:40:00"),
        (4, "11:00:00"),
        (5, "11:00:01"),
        (6, "11:00:02"),
    ] {
        let when = format!("2026:08:29 {when}");
        frame(&dir, &format!("IMG_000{number}.tif"), Some(&when));
    }
    composite_frame(&dir, "IMG_0007.tif", Some("2026:08:29 11:00:03"));
    frame(&dir, "result.tif", None);

    let proposal = propose(&dir).expect("must propose");
    assert_eq!(
        split(&proposal),
        [
            (
                files(&["IMG_0004.tif", "IMG_0005.tif", "IMG_0006.tif"]),
                GroupSignal::CaptureTime
            ),
            (files(&["IMG_0007.tif"]), GroupSignal::CameraComposite),
            (
                files(&["IMG_0001.tif", "IMG_0002.tif", "IMG_0003.tif"]),
                GroupSignal::Singles
            ),
            (files(&["result.tif"]), GroupSignal::Untimed),
        ]
    );
    let singles = &proposal.groups[2];
    assert_eq!(singles.signal.label(), "singles");
    assert_eq!(singles.confidence, Confidence::Likely);
    assert_eq!(
        singles.first_time.as_ref().unwrap().text,
        "2026:08:29 10:00:00"
    );
    assert_eq!(
        singles.last_time.as_ref().unwrap().text,
        "2026:08:29 10:40:00"
    );
    let cuts: Vec<(PathBuf, PathBuf)> = proposal
        .boundaries
        .iter()
        .map(|b| (b.after.clone(), b.next.clone()))
        .collect();
    let at = |number: u32| dir.join(format!("IMG_000{number}.tif"));
    assert_eq!(cuts, [(at(1), at(2)), (at(2), at(3)), (at(3), at(4))]);

    let dir = tree("grouping_singles_per_format");
    for (stem, when) in [
        ("IMG_0001", "10:00:00"),
        ("IMG_0002", "10:30:00"),
        ("IMG_0003", "10:30:01"),
    ] {
        let when = format!("2026:08:29 {when}");
        raw_frame(&dir, &format!("{stem}.dng"), Some(&when));
        frame(&dir, &format!("{stem}.tif"), Some(&when));
    }
    let proposal = propose(&dir).expect("must propose");
    assert_eq!(
        split(&proposal),
        [
            (
                files(&["IMG_0002.dng", "IMG_0003.dng"]),
                GroupSignal::RawCaptureTime
            ),
            (files(&["IMG_0001.dng"]), GroupSignal::Singles),
            (
                files(&["IMG_0002.tif", "IMG_0003.tif"]),
                GroupSignal::TiffCaptureTime
            ),
            (files(&["IMG_0001.tif"]), GroupSignal::Singles),
        ]
    );

    // One timed chunk is no split, so nothing collects.
    let dir = tree("grouping_lone_frame");
    frame(&dir, "IMG_0001.tif", Some("2026:08:29 10:00:00"));
    let proposal = propose(&dir).expect("must propose");
    assert_eq!(
        split(&proposal),
        [(files(&["IMG_0001.tif"]), GroupSignal::Both)]
    );
    frame(&dir, "result.tif", None);
    let proposal = propose(&dir).expect("must propose");
    assert_eq!(
        split(&proposal),
        [
            (files(&["IMG_0001.tif"]), GroupSignal::CaptureTime),
            (files(&["result.tif"]), GroupSignal::Untimed),
        ]
    );
}

#[test]
fn group_confidence_follows_the_camera_sequence() {
    let proposed = |dir: &Path| -> Vec<(Confidence, Option<GroupSequence>)> {
        let proposal = propose(dir).expect("must propose");
        proposal
            .groups
            .iter()
            .map(|group| (group.confidence, group.sequence))
            .collect()
    };
    let bracket = |first, last| {
        Some(GroupSequence {
            kind: SequenceKind::FocusBracket,
            first,
            last,
            total: None,
        })
    };

    let complete = scenario("om-bracket-long-interval");
    assert_eq!(
        proposed(&complete),
        [(Confidence::Confident, bracket(Some(1), Some(12)))]
    );
    assert_eq!(
        proposed(&scenario("om-bracket-missing-shot")),
        [(Confidence::Unsure, bracket(Some(1), Some(15)))]
    );

    // No gap, but the first shot is missing.
    let dir = tree("grouping_confidence_headless");
    for number in 2..=12 {
        let name = format!("P514{number:04}.tif");
        std::fs::copy(complete.join(&name), dir.join(&name)).expect("scenario frame must copy");
    }
    assert_eq!(
        proposed(&dir),
        [(Confidence::Likely, bracket(Some(2), Some(12)))]
    );

    let canon = proposed(&scenario("canon-bracket-no-index"));
    assert_eq!(canon.len(), 2);
    for (confidence, sequence) in canon {
        let sequence = sequence.expect("a marked bracket reports its sequence");
        assert_eq!(confidence, Confidence::Likely);
        assert_eq!(sequence.kind, SequenceKind::FocusBracket);
        assert_eq!((sequence.first, sequence.last), (None, None));
    }

    let dir = tree("grouping_confidence_manual");
    frame(&dir, "IMG_0001.tif", Some("2026:08:29 10:00:00"));
    frame(&dir, "IMG_0002.tif", Some("2026:08:29 10:00:01"));
    assert_eq!(proposed(&dir), [(Confidence::Likely, None)]);
    frame(&dir, "result.tif", None);
    assert_eq!(
        proposed(&dir),
        [(Confidence::Likely, None), (Confidence::Unsure, None)]
    );
    write_capture_log(
        &dir,
        &[0, 1_000_000],
        &[
            ("IMG_0001.tif", 0, Counted),
            ("IMG_0002.tif", 1_000_000, Counted),
            ("result.tif", 2_000_000, Counted),
        ],
    );
    assert_eq!(proposed(&dir), [(Confidence::Confident, None)]);

    let dir = tree("grouping_confidence_untimed");
    frame(&dir, "00.tif", None);
    assert_eq!(proposed(&dir), [(Confidence::Likely, None)]);
    let chosen = one_group(&dir, vec![dir.join("00.tif")]);
    assert_eq!(chosen.confidence, Confidence::Confident);
    assert_eq!(chosen.confidence.label(), "confident");
}
