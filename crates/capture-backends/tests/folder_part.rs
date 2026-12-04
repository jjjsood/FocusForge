// SPDX-License-Identifier: GPL-3.0-or-later
//! The `folder` frames part against scripted drops: a trigger that writes the
//! camera's file into a drop folder at fire time, with a chosen camera clock.

#![cfg(all(feature = "folder", feature = "simulator"))]

use std::fs;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use focusforge_capture::profile::Part;
use focusforge_capture::reshoot;
use focusforge_capture::sequencer::{Event, RunControl, Settings, run};
use focusforge_capture::{CaptureError, ErrorKind, Trigger, TriggerCapabilities};
use focusforge_capture_backends::{OpenContext, OpenError, attach_parts, open};
use focusforge_core::io::{
    MetadataTags, StripCompression, StripSpec, StripWriter, TagEntry, read_source_metadata,
};
use focusforge_core::project::capture_log;
use tempfile::TempDir;

fn frames_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames")
}

fn rw2() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/panasonic-lx7-rw2/frame.rw2")
}

/// `YYYY:MM:DD HH:MM:SS` of `secs` since the epoch.
fn exif_text(secs: i64) -> String {
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}:{month:02}:{day:02} {:02}:{:02}:{:02}",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

fn ascii(tag: u16, text: &str) -> TagEntry {
    let mut value = text.as_bytes().to_vec();
    value.push(0);
    TagEntry {
        tag,
        field_type: 2,
        count: value.len() as u32,
        value,
    }
}

/// A small TIFF whose EXIF holds the given capture time, as the camera's clock
/// reads it (seconds since the epoch, read as UTC), and exposure. `None` leaves
/// the date out; `Some(text)` writes the text itself.
fn write_tiff(path: &Path, date: Option<&str>, subsec: Option<&str>, exposure: Option<(u32, u32)>) {
    let mut exif = Vec::new();
    if let Some((n, d)) = exposure {
        let value = [n.to_le_bytes(), d.to_le_bytes()].concat();
        exif.push(TagEntry {
            tag: 33434,
            field_type: 5,
            count: 1,
            value,
        });
    }
    if let Some(date) = date {
        exif.push(ascii(36867, date));
    }
    if let Some(subsec) = subsec {
        exif.push(ascii(37521, subsec));
    }
    let stage = path.parent().unwrap().with_extension("stage");
    fs::create_dir_all(&stage).unwrap();
    let staged = stage.join(path.file_name().unwrap());
    let mut writer = StripWriter::create(
        &staged,
        StripSpec {
            width: 8,
            height: 8,
            samples_per_pixel: 1,
            bits_per_sample: 8,
            compression: StripCompression::None,
            description: None,
            metadata: MetadataTags {
                exif,
                ..Default::default()
            },
        },
    )
    .unwrap();
    writer.write_rows(&[7u8; 64]).unwrap();
    writer.finish().unwrap();
    // Renamed in whole, as an upload that finished.
    fs::rename(&staged, path).unwrap();
}

fn part(settings: &str) -> Part {
    Part {
        backend: "folder".into(),
        settings: settings.parse().unwrap(),
    }
}

fn drop_settings(dir: &Path, extra: &str) -> String {
    format!(
        "dir = {:?}\npoll_s = 0.02\nsettle_s = 1.0\n{extra}",
        dir.display().to_string()
    )
}

/// What the camera does when the trigger fires.
#[derive(Clone, Copy)]
enum Camera {
    Tiff {
        skew_s: i64,
        subsec: bool,
    },
    Raw,
    /// Fires and writes nothing.
    Silent,
}

/// Fires the simulator's trigger and writes the camera's file into `drop`.
struct Dropper {
    inner: Arc<dyn Trigger>,
    drop: PathBuf,
    camera: Camera,
    /// Fire numbers, from 1, whose file the camera never writes.
    withheld: Mutex<Vec<usize>>,
    fired: Mutex<Vec<SystemTime>>,
    /// Each dropped file with its modified time as it landed.
    landed: Mutex<Vec<(PathBuf, SystemTime)>>,
}

impl Dropper {
    fn note(&self, path: &Path) {
        let modified = fs::metadata(path).unwrap().modified().unwrap();
        self.landed
            .lock()
            .unwrap()
            .push((path.to_path_buf(), modified));
    }
}

impl Trigger for Dropper {
    fn capabilities(&self) -> TriggerCapabilities {
        self.inner.capabilities()
    }

