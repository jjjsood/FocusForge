// SPDX-License-Identifier: GPL-3.0-or-later

//! `capture plan`: the printed plan, its JSON form, the violation report for
//! bad settings and the parameter listing in `--help`. `capture watch`: the
//! live stack over a folder that fills while the command runs.

#![cfg(feature = "capture")]

mod common;

#[path = "../../core/tests/common/raw_dng.rs"]
mod raw_dng;

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use focusforge_core::fuse::{LiveDepthMap, LiveFold};
use focusforge_core::host;
use focusforge_core::io::{Rect, TiffSpec, TiffStack, TiffWriter, open_frame_set};
use focusforge_core::params::{ParamValue, ParamValues, resolve_in, resolved_values};
use focusforge_core::step_plan::{Optics, PLAN_PARAMS, StepPlan, plan};
use focusforge_core::tile::HostBudget;
use focusforge_core::tile::plan::DEFAULT_TILE_SIZE;

fn run(test: &str, args: &[&str]) -> Output {
    common::cli_bin(test)
        .arg("capture")
        .arg("plan")
        .args(args)
        .output()
        .expect("the CLI binary starts")
}

fn set_args<'a>(settings: &[&'a str]) -> Vec<&'a str> {
    settings.iter().flat_map(|s| ["--set", s]).collect()
}

fn expected_plan(settings: &[(&str, ParamValue)]) -> StepPlan {
    let explicit: ParamValues = settings
        .iter()
        .map(|(id, value)| ((*id).to_string(), value.clone()))
        .collect();
    let resolved = resolve_in(
        &PLAN_PARAMS,
        &explicit,
        None,
        &focusforge_core::host::snapshot(),
    )
    .expect("settings are inside the schema bounds");
    plan(&resolved_values(&resolved))
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("stderr is UTF-8")
}

fn devices(test: &str, args: &[&str]) -> Output {
    common::cli_bin(test)
        .args(["capture", "devices"])
        .args(args)
        .output()
        .expect("the CLI binary starts")
}

#[cfg(all(
    feature = "capture-wemacro",
    feature = "capture-grbl",
    feature = "capture-process"
))]
#[test]
fn capture_devices_refuses_an_unknown_backend_and_one_without_a_device_setting() {
    for id in ["nonesuch", "process"] {
        let output = devices(&format!("capture_devices_refuses_{id}"), &[id]);
        assert_eq!(output.status.code(), Some(1), "{id}");
        let err = stderr(&output);
        assert!(err.starts_with("error: "), "{id}: {err}");
        assert!(err.contains(id), "{id}: {err}");
        assert!(err.contains("searchable: wemacro, grbl"), "{id}: {err}");
        assert!(output.stdout.is_empty(), "{id}");
    }
}

#[cfg(all(feature = "capture-wemacro", feature = "capture-grbl"))]
#[test]
fn capture_devices_refuses_a_transport_the_backend_does_not_take() {
    let output = devices(
        "capture_devices_grbl_transport",
        &["grbl", "--transport", "usb"],
    );
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(
        err.starts_with("error: backend setting `transport`: unknown setting; known: "),
        "{err}"
    );
    assert!(output.stdout.is_empty());

    let output = devices(
        "capture_devices_bad_transport",
        &["wemacro", "--transport", "serial"],
    );
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(
        err.contains("unknown transport `serial`; known: usb, bluetooth"),
        "{err}"
    );
}

