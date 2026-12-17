// SPDX-License-Identifier: GPL-3.0-only

//! Process-level coverage of `focusforge-cli stack --image`: the written
//! image against `export`'s, the paths a run reports and every refusal.

use std::path::Path;

use crate::common::{self, CliOutput, bin, fixtures_dir, path_arg, tmp_dir};
use crate::export_formats::read_full_16bit;

/// `stack` over `input` with `laplacian` and the stand-in aligner, `extra`
/// following. The processor path, so two runs agree to the sample.
fn stack(cwd: &Path, input: &Path, extra: &[&str]) -> CliOutput {
    let mut args = vec![
        "stack",
        path_arg(input),
        "--algorithm",
        "laplacian",
        "--align-algorithm",
        "dummy-align",
        "--set",
        "equalize=false",
    ];
    args.extend_from_slice(extra);
    common::run_in(&mut bin(), cwd, &common::push_no_gpu(args))
}

fn export(cwd: &Path, project: &Path, output: &Path) {
    let args = ["export", path_arg(project), "-o", path_arg(output)];
    let run = common::run_in(&mut bin(), cwd, &args);
    assert!(run.success, "export: {}", run.stderr);
}

/// The names in `dir`, sorted; empty when it does not exist.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Copies the `mantis-64` frames into the new directory `to`.
fn copy_frames(to: &Path) {
    let from = fixtures_dir().join("mantis-64/frames");
    std::fs::create_dir_all(to).unwrap();
    for name in names(&from) {
        std::fs::copy(from.join(&name), to.join(&name)).unwrap();
    }
}

fn json(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap_or_else(|err| panic!("not JSON ({err}): {text}"))
}

fn decode_png(path: &Path) -> (u32, u32, png::ColorType, png::BitDepth, Vec<u8>) {
    let file = std::fs::File::open(path).unwrap();
    let mut reader = png::Decoder::new(std::io::BufReader::new(file))
        .read_info()
        .unwrap();
    let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
    reader.next_frame(&mut buf).unwrap();
    let info = reader.info();
    (
        info.width,
        info.height,
        info.color_type,
        info.bit_depth,
        buf,
    )
}