    fn fire(&self) -> Result<(), CaptureError> {
        self.inner.fire()?;
        let now = SystemTime::now();
        let n = {
            let mut fired = self.fired.lock().unwrap();
            fired.push(now);
            fired.len()
        };
        if self.withheld.lock().unwrap().contains(&n) {
            return Ok(());
        }
        match self.camera {
            Camera::Tiff { skew_s, subsec } => {
                let at = now.duration_since(UNIX_EPOCH).unwrap().as_secs_f64() + skew_s as f64;
                let text = exif_text(at.floor() as i64);
                let sub = format!("{:03}", ((at.fract()) * 1000.0) as u32);
                let path = self.drop.join(format!("IMG_{n:04}.tif"));
                write_tiff(&path, Some(&text), subsec.then_some(sub.as_str()), None);
                self.note(&path);
            }
            Camera::Raw => {
                let path = self.drop.join(format!("IMG_{n:04}.rw2"));
                fs::copy(rw2(), &path).unwrap();
                self.note(&path);
            }
            Camera::Silent => {}
        }
        Ok(())
    }
}

struct Session {
    _dir: TempDir,
    drop: PathBuf,
    out: PathBuf,
    rig: focusforge_capture::sequencer::Rig,
    dropper: Arc<Dropper>,
}

fn session(camera: Camera, extra: &str, targets_span: i64) -> Result<Session, OpenError> {
    let dir = TempDir::new().unwrap();
    let (drop, out) = (dir.path().join("drop"), dir.path().join("out"));
    fs::create_dir_all(&drop).unwrap();
    fs::create_dir_all(&out).unwrap();
    let ctx = OpenContext {
        out_dir: &out,
        span_nm: Some((0, targets_span)),
        confirmed_drivers: None,
    };
    let settings = format!("frames = {:?}", frames_dir().display().to_string());
    let rail = open("simulator", &settings.parse().unwrap(), &ctx)?;
    let frames = part(&drop_settings(&drop, extra));
    let mut rig = attach_parts(rail, None, Some(&frames), &ctx)?;
    let dropper = Arc::new(Dropper {
        inner: Arc::clone(&rig.trigger),
        drop: drop.clone(),
        camera,
        withheld: Mutex::default(),
        fired: Mutex::default(),
        landed: Mutex::default(),
    });
    rig.trigger = dropper.clone();
    Ok(Session {
        _dir: dir,
        drop,
        out,
        rig,
        dropper,
    })
}

fn go(s: &Session, targets: &[i64], timeout_s: u64) -> (Result<(), String>, Vec<Event>) {
    let settings = Settings {
        settle: Duration::ZERO,
        prerun_nm: 0,
        post_shot: Duration::ZERO,
        frame_timeout: Duration::from_secs(timeout_s),
    };
    let control = RunControl::for_rig(&s.rig);
    let mut events = Vec::new();
    let result = run(&s.rig, targets, &settings, &s.out, false, &control, |e| {
        events.push(e)
    })
    .map(drop)
    .map_err(|e| e.to_string());
    (result, events)
}

fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut all: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.path().is_file())
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    all.sort();
    all
}

/// The detail of the one shot that got no frame.
fn missed(events: &[Event]) -> &str {
    let mut details = events.iter().filter_map(|e| match e {
        Event::Shot {
            missed: Some(detail),
            ..
        } => Some(detail.as_str()),
        _ => None,
    });
    let first = details.next().expect("a shot without a frame");
    assert_eq!(details.next(), None);
    first
}

fn rejected(events: &[Event]) -> Vec<(PathBuf, String)> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Rejected(r) => Some((r.path.clone(), r.reason.clone())),
            _ => None,
        })
        .collect()
}

const TARGETS: [i64; 3] = [0, 300_000, 600_000];