#[test]
fn capture_devices_help_says_nothing_is_opened() {
    let output = devices("capture_devices_help", &["--help"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let help = stdout(&output)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(help.contains("opens no port"), "{help}");
    assert!(help.contains("connects to nothing"), "{help}");
    assert!(help.contains("--transport"), "{help}");
}

#[test]
fn capture_plan_prints_text_and_json() {
    let lens = [
        "magnification=1",
        "optics=lens",
        "aperture=8",
        "overlap=25",
        "range_mm=5",
        "frame_seconds=3",
        "frame_mb=50",
    ];
    let output = run("capture_plan_prints_text", &set_args(&lens));
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    for expected in ["f/8", "563.2 µm", "422.4 µm", "13", "39 s", "650 MB"] {
        assert!(text.contains(expected), "missing `{expected}` in:\n{text}");
    }

    let mut args = set_args(&lens);
    args.push("--json");
    let output = run("capture_plan_prints_lens_json", &args);
    assert!(output.status.success(), "{}", stderr(&output));
    let value: serde_json::Value = serde_json::from_str(&stdout(&output)).expect("one JSON object");
    assert_eq!(value["optics"]["kind"], "lens");
    assert!(value["optics"].get("na").is_none());
    let parsed: StepPlan = serde_json::from_value(value).expect("a StepPlan");
    assert_eq!(
        parsed,
        expected_plan(&[
            ("magnification", ParamValue::Float(1.0)),
            ("optics", ParamValue::Enum("lens".into())),
            ("aperture", ParamValue::Float(8.0)),
            ("overlap", ParamValue::Float(25.0)),
            ("range_mm", ParamValue::Float(5.0)),
            ("frame_seconds", ParamValue::Float(3.0)),
            ("frame_mb", ParamValue::Float(50.0)),
        ])
    );

    let objective = ["optics=objective", "na=0.25", "overlap=25", "range_mm=1"];
    let mut args = set_args(&objective);
    args.push("--json");
    let output = run("capture_plan_prints_objective_json", &args);
    assert!(output.status.success(), "{}", stderr(&output));
    let value: serde_json::Value = serde_json::from_str(&stdout(&output)).expect("one JSON object");
    assert_eq!(value["optics"]["kind"], "objective");
    assert!(value["optics"].get("aperture").is_none());
    let parsed: StepPlan = serde_json::from_value(value).expect("a StepPlan");
    assert_eq!(parsed.optics, Optics::Objective { na: 0.25 });
    assert_eq!((parsed.step_nm, parsed.frames), (6600, 153));
}

#[test]
fn capture_plan_rejects_bad_settings() {
    let bad = [
        "nonsense=1",
        "overlap=91",
        "aperture=0",
        "range_mm=-1",
        "magnification=abc",
        "optics=prism",
    ];
    for setting in bad {
        let output = run("capture_plan_rejects_one", &set_args(&[setting]));
        assert_eq!(output.status.code(), Some(1), "{setting}");
        let key = setting.split('=').next().unwrap();
        let err = stderr(&output);
        assert!(err.starts_with("error: "), "{setting}: {err}");
        assert!(err.contains(key), "{setting}: {err}");
        assert!(!err.contains("panicked"), "{setting}: {err}");
        assert!(output.stdout.is_empty(), "{setting}");
    }

    let output = run(
        "capture_plan_rejects_three",
        &set_args(&["nonsense=1", "overlap=91", "aperture=0"]),
    );
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    for key in ["nonsense", "overlap", "aperture"] {
        assert!(err.contains(key), "missing `{key}` in:\n{err}");
    }
}

#[test]
fn capture_plan_help_lists_every_parameter() {
    let output = run("capture_plan_help", &["--help"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let help = stdout(&output);
    for desc in PLAN_PARAMS.iter() {
        assert!(help.contains(&desc.id), "missing id `{}`", desc.id);
        assert!(help.contains(&desc.label), "missing label `{}`", desc.label);
        let default = match &desc.default {
            ParamValue::Float(v) => v.to_string(),
            ParamValue::Enum(v) => v.clone(),
            other => panic!("unexpected default {other:?}"),
        };
        assert!(
            help.contains(&format!("default {default}")),
            "missing default {default} of `{}`:\n{help}",
            desc.id
        );
    }
    assert!(
        help.contains("`step-plan`"),
        "pointer to step-plan:\n{help}"
    );
}

/// A running `capture watch` whose stdout lines are collected as they come.
struct Watch {
    child: Child,
    lines: Vec<String>,
    rx: Receiver<String>,
}

struct Finished {
    code: Option<i32>,
    lines: Vec<String>,
    stderr: String,
}

impl Watch {
    fn spawn(test: &str, cwd: &Path, args: &[&str]) -> Self {
        let mut child = common::cli_bin(test)
            .current_dir(cwd)
            .args(["capture", "watch"])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the CLI binary starts");
        let stdout = child.stdout.take().expect("stdout is piped");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Watch {
            child,
            lines: Vec::new(),
            rx,
        }
    }

    /// Blocks until `count` lines contain `needle`.
    fn wait_for(&mut self, needle: &str, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(120);
        while self.lines.iter().filter(|l| l.contains(needle)).count() < count {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(line) => self.lines.push(line),
                Err(_) => panic!(
                    "{count} line(s) with `{needle}` never came:\n{}",
                    self.lines.join("\n")
                ),
            }
        }
    }

    /// Takes in the lines printed since the last look.
    #[cfg(target_os = "linux")]
    fn drain(&mut self) {
        while let Ok(line) = self.rx.try_recv() {
            self.lines.push(line);
        }
    }

    /// Copies each frame into `dir` once the watch reported the one before.
    fn feed(&mut self, dir: &Path, needle: &str, frames: &[PathBuf]) {
        let already = self.lines.iter().filter(|l| l.contains(needle)).count();
        for (i, frame) in frames.iter().enumerate() {
            std::fs::copy(frame, dir.join(frame.file_name().unwrap())).unwrap();
            self.wait_for(needle, already + i + 1);
        }
    }

    fn finish(mut self) -> Finished {
        let output = self.child.wait_with_output().expect("the watch ends");
        self.lines.extend(self.rx.iter());
        Finished {
            code: output.status.code(),
            lines: self.lines,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}

fn mantis_frames(range: std::ops::Range<usize>) -> Vec<PathBuf> {
    range
        .map(|i| common::mantis_512_dir().join(format!("frames/{i:02}.tif")))
        .collect()
}

fn path_arg(path: &Path) -> &str {
    path.to_str().expect("a UTF-8 path")
}

fn events(lines: &[String]) -> Vec<serde_json::Value> {
    lines
        .iter()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("`{line}`: {e}")))
        .collect()
}

/// `stack` with the live stack's settings, then both payloads exported.
fn batch_depth_map(cwd: &Path) -> (PathBuf, PathBuf) {
    let out_dir = cwd.join("batch");
    std::fs::create_dir_all(&out_dir).unwrap();
    let frames_dir = common::mantis_512_dir();
    let stack = common::push_no_gpu(vec![
        "stack",
        path_arg(&frames_dir),
        "-o",
        path_arg(&out_dir),
        "--algorithm",
        "depth-map",
        "--no-align",
        "--no-crop",
        "--set",
        "equalize=false",
    ]);
    let out = common::run_in(&mut common::cli_bin("capture_watch_batch"), cwd, &stack);
    assert!(out.success, "stack: {}", out.stderr);
    let composite = out_dir.join("composite.tif");
    let zmap = out_dir.join("zmap.tif");
    let out = common::run_in(
        &mut common::cli_bin("capture_watch_batch"),
        cwd,
        &[
            "export",
            path_arg(&out_dir.join("mantis-512.ffp")),
            "-o",
            path_arg(&composite),
            "--zmap",
            path_arg(&zmap),
        ],
    );
    assert!(out.success, "export: {}", out.stderr);
    (composite, zmap)
}

#[test]
fn capture_watch_replayed_folder_matches_batch_depth_map() {
    let cwd = common::tmp_dir("capture_watch_replay");
    let (batch_composite, batch_zmap) = batch_depth_map(&cwd);
    let frames = mantis_frames(0..8);

    // Text report.
    let (dir, live, live_zmap) = (cwd.join("in-text"), cwd.join("a.tif"), cwd.join("a-z.tif"));
    std::fs::create_dir_all(&dir).unwrap();
    let mut watch = Watch::spawn(
        "capture_watch_replay_text",
        &cwd,
        &[
            path_arg(&dir),
            "--frames",
            "8",
            "-o",
            path_arg(&live),
            "--zmap",
            path_arg(&live_zmap),
        ],
    );
    watch.feed(&dir, "accepted ", &frames);
    let done = watch.finish();
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    let accepted: Vec<&String> = done
        .lines
        .iter()
        .filter(|l| l.starts_with("accepted "))
        .collect();
    assert_eq!(accepted.len(), 8, "{:?}", done.lines);
    for (k, line) in accepted.iter().enumerate() {
        let prefix = format!("accepted {k} {k:02}.tif tiles=");
        let tiles = line
            .strip_prefix(&prefix)
            .unwrap_or_else(|| panic!("`{line}` does not start with `{prefix}`"));
        assert!(tiles.parse::<usize>().unwrap() >= 1, "{line}");
    }
    assert_eq!(
        common::read_whole(&live),
        common::read_whole(&batch_composite)
    );
    assert_eq!(
        common::read_whole(&live_zmap),
        common::read_whole(&batch_zmap)
    );

    // JSON events.
    let (dir, live, live_zmap) = (cwd.join("in-json"), cwd.join("b.tif"), cwd.join("b-z.tif"));
    std::fs::create_dir_all(&dir).unwrap();
    let mut watch = Watch::spawn(
        "capture_watch_replay_json",
        &cwd,
        &[
            path_arg(&dir),
            "--frames",
            "8",
            "--json",
            "-o",
            path_arg(&live),
            "--zmap",
            path_arg(&live_zmap),
        ],
    );
    watch.feed(&dir, "\"event\":\"accepted\"", &frames);
    let done = watch.finish();
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    let events = events(&done.lines);
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    let mut expected = vec!["geometry"];
    expected.extend(["accepted"; 8]);
    expected.push("stopped");
    assert_eq!(kinds, expected);
    let geometry = &events[0];
    assert_eq!(
        (geometry["width"].as_u64(), geometry["height"].as_u64()),
        (Some(512), Some(512))
    );
    assert_eq!(geometry["cells"].as_array().unwrap().len(), 64);
    assert_eq!(
        geometry["cells"][0],
        serde_json::json!({"x": 0, "y": 0, "width": 64, "height": 64})
    );
    for (k, event) in events[1..9].iter().enumerate() {
        assert_eq!(event["index"], k);
        assert_eq!(event["file"], format!("{k:02}.tif"));
        assert!(event["tiles_updated"].as_u64().unwrap() >= 1);
        assert!(event["update_ms"].as_f64().unwrap() >= 0.0);
        assert_eq!(event["cells"].as_array().unwrap().len(), 64);
    }
    let stopped = &events[9];
    assert_eq!(stopped["reason"], "frames");
    assert_eq!(stopped["frames"], 8);
    assert_eq!(stopped["output"], path_arg(&live));
    assert_eq!(
        common::read_whole(&live),
        common::read_whole(&batch_composite)
    );
    assert_eq!(
        common::read_whole(&live_zmap),
        common::read_whole(&batch_zmap)
    );
}

/// Writes `samples` as a `width` x `height` frame with `spp` samples per pixel.
fn write_frame(path: &Path, (width, height, spp): (u32, u32, u32), samples: &[u16]) {
    let spec = TiffSpec {
        width,
        height,
        samples_per_pixel: spp,
        description: None,
    };
    let mut writer = TiffWriter::create(path, spec).expect("frame create");
    let whole = Rect {
        x: 0,
        y: 0,
        width,
        height,
    };
    writer.write_tile(whole, samples).expect("frame write");
    writer.finish().expect("frame finish");
}

/// Three 256 px windows of the sharpest `mantis-512` frame, each 5 x 3 px
/// further along, so they differ by a known translation.
fn drifting_frames(dir: &Path) -> Vec<PathBuf> {
    std::fs::create_dir_all(dir).unwrap();
    let stack = TiffStack::open(common::mantis_512_dir()).expect("mantis-512 opens");
    let (width, height) = (256, 256);
    (0..3u32)
        .map(|i| {
            let window = Rect {
                x: 128 + 5 * i,
                y: 128 + 3 * i,
                width,
                height,
            };
            let tile = stack.read_tile(3, window).expect("a window");
            let path = dir.join(format!("{i:02}.tif"));
            write_frame(
                &path,
                (width, height, tile.samples_per_pixel),
                &tile.samples,
            );
            path
        })
        .collect()
}

/// Writes the core live fold of `frames` with the default `depth-map`
/// settings, aligned or not.
fn core_live_fold(frames: &[PathBuf], align: bool, composite: &Path, zmap: &Path) {
    let algorithm = focusforge_core::registry::find_stack("depth-map").expect("registered");
    let snapshot = host::snapshot();
    let resolved = resolve_in(algorithm.params(), &ParamValues::new(), None, &snapshot)
        .expect("the defaults resolve");
    let values = resolved_values(&resolved);
    let mut fold: Option<LiveFold> = None;
    for frame in frames {
        let budget = HostBudget::host_derived(&snapshot);
        let opened = open_frame_set(std::slice::from_ref(frame), budget).expect("the frame opens");
        let (width, height) = opened.reader.dimensions();
        let samples = opened.reader.frame(0).samples_per_pixel;
        fold.get_or_insert_with(|| {
            let live = LiveDepthMap::new(width, height, samples, &values, DEFAULT_TILE_SIZE)
                .expect("the stack plans");
            LiveFold::new(live, align)
        })
        .fold(opened.reader)
        .expect("the frame folds");
    }
    let fold = fold.expect("a frame");
    fold.live()
        .write(composite, Some(zmap))
        .expect("the reference writes");
}

#[test]
fn capture_watch_align_writes_the_core_aligned_fold() {
    let cwd = common::tmp_dir("capture_watch_align");
    let frames = drifting_frames(&cwd.join("frames"));
    let other_size = common::fixtures_dir().join("mantis-64/frames/00.tif");

    let mut cases = vec![("aligned", true, false), ("unaligned", false, false)];
    #[cfg(feature = "gpu")]
    cases.extend([("aligned-cpu", true, true), ("unaligned-cpu", false, true)]);
    let mut composites = Vec::new();
    for (case, align, cpu) in cases {
        let dir = cwd.join(case);
        std::fs::create_dir_all(&dir).unwrap();
        for good in &frames[..2] {
            std::fs::copy(good, dir.join(good.file_name().unwrap())).unwrap();
        }
        std::fs::copy(&other_size, dir.join("01-other.tif")).unwrap();
        let live = cwd.join(format!("{case}.tif"));
        let zmap = cwd.join(format!("{case}-zmap.tif"));
        let mut args = vec![
            path_arg(&dir),
            "--frames",
            "3",
            "-o",
            path_arg(&live),
            "--zmap",
            path_arg(&zmap),
        ];
        if align {
            args.push("--align");
        }
        if cpu {
            args.push("--cpu");
        }
        let mut watch = Watch::spawn(&format!("capture_watch_align_{case}"), &cwd, &args);
        watch.wait_for("rejected 01-other.tif: ", 1);
        watch.feed(&dir, "accepted ", &frames[2..]);
        let done = watch.finish();
        assert_eq!(done.code, Some(0), "{case}: {}", done.stderr);
        assert_eq!(
            done.stderr.contains("--cpu given: aligning on the CPU"),
            align && cpu,
            "{case}: {}",
            done.stderr
        );
        let skipped = done
            .lines
            .iter()
            .find(|l| l.starts_with("rejected 01-other.tif: "))
            .unwrap_or_else(|| panic!("{case}: {:?}", done.lines));
        assert!(
            skipped.contains("64x64") && skipped.contains("256x256"),
            "{case}: {skipped}"
        );

        let (expected, expected_zmap) = (
            cwd.join(format!("{case}-core.tif")),
            cwd.join(format!("{case}-core-zmap.tif")),
        );
        core_live_fold(&frames, align, &expected, &expected_zmap);
        assert!(
            common::read_whole(&live) == common::read_whole(&expected),
            "{case}: the composite differs from the core fold"
        );
        assert!(
            common::read_whole(&zmap) == common::read_whole(&expected_zmap),
            "{case}: the Z-Map differs from the core fold"
        );
        composites.push(common::read_whole(&live));
    }
    assert!(
        composites[0] != composites[1],
        "alignment changes nothing on these frames, so the flag would not show"
    );

    let help = common::cli_bin("capture_watch_align_help")
        .args(["capture", "watch", "--help"])
        .output()
        .expect("the CLI binary starts");
    let help = stdout(&help)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        help.contains("unaligned unless `--align` is given"),
        "{help}"
    );
    assert!(
        help.contains("--align Align each frame to the first"),
        "{help}"
    );
    #[cfg(feature = "gpu")]
    assert!(help.contains("--cpu Align on the CPU"), "{help}");
}

/// `frames` with the middle one replaced by mostly noise, which no
/// registration can match.
fn frames_with_a_noise_frame(dir: &Path) -> Vec<PathBuf> {
    let frames = drifting_frames(dir);
    let stack = TiffStack::open_files(&frames).expect("the frames open");
    let whole = Rect {
        x: 0,
        y: 0,
        width: 256,
        height: 256,
    };
    let tile = stack.read_tile(1, whole).expect("the middle frame");
    let mut state = 0xBEEF_0042u32;
    let noisy: Vec<u16> = tile
        .samples
        .iter()
        .map(|&s| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (0.2 * f64::from(s) + 0.8 * f64::from(state % 60_000)) as u16
        })
        .collect();
    drop(stack);
    write_frame(&frames[1], (256, 256, tile.samples_per_pixel), &noisy);
    frames
}

#[test]
fn capture_watch_reports_alignment_outcome() {
    let cwd = common::tmp_dir("capture_watch_alignment");
    let frames = frames_with_a_noise_frame(&cwd.join("frames"));
    let watch_frames = |case: &str, extra: &[&str], needle: &str| {
        let dir = cwd.join(case);
        std::fs::create_dir_all(&dir).unwrap();
        let live = cwd.join(format!("{case}.tif"));
        let mut args = vec![path_arg(&dir), "--frames", "3", "-o", path_arg(&live)];
        args.extend_from_slice(extra);
        let mut watch = Watch::spawn(&format!("capture_watch_alignment_{case}"), &cwd, &args);
        watch.feed(&dir, needle, &frames);
        let done = watch.finish();
        assert_eq!(done.code, Some(0), "{case}: {}", done.stderr);
        done
    };
    let json_needle = "\"event\":\"accepted\"";
    let accepted = |lines: &[String]| -> Vec<serde_json::Value> {
        events(lines)
            .into_iter()
            .filter(|e| e["event"] == "accepted")
            .collect()
    };

    let off = watch_frames("json-off", &["--json"], json_needle);
    let off = accepted(&off.lines);
    assert_eq!(off.len(), 3);
    for event in &off {
        assert_eq!(
            event["alignment"],
            serde_json::json!({"status": "not-aligned"})
        );
    }

    let on = watch_frames("json-on", &["--json", "--align"], json_needle);
    let on = accepted(&on.lines);
    assert_eq!(on.len(), 3);
    assert_eq!(
        on[0]["alignment"],
        serde_json::json!({"status": "reference"})
    );
    assert_eq!(on[1]["alignment"]["status"], "diverged", "{}", on[1]);
    let reason = on[1]["alignment"]["reason"].as_str().expect("a reason");
    assert!(
        !reason.is_empty() && reason.chars().all(|c| c.is_ascii_lowercase() || c == '-'),
        "{reason}"
    );
    let aligned = on[2]["alignment"]["status"].as_str().expect("a status");
    assert!(
        ["converged", "hit-cap", "stalled"].contains(&aligned),
        "{}",
        on[2]
    );

    let human = watch_frames("human-on", &["--align"], "accepted ");
    let lines: Vec<&String> = human
        .lines
        .iter()
        .filter(|l| l.starts_with("accepted "))
        .collect();
    assert_eq!(lines.len(), 3, "{:?}", human.lines);
    let words: Vec<&str> = reason.split('-').collect();
    let pascal: String = words
        .iter()
        .map(|w| w[..1].to_uppercase() + &w[1..])
        .collect();
    assert_eq!(
        lines[1].split_once(" tiles=").unwrap().0,
        "accepted 1 01.tif"
    );
    assert!(
        lines[1].ends_with(&format!(" diverged({pascal})")),
        "`{}` for reason {reason}",
        lines[1]
    );
    for (k, line) in [(0, lines[0]), (2, lines[2])] {
        let tiles = line
            .strip_prefix(&format!("accepted {k} {k:02}.tif tiles="))
            .unwrap_or_else(|| panic!("`{line}`"));
        assert!(tiles.parse::<usize>().is_ok(), "`{line}`");
    }
}

#[test]
fn capture_watch_reports_and_skips_a_bad_frame() {
    let cwd = common::tmp_dir("capture_watch_bad_frame");
    let dir = cwd.join("in");
    std::fs::create_dir_all(&dir).unwrap();
    let frames = mantis_frames(0..6);
    for good in &frames[..2] {
        std::fs::copy(good, dir.join(good.file_name().unwrap())).unwrap();
    }
    let bytes = std::fs::read(&frames[2]).unwrap();
    std::fs::write(dir.join("02-truncated.tif"), &bytes[..bytes.len() / 2]).unwrap();
    std::fs::copy(
        common::fixtures_dir().join("mantis-64/frames/00.tif"),
        dir.join("03-small.tif"),
    )
    .unwrap();
    let live = cwd.join("live.tif");

    let mut watch = Watch::spawn(
        "capture_watch_bad_frame",
        &cwd,
        &[
            path_arg(&dir),
            "--frames",
            "4",
            "--settle-timeout",
            "1",
            "-o",
            path_arg(&live),
        ],
    );
    watch.wait_for("rejected 02-truncated.tif: ", 1);
    watch.wait_for("rejected 03-small.tif: ", 1);
    watch.feed(&dir, "accepted ", &frames[4..]);
    let done = watch.finish();
    assert_eq!(done.code, Some(0), "{}", done.stderr);

    let line = |prefix: &str| {
        done.lines
            .iter()
            .find(|l| l.starts_with(prefix))
            .unwrap_or_else(|| panic!("no `{prefix}` line in {:?}", done.lines))
    };
    let truncated = line("rejected 02-truncated.tif: ");
    assert!(
        truncated.len() > "rejected 02-truncated.tif: ".len() + 10,
        "{truncated}"
    );
    let small = line("rejected 03-small.tif: ");
    assert!(
        small.contains("64x64") && small.contains("512x512"),
        "{small}"
    );
    let accepted: Vec<&String> = done
        .lines
        .iter()
        .filter(|l| l.starts_with("accepted "))
        .collect();
    assert_eq!(accepted.len(), 4, "{:?}", done.lines);
    assert!(
        accepted[2].starts_with("accepted 2 04.tif "),
        "{}",
        accepted[2]
    );
    assert!(
        accepted[3].starts_with("accepted 3 05.tif "),
        "{}",
        accepted[3]
    );
    let (_, width, height, _) = common::read_whole(&live);
    assert_eq!((width, height), (512, 512));
}

#[test]
fn capture_watch_stops_on_idle_and_writes_partial_result() {
    let cwd = common::tmp_dir("capture_watch_idle");
    let dir = cwd.join("in");
    std::fs::create_dir_all(&dir).unwrap();
    for frame in mantis_frames(0..3) {
        std::fs::copy(&frame, dir.join(frame.file_name().unwrap())).unwrap();
    }
    let live = cwd.join("live.tif");
    let watch = Watch::spawn(
        "capture_watch_idle",
        &cwd,
        &[path_arg(&dir), "--idle-timeout", "1", "-o", path_arg(&live)],
    );
    let done = watch.finish();
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    let accepted = done
        .lines
        .iter()
        .filter(|l| l.starts_with("accepted "))
        .count();
    assert_eq!(accepted, 3, "{:?}", done.lines);
    assert!(
        done.lines
            .last()
            .unwrap()
            .starts_with("stopped idle: 3 frames"),
        "{:?}",
        done.lines
    );
    assert_eq!(common::read_whole(&live).1, 512);

    // No frame at all: nothing written, exit 1.
    let empty = cwd.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let none = cwd.join("none.tif");
    let done = Watch::spawn(
        "capture_watch_idle_empty",
        &cwd,
        &[
            path_arg(&empty),
            "--idle-timeout",
            "1",
            "-o",
            path_arg(&none),
        ],
    )
    .finish();
    assert_eq!(done.code, Some(1), "{:?}", done.lines);
    assert!(done.stderr.contains("no frame arrived"), "{}", done.stderr);
    assert!(done.stderr.contains(path_arg(&empty)), "{}", done.stderr);
    assert!(!none.exists());
}

#[cfg(unix)]
#[test]
fn capture_watch_stops_on_interrupt_and_writes_partial_result() {
    let cwd = common::tmp_dir("capture_watch_sigint");
    let dir = cwd.join("in");
    std::fs::create_dir_all(&dir).unwrap();
    let live = cwd.join("live.tif");
    let mut watch = Watch::spawn(
        "capture_watch_sigint",
        &cwd,
        &[path_arg(&dir), "-o", path_arg(&live)],
    );
    watch.feed(&dir, "accepted ", &mantis_frames(0..2));
    let signalled = std::process::Command::new("kill")
        .args(["-INT", &watch.child.id().to_string()])
        .status()
        .expect("kill starts");
    assert!(signalled.success());
    let done = watch.finish();
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    assert!(
        done.lines
            .last()
            .unwrap()
            .starts_with("stopped interrupted: 2 frames"),
        "{:?}",
        done.lines
    );
    assert_eq!(common::read_whole(&live).1, 512);
}

#[test]
fn capture_watch_refuses_a_missing_folder() {
    let cwd = common::tmp_dir("capture_watch_missing");
    let missing = cwd.join("nowhere");
    let live = cwd.join("live.tif");
    let done = Watch::spawn(
        "capture_watch_missing",
        &cwd,
        &[path_arg(&missing), "-o", path_arg(&live)],
    )
    .finish();
    assert_eq!(done.code, Some(1));
    assert!(done.stderr.starts_with("error: "), "{}", done.stderr);
    assert!(done.stderr.contains("nowhere"), "{}", done.stderr);
    assert!(!live.exists());
}

#[test]
fn capture_watch_rejects_bad_settings() {
    let cwd = common::tmp_dir("capture_watch_settings");
    let live = cwd.join("live.tif");
    let done = Watch::spawn(
        "capture_watch_settings",
        &cwd,
        &[path_arg(&cwd), "--set", "nonsense=1", "-o", path_arg(&live)],
    )
    .finish();
    assert_eq!(done.code, Some(1));
    assert!(done.stderr.contains("nonsense"), "{}", done.stderr);
}

#[test]
fn capture_watch_accepts_a_raw_frame() {
    let cwd = common::tmp_dir("capture_watch_raw");
    let dir = cwd.join("in");
    std::fs::create_dir_all(&dir).unwrap();
    let source = raw_dng::write_dng(
        &raw_dng::DngSpec::new(12, 64, 4095, [0, 1, 1, 2], vec![512; 64]),
        false,
    );
    std::fs::copy(source.path(), dir.join("frame.dng")).unwrap();
    let live = cwd.join("live.tif");
    let done = Watch::spawn(
        "capture_watch_raw",
        &cwd,
        &[path_arg(&dir), "--frames", "1", "-o", path_arg(&live)],
    )
    .finish();
    assert_eq!(done.code, Some(0), "{} {:?}", done.stderr, done.lines);
    assert!(
        done.lines
            .iter()
            .any(|l| l.starts_with("accepted 0 frame.dng ")),
        "{:?}",
        done.lines
    );
    assert!(live.exists());
}

/// The 61 source frames of the reference stack, in name order: `IMG_*.tif`
/// in the stack's folder or in its `mantis` subfolder.
#[cfg(target_os = "linux")]
fn reference_frames(stack_dir: &Path) -> Vec<PathBuf> {
    for dir in [stack_dir.to_path_buf(), stack_dir.join("mantis")] {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut frames: Vec<PathBuf> = entries
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains("IMG_") && name.ends_with(".tif"))
            })
            .collect();
        if !frames.is_empty() {
            frames.sort();
            return frames;
        }
    }
    panic!("no IMG_*.tif frames under {}", stack_dir.display());
}