#[test]
fn writes_one_image_per_stack_and_no_project() {
    let cwd = tmp_dir("stack_image_writes");
    let input = fixtures_dir().join("mantis-64");

    // The reference: a project, then `export` with no format flags.
    let projects = cwd.join("projects");
    std::fs::create_dir(&projects).unwrap();
    let run = stack(&cwd, &input, &["-o", path_arg(&projects)]);
    assert!(run.success, "project run: {}", run.stderr);
    let project = projects.join("mantis-64.ffp");
    let (ref_tif, ref_png) = (cwd.join("ref.tif"), cwd.join("ref.png"));
    export(&cwd, &project, &ref_tif);
    export(&cwd, &project, &ref_png);

    // Bare `--image`: TIFF, into `-o`.
    let tiffs = cwd.join("tiffs");
    std::fs::create_dir(&tiffs).unwrap();
    let status = cwd.join("status.ndjson");
    let run = stack(
        &cwd,
        &input,
        &[
            "-o",
            path_arg(&tiffs),
            "--image",
            "--json",
            "--status",
            path_arg(&status),
        ],
    );
    assert!(run.success, "image run: {}", run.stderr);
    assert!(
        run.stderr.contains("write image") && !run.stderr.contains("seal project"),
        "progress text: {}",
        run.stderr
    );
    let image = tiffs.join("mantis-64-laplacian.tif");
    assert_eq!(
        names(&tiffs),
        ["manifest.json", "mantis-64-laplacian.tif"],
        "one image, the manifest and no project"
    );
    assert!(names(&cwd.join(".scratch/held")).is_empty(), "held planes");

    let listed = serde_json::json!([image.display().to_string()]);
    let report = json(&run.stdout);
    assert_eq!(report["outputs"], listed, "report");
    let record = json(std::fs::read_to_string(&status).unwrap().trim());
    assert_eq!(record["outputs"], listed, "status record");
    let manifest = json(&std::fs::read_to_string(tiffs.join("manifest.json")).unwrap());
    assert_eq!(manifest["groups"][0]["outputs"], listed, "manifest");

    let dim = |key: &str| u32::try_from(report[key].as_u64().unwrap()).unwrap();
    let (w, h, spp) = (
        dim("output_width"),
        dim("output_height"),
        dim("samples_per_pixel"),
    );
    // `read_full_16bit` asserts these dimensions on both files.
    assert!(
        read_full_16bit(&image, w, h, spp) == read_full_16bit(&ref_tif, w, h, spp),
        "TIFF samples differ from export's"
    );

    let review = common::run_in(&mut bin(), &cwd, &["review", path_arg(&tiffs), "--json"]);
    assert!(review.success, "review: {}", review.stderr);
    let record = &json(&review.stdout)["results"][0];
    assert_eq!(record["outcome"], "completed", "{record}");
    assert_eq!(record["outputs"], listed, "{record}");
    assert!(record["metrics"].is_null(), "{record}");
    assert_eq!(
        record["metrics_reason"], "the run wrote an image, not a project",
        "{record}"
    );
    assert!(record["error"].is_null(), "{record}");

    // PNG, into `-o`.
    let pngs = cwd.join("pngs");
    std::fs::create_dir(&pngs).unwrap();
    let run = stack(&cwd, &input, &["-o", path_arg(&pngs), "--image", "png"]);
    assert!(run.success, "png run: {}", run.stderr);
    let image = pngs.join("mantis-64-laplacian.png");
    assert!(
        decode_png(&image) == decode_png(&ref_png),
        "PNG samples differ from export's"
    );

    // JPEG, without `-o`: beside the frames.
    let shoot = cwd.join("shoot").join("mantis-64");
    copy_frames(&shoot.join("frames"));
    let run = stack(&cwd, &shoot, &["--image", "jpg"]);
    assert!(run.success, "jpeg run: {}", run.stderr);
    assert!(
        std::fs::read(shoot.join("mantis-64-laplacian.jpg"))
            .unwrap()
            .starts_with(&[0xFF, 0xD8, 0xFF])
    );
    assert!(
        !names(&shoot).iter().any(|n| n.ends_with(".ffp")),
        "{:?}",
        names(&shoot)
    );
    assert!(names(&cwd.join(".scratch/held")).is_empty(), "held planes");
}

#[test]
fn dng_needs_a_raw_stack() {
    let cwd = tmp_dir("stack_image_dng");
    let out = cwd.join("out");
    std::fs::create_dir(&out).unwrap();
    let run = stack(
        &cwd,
        &fixtures_dir().join("mantis-64"),
        &["-o", path_arg(&out), "--image", "dng"],
    );
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    let message = "mantis-64-laplacian.dng: a DNG holds camera RAW data, and this stack's frames \
                   are not camera RAW";
    assert!(run.stderr.contains(message), "{}", run.stderr);
    assert_eq!(names(&out), ["manifest.json"]);
    assert!(
        !cwd.join(".scratch/held").exists(),
        "refused before the fuse"
    );
}

#[test]
fn refuses_an_unknown_extension() {
    let cwd = tmp_dir("stack_image_unknown");
    for (i, flag) in ["--image=webp", "--image="].into_iter().enumerate() {
        let status = format!("status-{i}.ndjson");
        let run = stack(&cwd, &cwd.join("missing"), &[flag, "--status", &status]);
        assert_eq!(run.code, Some(1), "{flag}: {}", run.stderr);
        assert!(
            run.stderr.contains(
                "not an image extension stack can write; use tif, tiff, png, jpg, jpeg or dng"
            ),
            "{flag}: {}",
            run.stderr
        );
        let records = std::fs::read_to_string(cwd.join(&status)).unwrap();
        assert_eq!(records.lines().count(), 1, "{flag}: {records}");
    }
    assert_eq!(names(&cwd), ["status-0.ndjson", "status-1.ndjson"]);
}