#[test]
fn folder_part_run_matches_each_drop_to_its_shot() {
    for (camera, targets, skew_s) in [
        (
            Camera::Tiff {
                skew_s: 3600,
                subsec: true,
            },
            &TARGETS[..],
            3600,
        ),
        (
            Camera::Tiff {
                skew_s: -3600,
                subsec: false,
            },
            &TARGETS[..],
            -3600,
        ),
        (Camera::Raw, &TARGETS[..1], 0),
    ] {
        // A RAW drop carries its own capture time; the offset is taken from it.
        let offset = match camera {
            Camera::Raw => {
                let meta = read_source_metadata(&rw2());
                let text = meta
                    .exif
                    .iter()
                    .find(|e| e.tag == 36867)
                    .map(|e| {
                        String::from_utf8_lossy(&e.value)
                            .trim_end_matches('\0')
                            .to_string()
                    })
                    .expect("the RAW frame has a capture time");
                focusforge_core::io::parse_exif_datetime(&text)
                    .unwrap()
                    .epoch_seconds as f64
                    - SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_secs_f64()
            }
            _ => skew_s as f64,
        };
        let s = session(camera, &format!("clock_offset_s = {offset}"), 600_000)
            .unwrap_or_else(|e| panic!("{e}"));
        let (result, events) = go(&s, targets, 5);
        result.unwrap_or_else(|e| panic!("{e}"));
        let shots: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Shot { record, .. } => record.frame.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(shots.len(), targets.len());
        let dropped = files(&s.drop);
        assert_eq!(
            dropped.len(),
            targets.len(),
            "the drop folder keeps every file"
        );
        for (name, bytes) in &dropped {
            assert!(shots.contains(name), "{name} is logged as a shot's frame");
            assert_eq!(
                &fs::read(s.out.join(name)).unwrap(),
                bytes,
                "byte-equal copy"
            );
        }
        assert!(
            files(&s.out)
                .iter()
                .all(|(name, _)| !name.ends_with(".partial")),
            "no .partial name is left"
        );
        assert!(rejected(&events).is_empty(), "{:?}", rejected(&events));
        assert_eq!(s.dropper.fired.lock().unwrap().len(), targets.len());
        for (path, modified) in s.dropper.landed.lock().unwrap().iter() {
            let now = fs::metadata(path).unwrap().modified().unwrap();
            assert_eq!(now, *modified, "{} was not touched", path.display());
        }
    }
}

#[test]
fn folder_part_rejects_files_outside_the_window() {
    // Three files are in the folder at start; two foreign ones land mid-run.
    let s = session(
        Camera::Silent,
        "clock_offset_s = 0.0\ntolerance_s = 1.0",
        600_000,
    )
    .unwrap();
    let old = |name: &str| write_tiff(&s.drop.join(name), Some("2001:01:01 00:00:00"), None, None);
    for n in 0..3 {
        old(&format!("old{n}.tif"));
    }
    // Drops a file captured 120 s from now, outside the shot's window.
    let late = |name: &str, exposure: Option<(u32, u32)>| {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        write_tiff(
            &s.drop.join(name),
            Some(&exif_text(now + 120)),
            Some("010"),
            exposure,
        );
    };
    // Starting the run: the existing three are counted once, never listed.
    let (result, events) = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            late("foreign.tif", None);
            late("foreign-exposed.tif", Some((2, 1)));
        });
        go(&s, &TARGETS[..1], 2)
    });
    result.unwrap_or_else(|e| panic!("{e}"));
    let detail = missed(&events);
    assert!(detail.starts_with("no matching file within 2s"), "{detail}");
    let seen = rejected(&events);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert_eq!(seen[0].0, s.drop);
    assert_eq!(
        seen[0].1,
        "3 files were already in the folder and are ignored"
    );
    let mut named: Vec<_> = seen[1..]
        .iter()
        .map(|(p, r)| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                r.as_str(),
            )
        })
        .collect();
    named.sort();
    assert_eq!(named[0].0, "foreign-exposed.tif");
    assert_eq!(named[1].0, "foreign.tif");
    assert!(
        named
            .iter()
            .all(|(_, r)| r.contains("captured at") && r.contains("outside")),
        "{seen:?}"
    );
    assert!(
        named[1].1.contains("± 1.000 s") && named[0].1.contains("± 3.000 s"),
        "exposure widens by its duration: {named:?}"
    );
    assert!(
        detail.contains("foreign.tif"),
        "the detail names the refused files: {detail}"
    );
    assert!(
        files(&s.out)
            .iter()
            .all(|(name, _)| !name.starts_with("foreign")),
        "nothing was copied for a refused file"
    );
}