/// Peak resident memory of process `pid` in MB (`VmHWM`).
#[cfg(target_os = "linux")]
fn peak_resident_mb(pid: u32) -> f64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).expect("the process runs");
    let kb: f64 = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.trim().trim_end_matches("kB").trim().parse().ok())
        .expect("a VmHWM line");
    kb / 1024.0
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "reads the 16 GB reference stack and runs for minutes"]
fn capture_watch_keeps_up_with_reference_stack_replay() {
    let Some(stack_dir) = common::reference_stack_dir() else {
        return;
    };
    let frames = reference_frames(&stack_dir);
    let cwd = common::tmp_dir("capture_watch_reference_replay");
    let dir = cwd.join("in");
    std::fs::create_dir_all(&dir).unwrap();
    let live = cwd.join("live.tif");
    let count = frames.len().to_string();
    let mut watch = Watch::spawn(
        "capture_watch_reference_replay",
        &cwd,
        &[
            path_arg(&dir),
            "--frames",
            &count,
            "--json",
            "-o",
            path_arg(&live),
        ],
    );
    let accepted_event = "\"event\":\"accepted\"";
    let pid = watch.child.id();
    let mut peak_mb = 0.0;
    for (i, frame) in frames.iter().enumerate() {
        if i + 1 == frames.len() {
            peak_mb = peak_resident_mb(pid);
        }
        watch.drain();
        let accepted = watch
            .lines
            .iter()
            .filter(|l| l.contains(accepted_event))
            .count();
        assert!(
            accepted + 1 >= i,
            "frame {i} landed with {accepted} frames accepted"
        );
        let target = dir.join(frame.file_name().unwrap());
        if std::fs::hard_link(frame, &target).is_err() {
            std::fs::copy(frame, &target).unwrap();
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    watch.wait_for(accepted_event, frames.len());
    let done = watch.finish();
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    let updates: Vec<f64> = events(&done.lines)
        .iter()
        .filter(|e| e["event"] == "accepted")
        .map(|e| e["update_ms"].as_f64().unwrap())
        .collect();
    assert_eq!(updates.len(), frames.len());
    let mean = updates.iter().sum::<f64>() / updates.len() as f64;
    eprintln!(
        "replay: {} frames, mean update {mean:.0} ms, peak resident {peak_mb:.0} MB before the last frame",
        frames.len()
    );
}

/// Frames 00-07 without 04, so the step between 03 and 05 is wider.
fn dropped_frames() -> Vec<PathBuf> {
    let mut frames = mantis_frames(0..4);
    frames.extend(mantis_frames(5..8));
    frames
}

const GAP_PREFIX: &str = "step too large between frame 3 and frame 4 (positions unknown): ";

#[test]
fn capture_watch_reports_focus_gaps() {
    let cwd = common::tmp_dir("capture_watch_gaps");
    let frames = dropped_frames();

    // Text: the line on stderr while running and on stdout before `stopped`.
    let (dir, live) = (cwd.join("in-text"), cwd.join("a.tif"));
    std::fs::create_dir_all(&dir).unwrap();
    let mut watch = Watch::spawn(
        "capture_watch_gaps_text",
        &cwd,
        &[path_arg(&dir), "--frames", "7", "-o", path_arg(&live)],
    );
    watch.feed(&dir, "accepted ", &frames);
    let done = watch.finish();
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    let (last, rest) = done.lines.split_last().unwrap();
    assert!(last.starts_with("stopped frames: 7 frames"), "{last}");
    let printed = rest.iter().position(|l| l.starts_with(GAP_PREFIX));
    let last_accepted = rest.iter().rposition(|l| l.starts_with("accepted "));
    assert!(printed > last_accepted, "{:?}", done.lines);
    let provisional = done
        .stderr
        .lines()
        .filter(|l| l.starts_with(GAP_PREFIX))
        .count();
    assert_eq!(provisional, 1, "{}", done.stderr);

    // JSON: the same pair in `stopped`, and the event sequence unchanged.
    let (dir, live) = (cwd.join("in-json"), cwd.join("b.tif"));
    std::fs::create_dir_all(&dir).unwrap();
    let mut watch = Watch::spawn(
        "capture_watch_gaps_json",
        &cwd,
        &[
            path_arg(&dir),
            "--frames",
            "7",
            "--json",
            "-o",
            path_arg(&live),
        ],
    );
    watch.feed(&dir, "\"event\":\"accepted\"", &frames);
    let done = watch.finish();
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    let parsed = events(&done.lines);
    let kinds: Vec<&str> = parsed
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    let mut expected = vec!["geometry"];
    expected.extend([&"accepted"; 7]);
    expected.push("stopped");
    assert_eq!(kinds, expected);
    let gap = parsed[8]["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["frames"] == serde_json::json!([3, 4]))
        .expect("the pair (3, 4) is flagged");
    assert!(gap["positions_nm"].is_null());
    assert!(!gap["cells"].as_array().unwrap().is_empty());
    for key in ["x", "y", "width", "height"] {
        assert!(gap["cells"][0][key].is_u64(), "{gap}");
    }
    assert!(gap["severity"].as_f64().unwrap() > 0.0);

    // One frame: no pair, no gap.
    for json in [false, true] {
        let name = if json { "one-json" } else { "one-text" };
        let (dir, live) = (cwd.join(name), cwd.join(format!("{name}.tif")));
        std::fs::create_dir_all(&dir).unwrap();
        let mut args = vec![path_arg(&dir), "--frames", "1", "-o", path_arg(&live)];
        if json {
            args.push("--json");
        }
        let mut watch = Watch::spawn(&format!("capture_watch_gaps_{name}"), &cwd, &args);
        watch.feed(&dir, "accepted", &mantis_frames(0..1));
        let done = watch.finish();
        assert_eq!(done.code, Some(0), "{}", done.stderr);
        if json {
            let stopped = events(&done.lines).pop().unwrap();
            assert_eq!(stopped["gaps"], serde_json::json!([]));
        } else {
            assert!(
                done.lines.iter().any(|l| l == "no focus gaps"),
                "{:?}",
                done.lines
            );
        }
    }
}
