// SPDX-License-Identifier: GPL-3.0-or-later
//! The folder watch against files that arrive in pieces, stay broken or
//! never come.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use focusforge_capture::folder_watch::{FolderWatch, FolderWatchConfig};
use focusforge_capture::{ErrorKind, Frame, FrameSource};
use tempfile::TempDir;

const POLL: Duration = Duration::from_millis(20);

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(name)
        .join("frames/00.tif");
    fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn watch(dir: &Path, settle: Duration) -> FolderWatch {
    FolderWatch::new(FolderWatchConfig {
        dir: dir.to_path_buf(),
        poll: POLL,
        settle,
        skip_existing: false,
    })
}

fn append(path: &Path, bytes: &[u8]) {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(bytes).unwrap();
}

fn next(watch: &FolderWatch, timeout: Duration) -> Result<Frame, ErrorKind> {
    watch.next_frame(timeout).map_err(|e| e.kind)
}

fn name(frame: &Frame) -> String {
    frame
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

#[test]
fn folder_watch_yields_each_frame_once_after_it_is_complete() {
    for source in [
        "mantis-64-lzw-p1-strip-ii",
        "mantis-64-lzw-p1-strip-mm",
        "mantis-64-deflate-p1-tile-mm",
    ] {
        let bytes = fixture(source);
        let dir = TempDir::new().unwrap();
        let watch = watch(dir.path(), Duration::from_secs(30));
        watch.start().unwrap();

        let target = dir.path().join("a.tif");
        let (first, second) = bytes.split_at(bytes.len() * 6 / 10);
        append(&target, first);
        assert_eq!(
            next(&watch, 10 * POLL),
            Err(ErrorKind::NoFrameArrived),
            "{source}: a half-written file must be held back"
        );
        append(&target, second);
        let frame =
            next(&watch, Duration::from_secs(5)).unwrap_or_else(|k| panic!("{source}: {k}"));
        assert_eq!(frame.path, target, "{source}");
        assert_eq!(
            next(&watch, 10 * POLL),
            Err(ErrorKind::NoFrameArrived),
            "{source}: a frame is yielded once"
        );
        assert!(watch.take_rejected().is_empty(), "{source}");
    }
}

#[test]
fn folder_watch_ignores_other_files_and_orders_pre_existing_ones_first() {
    let bytes = fixture("mantis-64-lzw-p1-strip-ii");
    let dir = TempDir::new().unwrap();
    for file in [
        "b.tif",
        "a.tif",
        "side.tmp",
        "side.xmp",
        "composite.tif",
        "zmap.tif",
    ] {
        fs::write(dir.path().join(file), &bytes).unwrap();
    }
    fs::create_dir(dir.path().join("nested")).unwrap();
    fs::write(dir.path().join("nested/inner.tif"), &bytes).unwrap();

    let watch = watch(dir.path(), Duration::from_secs(30));
    watch.start().unwrap();
    // The first poll has seen the pre-existing files; "0-late" arrives after it.
    assert_eq!(next(&watch, Duration::ZERO), Err(ErrorKind::NoFrameArrived));
    fs::write(dir.path().join("0-late.tif"), &bytes).unwrap();

    let order: Vec<String> = (0..3)
        .map(|_| name(&next(&watch, Duration::from_secs(5)).unwrap()))
        .collect();
    assert_eq!(order, ["a.tif", "b.tif", "0-late.tif"]);
    assert_eq!(next(&watch, 10 * POLL), Err(ErrorKind::NoFrameArrived));
    assert!(watch.take_rejected().is_empty());
}

#[test]
fn folder_watch_stop_wakes_a_blocked_next_frame() {
    let dir = TempDir::new().unwrap();
    let watch = Arc::new(watch(dir.path(), Duration::from_secs(30)));
    watch.start().unwrap();
    let stopper = {
        let watch = Arc::clone(&watch);
        thread::spawn(move || {
            thread::sleep(5 * POLL);
            watch.stop().unwrap();
        })
    };
    let started = Instant::now();
    assert_eq!(
        next(&watch, Duration::from_secs(30)),
        Err(ErrorKind::Stopped)
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    stopper.join().unwrap();
}

#[test]
fn folder_watch_rejects_a_file_that_never_completes() {
    let bytes = fixture("mantis-64-lzw-p1-strip-ii");
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("cut-short.tif"), &bytes[..bytes.len() / 3]).unwrap();
    fs::write(dir.path().join("cut-late.tif"), &bytes[..bytes.len() - 7]).unwrap();
    fs::write(
        dir.path().join("garbage.tif"),
        b"not a tiff at all, just bytes",
    )
    .unwrap();
    fs::write(dir.path().join("good.tif"), &bytes).unwrap();

    let watch = watch(dir.path(), Duration::from_millis(300));
    watch.start().unwrap();
    let frame = next(&watch, Duration::from_secs(5)).unwrap();
    assert_eq!(name(&frame), "good.tif");

    let mut rejected = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while rejected.len() < 3 && Instant::now() < deadline {
        assert_eq!(next(&watch, 5 * POLL), Err(ErrorKind::NoFrameArrived));
        rejected.extend(watch.take_rejected());
    }
    let mut names: Vec<_> = rejected
        .iter()
        .map(|r| r.path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["cut-late.tif", "cut-short.tif", "garbage.tif"]);
    for r in &rejected {
        assert!(!r.reason.is_empty(), "{}", r.path.display());
    }
    assert!(
        watch.take_rejected().is_empty(),
        "rejections are reported once"
    );

    let later: PathBuf = dir.path().join("later.tif");
    fs::write(&later, &bytes).unwrap();
    assert_eq!(next(&watch, Duration::from_secs(5)).unwrap().path, later);
    assert_eq!(next(&watch, 10 * POLL), Err(ErrorKind::NoFrameArrived));
}