#[test]
fn folder_part_rejects_files_without_capture_time_and_missing_folders() {
    let s = session(Camera::Silent, "clock_offset_s = 0.0", 600_000).unwrap();
    let (a, b) = (s.drop.join("nodate.tif"), s.drop.join("baddate.tif"));
    write_tiff(&a, None, None, None);
    write_tiff(&b, Some("not a date"), None, None);
    // Both land after start: add them mid-run.
    let (result, events) = std::thread::scope(|scope| {
        let (a, b) = (&a, &b);
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            write_tiff(&a.with_file_name("late-nodate.tif"), None, None, None);
            write_tiff(
                &b.with_file_name("late-baddate.tif"),
                Some("not a date"),
                None,
                None,
            );
        });
        go(&s, &TARGETS[..1], 2)
    });
    result.unwrap_or_else(|e| panic!("{e}"));
    let detail = missed(&events);
    assert!(detail.contains("no capture time"), "{detail}");
    let seen = rejected(&events);
    let names: Vec<_> = seen
        .iter()
        .filter(|(p, _)| p != &s.drop)
        .map(|(p, r)| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                r.clone(),
            )
        })
        .collect();
    assert_eq!(names.len(), 2, "{seen:?}");
    assert!(
        names.iter().all(|(_, r)| r.contains("no capture time")),
        "{names:?}"
    );

    let ctx_dir = TempDir::new().unwrap();
    let ctx = OpenContext {
        out_dir: ctx_dir.path(),
        span_nm: None,
        confirmed_drivers: None,
    };
    let missing = ctx_dir.path().join("missing");
    let file = ctx_dir.path().join("file");
    fs::write(&file, b"x").unwrap();
    for bad in [&missing, &file] {
        let settings: toml::Table = drop_settings(bad, "").parse().unwrap();
        let rail = open(
            "simulator",
            &format!("frames = {:?}", frames_dir().display().to_string())
                .parse()
                .unwrap(),
            &ctx,
        )
        .unwrap();
        let err = attach_parts(
            rail,
            None,
            Some(&Part {
                backend: "folder".into(),
                settings,
            }),
            &ctx,
        )
        .err()
        .expect("the folder is refused");
        let OpenError::Device(e) = err else {
            panic!("{err}")
        };
        assert_eq!(e.kind, ErrorKind::NotConnected);
        assert!(
            e.detail.contains(&bad.display().to_string()),
            "{}",
            e.detail
        );
    }
}

/// A fixed fire time, so no test waits on the wall clock.
const FIRED: u64 = 1_700_000_000;

fn at(secs: f64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs_f64(secs)
}

/// Writes a TIFF whose capture time reads `taken` (seconds, sub-seconds in
/// milliseconds), as the camera's clock.
fn drop_at(dir: &Path, name: &str, taken: f64, exposure: Option<(u32, u32)>) {
    let sub = format!("{:03}", (taken.fract() * 1000.0).round() as u32);
    write_tiff(
        &dir.join(name),
        Some(&exif_text(taken.floor() as i64)),
        Some(&sub),
        exposure,
    );
}

/// Starts the part, then fires a shot at `fired` and waits briefly for a file.
fn wait(s: &Session, fired: f64) -> Result<PathBuf, String> {
    let frames = s.rig.frames.as_ref().unwrap();
    frames.fired(at(fired));
    frames
        .next_frame(Duration::from_millis(400))
        .map(|frame| frame.path)
        .map_err(|e| e.detail)
}

fn reasons(s: &Session) -> Vec<(String, String)> {
    s.rig
        .frames
        .as_ref()
        .unwrap()
        .take_rejected()
        .into_iter()
        .map(|r| {
            (
                r.path.file_name().unwrap().to_string_lossy().into_owned(),
                r.reason,
            )
        })
        .collect()
}

#[test]
fn folder_part_window_is_exact_and_names_late_and_duplicate_files() {
    let f = FIRED as f64;
    let s = session(Camera::Silent, "clock_offset_s = 0.0\ntolerance_s = 1.0", 0).unwrap();
    s.rig.frames.as_ref().unwrap().start().unwrap();

    // 10 ms past the tolerance: refused without an exposure ...
    drop_at(&s.drop, "a.tif", f + 1.010, None);
    let err = wait(&s, f).expect_err("outside the window");
    assert!(err.contains("a.tif"), "{err}");
    let seen = reasons(&s);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].1.contains("outside") && seen[0].1.contains("± 1.000 s"),
        "{seen:?}"
    );

    // ... and matched once the file's own 0.5 s exposure widens the window.
    let second = f + 100.0;
    drop_at(&s.drop, "b.tif", second + 1.010, Some((1, 2)));
    let path = wait(&s, second).expect("the exposure widens the window");
    assert_eq!(path.parent().unwrap(), s.out);
    assert!(reasons(&s).is_empty());

    // A file for the first shot, after the second was fired: late for it.
    // A second file for the served shot: a duplicate of it.
    drop_at(&s.drop, "c.tif", f + 0.5, None);
    drop_at(&s.drop, "d.tif", second + 0.2, None);
    let frames = s.rig.frames.as_ref().unwrap();
    frames
        .next_frame(Duration::from_millis(400))
        .expect_err("neither file is a frame");
    let mut seen = reasons(&s);
    seen.sort();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0].0, "c.tif");
    assert!(
        seen[0].1.starts_with("late for the shot fired at "),
        "{seen:?}"
    );
    assert_eq!(seen[1].0, "d.tif");
    assert!(
        seen[1].1.starts_with("duplicate of the shot fired at "),
        "{seen:?}"
    );
}