#[test]
fn dry_run_plans_the_image_path() {
    let cwd = tmp_dir("stack_image_dry_run");
    let out = cwd.join("out");
    std::fs::create_dir(&out).unwrap();
    let run = stack(
        &cwd,
        &fixtures_dir().join("mantis-64"),
        &["-o", path_arg(&out), "--image", "--dry-run", "--json"],
    );
    assert!(run.success, "{}", run.stderr);
    assert_eq!(
        json(&run.stdout)["would_write"],
        serde_json::json!([out.join("mantis-64-laplacian.tif").display().to_string()])
    );
    assert!(names(&out).is_empty(), "{:?}", names(&out));
}

#[test]
fn refuses_colliding_image_names() {
    let cwd = tmp_dir("stack_image_collision");
    let input = cwd.join("shoot");
    std::fs::create_dir(&input).unwrap();
    let frames = fixtures_dir().join("mantis-64/frames");
    for (name, source) in ["a.tif", "b.tif"].into_iter().zip(names(&frames)) {
        std::fs::copy(frames.join(source), input.join(name)).unwrap();
    }
    std::fs::write(
        cwd.join("groups.toml"),
        "[[group]]\nname = \"x\"\nframes = [\"a.tif\"]\n\n\
         [[group]]\nname = \"x-laplacian\"\nframes = [\"b.tif\"]\n",
    )
    .unwrap();
    let run = stack(&cwd, &input, &["--groups", "groups.toml", "--image"]);
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert!(
        run.stderr.contains("resolve to the same output path"),
        "{}",
        run.stderr
    );
    assert_eq!(names(&input), ["a.tif", "b.tif"]);
}

#[test]
fn refuses_writing_among_the_frames() {
    let cwd = tmp_dir("stack_image_among_frames");
    let (flat, nested) = (cwd.join("flat"), cwd.join("nested"));
    let (inner, other) = (nested.join("frames"), cwd.join("other"));
    copy_frames(&flat);
    copy_frames(&inner);
    std::fs::create_dir(&other).unwrap();
    let frames = names(&flat);

    let flat_again = flat.join(".");
    let cases: [(&Path, &[&str]); 4] = [
        (&flat, &["--image"]),
        (&flat, &["--image", "--dry-run"]),
        (&flat, &["-o", path_arg(&flat_again), "--image"]),
        (&nested, &["-o", path_arg(&inner), "--image"]),
    ];
    for (input, extra) in cases {
        let run = stack(&cwd, input, extra);
        assert_eq!(run.code, Some(1), "{extra:?}: {}", run.stderr);
        assert!(
            run.stderr.contains("-o <another folder>"),
            "{extra:?}: {}",
            run.stderr
        );
    }
    assert_eq!(names(&flat), frames);
    assert_eq!(names(&inner), frames);
    assert!(
        !cwd.join(".scratch/held").exists(),
        "refused before any fuse"
    );

    let run = stack(
        &cwd,
        &flat,
        &["-o", path_arg(&other), "--image", "--dry-run"],
    );
    assert!(run.success, "another folder: {}", run.stderr);
}

#[test]
fn help_describes_the_option() {
    let run = common::run("stack_image_help", &["stack", "--help"]);
    assert!(run.success, "{}", run.stderr);
    let help = run.stdout.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "--image [<EXT>]",
        "TIFF when no extension is given",
        "tif, tiff, png, jpg, jpeg or dng",
        "no project",
    ] {
        assert!(help.contains(needle), "{needle:?} missing: {help}");
    }
    assert!(!help.contains("does not export images"), "{help}");
}