#[test]
fn folder_part_reason_names_the_dates_only_when_they_differ() {
    let f = FIRED as f64; // 2023-11-14 22:13:20 UTC
    for (taken, expected) in [
        (
            f - 86_400.0,
            "captured at 2023-11-13 22:13:20.000, outside 2023-11-14 22:13:20.000 ± 1.000 s",
        ),
        (
            f + 30.0,
            "captured at 22:13:50.000, outside 22:13:20.000 ± 1.000 s",
        ),
    ] {
        let s = session(Camera::Silent, "clock_offset_s = 0.0\ntolerance_s = 1.0", 0).unwrap();
        s.rig.frames.as_ref().unwrap().start().unwrap();
        drop_at(&s.drop, "x.tif", taken, None);
        wait(&s, f).expect_err("outside the window");
        assert_eq!(reasons(&s), [("x.tif".to_string(), expected.to_string())]);
    }

    // A reason with the shot's time only, for a camera clock a day behind.
    let s = session(Camera::Silent, "clock_offset_s = -86400.0", 0).unwrap();
    s.rig.frames.as_ref().unwrap().start().unwrap();
    drop_at(&s.drop, "a.tif", f - 86_400.0, None);
    wait(&s, f).expect("the offset takes the file in");
    drop_at(&s.drop, "b.tif", f - 86_400.0 + 0.2, None);
    let frames = s.rig.frames.as_ref().unwrap();
    frames
        .next_frame(Duration::from_millis(400))
        .expect_err("a second file for the shot");
    assert_eq!(
        reasons(&s),
        [(
            "b.tif".to_string(),
            "duplicate of the shot fired at 2023-11-14 22:13:20.000".to_string()
        )]
    );
}

#[test]
fn folder_part_reason_says_whether_the_offset_is_measured() {
    let f = FIRED as f64;
    for (extra, measured) in [("", false), ("clock_offset_s = 3600.0\n", true)] {
        let s = session(Camera::Silent, extra, 0).unwrap();
        s.rig.frames.as_ref().unwrap().start().unwrap();
        drop_at(&s.drop, "x.tif", f + 30.0, None);
        wait(&s, f).expect_err("outside the window");
        let seen = reasons(&s);
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0].1.contains("outside"), "{seen:?}");
        assert_eq!(
            seen[0]
                .1
                .contains("the clock offset is not measured; run the connection test"),
            !measured,
            "{seen:?}"
        );
    }
}

#[test]
fn folder_part_counts_existing_files_once_per_folder() {
    let empty = session(Camera::Silent, "", 0).unwrap();
    let frames = empty.rig.frames.as_ref().unwrap();
    frames.start().unwrap();
    assert!(
        frames.take_rejected().is_empty(),
        "an empty folder has no summary"
    );

    let s = session(Camera::Silent, "", 0).unwrap();
    for n in 0..2 {
        drop_at(&s.drop, &format!("old{n}.tif"), FIRED as f64, None);
    }
    let frames = s.rig.frames.as_ref().unwrap();
    frames.start().unwrap();
    let seen = reasons(&s);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(
        seen[0].1,
        "2 files were already in the folder and are ignored"
    );
    frames.stop().unwrap();
    frames.start().unwrap();
    assert!(
        frames.take_rejected().is_empty(),
        "a second start does not recount"
    );
}

#[test]
fn folder_part_no_match_logs_the_shot_without_a_frame() {
    let s = session(Camera::Silent, "clock_offset_s = 0.0", 600_000).unwrap();
    let stray = s.drop.join("stray.tif");
    let (result, events) = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            write_tiff(&stray, Some("2001:01:01 00:00:00"), None, None);
        });
        go(&s, &TARGETS[..1], 1)
    });
    result.unwrap_or_else(|e| panic!("{e}"));
    let detail = missed(&events);
    assert!(
        detail.starts_with("no matching file") && detail.contains("stray.tif"),
        "{detail}"
    );
    assert!(
        rejected(&events)
            .iter()
            .any(|(p, r)| p.ends_with("stray.tif") && r.contains("outside")),
        "{:?}",
        rejected(&events)
    );
}

fn next_names(s: &Session, count: usize) -> Vec<String> {
    let frames = s.rig.frames.as_ref().unwrap();
    (0..count)
        .map(|_| {
            let frame = frames
                .next_frame(Duration::from_millis(400))
                .expect("a new file is a frame");
            frame
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

#[test]
fn folder_part_without_time_matching_orders_files_by_capture_time() {
    let f = FIRED as f64;
    let s = session(Camera::Silent, "match_by_time = false", 0).unwrap();
    drop_at(&s.drop, "before.tif", f, None);
    s.rig.frames.as_ref().unwrap().start().unwrap();
    // Named in the opposite order of their capture times, years from now.
    drop_at(&s.drop, "a.tif", f + 30.0, None);
    drop_at(&s.drop, "b.tif", f + 10.0, None);
    drop_at(&s.drop, "c.tif", f + 20.0, None);
    assert_eq!(next_names(&s, 3), ["b.tif", "c.tif", "a.tif"]);

    let seen = reasons(&s);
    assert_eq!(
        seen.len(),
        1,
        "only the summary of the file already there: {seen:?}"
    );
    assert_eq!(seen[0].1, "1 file was already in the folder and is ignored");

    // One file per shot: a fourth shot finds nothing new.
    let err = s
        .rig
        .frames
        .as_ref()
        .unwrap()
        .next_frame(Duration::from_millis(200))
        .expect_err("no new file");
    assert!(err.detail.contains("no frame"), "{}", err.detail);
    assert!(reasons(&s).is_empty());
}

#[test]
fn folder_part_without_time_matching_falls_back_to_the_modified_time() {
    let s = session(Camera::Silent, "match_by_time = false", 0).unwrap();
    s.rig.frames.as_ref().unwrap().start().unwrap();
    let base = SystemTime::now() - Duration::from_secs(1000);
    // No capture time in any of them; names sort opposite to modification.
    for (name, age) in [("a.tif", 0), ("b.tif", 300), ("c.tif", 200)] {
        let path = s.drop.join(name);
        write_tiff(&path, None, None, None);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(base - Duration::from_secs(age))
            .unwrap();
    }
    assert_eq!(next_names(&s, 3), ["b.tif", "c.tif", "a.tif"]);
    assert!(
        reasons(&s).is_empty(),
        "no refusal for a missing capture time"
    );
}

#[test]
fn folder_part_connection_test_without_time_matching_measures_no_offset() {
    let s = session(
        Camera::Tiff {
            skew_s: 7200,
            subsec: true,
        },
        "match_by_time = false\nclock_offset_s = 5.0",
        0,
    )
    .unwrap();
    let mut steps = Vec::new();
    let report =
        focusforge_capture::setup::connection_test(&s.rig, Duration::from_secs(3), |step| {
            steps.push(step.clone())
        });
    assert_eq!(
        report.outcome,
        focusforge_capture::setup::Outcome::Ok,
        "{steps:?}"
    );
    assert_eq!(report.clock_offset_s, None);
    let frame = format!("{:?}", steps.iter().find(|s| s.name == "frame").unwrap());
    assert!(frame.contains("no clock offset is measured"), "{frame}");
}

#[test]
fn folder_part_new_offset_changes_the_next_verdict_without_reopening() {
    let f = FIRED as f64;
    let s = session(Camera::Silent, "clock_offset_s = 0.0\ntolerance_s = 1.0", 0).unwrap();
    let frames = s.rig.frames.as_ref().unwrap();
    frames.start().unwrap();

    // A camera an hour ahead: refused while the part still believes in 0 s.
    drop_at(&s.drop, "a.tif", f + 3600.2, None);
    let err = wait(&s, f).expect_err("outside the window");
    assert!(err.contains("a.tif"), "{err}");

    frames.set_clock_offset(3600.0);
    let second = f + 100.0;
    drop_at(&s.drop, "b.tif", second + 3600.2, None);
    let path = wait(&s, second).expect("the new offset takes the next file in");
    assert_eq!(path.parent().unwrap(), s.out);
    assert!(reasons(&s).iter().all(|(name, _)| name == "a.tif"));
}

#[test]
fn folder_part_a_new_start_forgets_the_shots_and_files_of_the_last_one() {
    let f = FIRED as f64;
    let s = session(Camera::Silent, "", 0).unwrap();
    let frames = s.rig.frames.as_ref().unwrap();
    frames.start().unwrap();
    wait(&s, f).expect_err("the shot gets no file");
    frames.stop().unwrap();

    // A connection test fires no shot into the part: the next readable file is it.
    frames.start().unwrap();
    drop_at(&s.drop, "test.tif", f + 9000.0, None);
    assert_eq!(next_names(&s, 1), ["test.tif"]);

    // With time matching off, a file left waiting is old after a new start.
    let off = session(Camera::Silent, "match_by_time = false", 0).unwrap();
    let frames = off.rig.frames.as_ref().unwrap();
    frames.start().unwrap();
    drop_at(&off.drop, "a.tif", f, None);
    drop_at(&off.drop, "b.tif", f + 1.0, None);
    assert_eq!(next_names(&off, 1), ["a.tif"]);
    frames.stop().unwrap();
    frames.start().unwrap();
    frames
        .next_frame(Duration::from_millis(200))
        .expect_err("b.tif was there before this start");
}

#[test]
fn folder_part_ties_frames_to_shots_only_while_matching_by_time() {
    for (extra, matching) in [
        ("clock_offset_s = 0.0", true),
        ("match_by_time = false", false),
    ] {
        let s = session(Camera::Silent, extra, 600_000).unwrap();
        let frames = s.rig.frames.as_ref().unwrap();
        assert_eq!(frames.ties_frames_to_shots(), matching, "{extra}");

        // A file in the run folder's place: the matched drop cannot be copied.
        frames.start().unwrap();
        fs::remove_dir_all(&s.out).unwrap();
        fs::write(&s.out, b"").unwrap();
        drop_at(&s.drop, "a.tif", FIRED as f64, None);
        frames.fired(at(FIRED as f64));
        let err = frames
            .next_frame(Duration::from_secs(5))
            .expect_err("the drop cannot be stored");
        assert_eq!(err.kind, ErrorKind::FrameNotStored, "{extra}: {err}");
    }
}

#[test]
fn folder_part_run_reshoots_a_shot_whose_drop_never_arrived() {
    const LOST: i64 = TARGETS[2];
    // The third shot's file is withheld once, then also in both passes.
    for (withheld, recovered) in [(&[3][..], true), (&[3, 4, 5], false)] {
        let camera = Camera::Tiff {
            skew_s: 0,
            subsec: true,
        };
        let s = session(camera, "clock_offset_s = 0.0", 600_000).unwrap();
        *s.dropper.withheld.lock().unwrap() = withheld.to_vec();
        let settings = Settings {
            settle: Duration::ZERO,
            prerun_nm: 0,
            post_shot: Duration::ZERO,
            frame_timeout: Duration::from_secs(1),
        };
        let control = RunControl::for_rig(&s.rig);
        let mut details = Vec::new();
        let outcome = reshoot::run(
            &s.rig,
            &TARGETS,
            &settings,
            2,
            &s.out,
            false,
            &control,
            |e| {
                if let Event::Shot {
                    record,
                    missed: Some(detail),
                    ..
                } = e
                {
                    details.push((record.target_nm, detail));
                }
            },
        )
        .unwrap_or_else(|e| panic!("{withheld:?}: {e}"));
        assert_eq!(details[0], (LOST, "no frame within 1s".to_string()));
        let coverage = outcome.coverage.expect("the rig delivers frames");
        assert_eq!(coverage.passes[0].missing_nm, [LOST]);
        assert!(
            coverage.passes[0].targets_nm.contains(&LOST),
            "{coverage:?}"
        );
        let framed = capture_log::read(&outcome.summary.log)
            .unwrap()
            .shots
            .iter()
            .any(|shot| shot.target_nm == LOST && shot.frame.is_some());
        assert_eq!(framed, recovered, "{withheld:?}");
        let still: &[i64] = if recovered { &[] } else { &[LOST] };
        assert_eq!(coverage.missing_nm, still, "{withheld:?}");
    }
}
