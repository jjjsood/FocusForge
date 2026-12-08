// SPDX-License-Identifier: GPL-3.0-only

//! Path helpers shared by this crate's integration tests, resolving upward
//! from `CARGO_MANIFEST_DIR` -- never a bare relative string, since a test
//! binary's own cwd is not the workspace root.

use std::path::{Path, PathBuf};

pub mod align;
pub mod staged;

#[path = "reference_stack.rs"]
mod reference_stack;
#[allow(unused_imports)]
pub use reference_stack::{raw_sample_stack_dir, reference_stack_dir};

/// `crates/core/../..` -- the workspace root.
pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

/// `crates/core/../../fixtures` -- the workspace's committed fixture trees.
pub fn fixtures_dir() -> PathBuf {
    workspace_root().join("fixtures")
}

/// `fixtures/mantis-512`, shared by every test file driven off that crop.
///
/// `#[allow(dead_code)]`: each integration test file compiles this shared
/// module into its own binary crate, and not every one of this crate's test
/// binaries calls this helper.
#[allow(dead_code)]
pub fn mantis_512_dir() -> PathBuf {
    fixtures_dir().join("mantis-512")
}

/// `path`'s first image: its width, height, samples per pixel and samples,
/// a float file narrowed to `u16`.
#[allow(dead_code)]
pub fn read_tiff(path: &Path) -> (u32, u32, u32, Vec<u16>) {
    use focusforge_core::io::{Rect, TiffStack};

    let stack = TiffStack::open_staged(path).unwrap();
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let mut samples = vec![0u16; (width * height * spp) as usize];
    let full = Rect::new(0, 0, width, height);
    stack.read_tile_into(0, full, &mut samples).unwrap();
    (width, height, spp, samples)
}

/// `path`'s first image as `f32` samples, interleaved; panics unless the
/// file stores `f32`.
#[allow(dead_code)]
pub fn read_f32(path: &Path) -> Vec<f32> {
    use focusforge_core::io::{Rect, TiffStack};
    use focusforge_core::tile::SampleFormat;

    let stack = TiffStack::open_staged(path).unwrap();
    assert_eq!(stack.sample_format(), SampleFormat::F32, "{path:?}");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let mut samples = vec![0f32; (width * height * spp) as usize];
    let full = Rect::new(0, 0, width, height);
    stack.read_tile_f32_into(0, full, &mut samples).unwrap();
    samples
}

/// Every field of `report`, each `f64` as `f64::to_bits()`, flattened to
/// words: two reports are bit-identical exactly when these are equal.
#[allow(dead_code)]
pub fn equalization_bits(report: &focusforge_core::equalize::EqualizationReport) -> Vec<u64> {
    let mut words = vec![
        report.max_gain.to_bits(),
        report.target_stops.to_bits(),
        report.neutral.to_bits(),
        report.target.to_bits(),
    ];
    for f in &report.frames {
        words.extend([f.mean, f.estimated, f.applied, f.output_mean, f.residual].map(f64::to_bits));
        words.extend([
            u64::from(f.gain),
            u64::from(f.clamped),
            u64::from(f.black),
            f.clipped_samples,
        ]);
    }
    words
}

/// A fresh temporary directory under `CARGO_TARGET_TMPDIR`, removed on drop;
/// its path is absolute on every system.
#[allow(dead_code)]
pub fn target_tmp() -> tempfile::TempDir {
    let base =
        std::path::absolute(env!("CARGO_TARGET_TMPDIR")).expect("the tmp dir is absolutizable");
    tempfile::tempdir_in(base).expect("temporary directory")
}

/// A fresh directory `name` under `CARGO_TARGET_TMPDIR`, wiped and recreated.
#[allow(dead_code)]
pub fn tmp_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `root` holds no file or directory.
#[allow(dead_code)]
pub fn assert_scratch_empty(root: &Path) {
    let left: Vec<_> = match std::fs::read_dir(root) {
        Ok(entries) => entries.flatten().map(|entry| entry.path()).collect(),
        Err(_) => Vec::new(),
    };
    assert!(left.is_empty(), "scratch left behind: {left:?}");
}

/// A Laplacian run of `frames` at 160 px tiles, sealed under `root` with its
/// scratch root at `root/scratch`, no alignment, crop or stage cache.
#[allow(dead_code)]
pub fn fuse_request(
    frames: Vec<PathBuf>,
    root: &Path,
    equalize: Option<focusforge_core::equalize::EqualizeSettings>,
    max_host_memory: Option<u64>,
) -> focusforge_core::pipeline::FuseRequest {
    use focusforge_core::params::{ParamValue, ParamValues};
    use focusforge_core::pipeline::{FuseOutput, FuseRequest};

    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(3));
    FuseRequest {
        frames,
        output: FuseOutput::Seal(root.join("project.ffp")),
        scratch_root: root.join("scratch"),
        staging_key: "develop-once".to_string(),
        algorithm: focusforge_core::registry::find_stack("laplacian")
            .expect("laplacian is registered"),
        explicit,
        align: None,
        crop: false,
        equalize,
        defects: None,
        tile_size: Some(160),
        max_host_memory,
        backend: None,
        align_backend: None,
        resume: false,
        cache: false,
        poll: std::time::Duration::from_millis(5),
        free_space: None,
        raw_precision: Default::default(),
    }
}

/// Fuses `frames` in-process with the registered stack algorithm
/// `algorithm_id` at its default parameters (frames aligned, the crop applied
/// when `crop`) and returns the held result: the fusion's own composite and
/// Z-Map TIFFs under `dir`, independent of any project or render.
#[allow(dead_code)]
pub fn fuse_held(
    frames: &[PathBuf],
    algorithm_id: &str,
    crop: bool,
    dir: &Path,
) -> focusforge_core::project::HeldCheckpoint {
    struct NoopObserver;
    impl focusforge_core::pipeline::StageObserver for NoopObserver {}

    fuse_held_observed(frames, algorithm_id, crop, dir, &NoopObserver)
}

/// [`fuse_held`] reporting to `observer`, so a test can read the run's
/// previews.
#[allow(dead_code)]
pub fn fuse_held_observed(
    frames: &[PathBuf],
    algorithm_id: &str,
    crop: bool,
    dir: &Path,
    observer: &dyn focusforge_core::pipeline::StageObserver,
) -> focusforge_core::project::HeldCheckpoint {
    use std::time::Duration;

    use focusforge_core::job::JobControl;
    use focusforge_core::params::ParamValues;
    use focusforge_core::pipeline::{
        AlignRequest, FuseOutcome, FuseOutput, FuseProduct, FuseRequest,
    };
    use focusforge_core::{project, registry};

    let hold = dir.join("held");
    std::fs::create_dir_all(&hold).expect("the held directory must be creatable");
    let algorithm = registry::stack_algorithms()
        .into_iter()
        .find(|a| a.id() == algorithm_id)
        .expect("the algorithm id must be registered");
    let request = FuseRequest {
        frames: frames.to_vec(),
        output: FuseOutput::Hold(hold),
        scratch_root: dir.join("scratch"),
        staging_key: "fuse_held".to_string(),
        algorithm,
        explicit: ParamValues::new(),
        align: Some(AlignRequest {
            algorithm: registry::default_align().expect("a default aligner is registered"),
            explicit: ParamValues::new(),
            // The fixture's frames do not converge; a failed frame keeps the identity.
            lax: true,
        }),
        crop,
        equalize: project::equalization_settings(
            &project::params_for(algorithm),
            &ParamValues::new(),
        ),
        defects: None,
        tile_size: None,
        max_host_memory: None,
        backend: None,
        align_backend: None,
        resume: false,
        cache: true,
        poll: Duration::from_millis(50),
        free_space: None,
        raw_precision: Default::default(),
    };
    let outcome = focusforge_core::pipeline::run(&request, observer, JobControl::new(), None)
        .expect("the fusion must complete");
    let FuseOutcome::Completed(report) = outcome else {
        panic!("the fusion was cancelled");
    };
    let FuseProduct::Held(held) = report.product else {
        panic!("a hold request must report a held checkpoint");
    };
    held
}

/// A header of `width` x `height` 16-bit uncompressed samples with one strip at
/// `strip_offsets`, for tests that adjust the fields they exercise.
#[allow(dead_code)]
pub fn test_header(
    width: u32,
    height: u32,
    samples_per_pixel: u32,
    predictor: u16,
    byte_order: focusforge_core::io::ByteOrder,
    strip_offsets: Vec<u64>,
) -> focusforge_core::io::TiffHeader {
    focusforge_core::io::TiffHeader {
        path: PathBuf::from("generated.tif"),
        width,
        height,
        orientation: 1,
        byte_order,
        ifd_offset: 0,
        bits_per_sample: vec![16; samples_per_pixel as usize].into_boxed_slice(),
        samples_per_pixel,
        compression: 1,
        photometric: 1,
        planar_config: 1,
        predictor,
        rows_per_strip: height,
        tile_width: None,
        tile_length: None,
        sample_format: vec![1; samples_per_pixel as usize].into_boxed_slice(),
        image_description: None,
        date_time_original: None,
        file_size: 0,
        strip_offsets,
        strip_byte_counts: vec![width as u64 * height as u64 * samples_per_pixel as u64 * 2],
        tile_offsets: vec![],
        tile_byte_counts: vec![],
        refusal: None,
    }
}

/// The last stage the run announced.
#[derive(Default)]
#[allow(dead_code)]
pub struct LastStage(pub std::sync::Mutex<Option<&'static str>>);

impl focusforge_core::pipeline::StageObserver for LastStage {
    fn stage(&self, stage: focusforge_core::pipeline::RunStage) {
        let name = match stage {
            focusforge_core::pipeline::RunStage::Develop { .. } => "develop",
            _ => "other",
        };
        *self.0.lock().expect("no panic while recording") = Some(name);
    }
}

/// Cancels the run when the develop stage is announced.
#[allow(dead_code)]
pub struct CancelOnDevelop(pub std::sync::Arc<focusforge_core::job::JobControl>);

impl focusforge_core::pipeline::StageObserver for CancelOnDevelop {
    fn stage(&self, stage: focusforge_core::pipeline::RunStage) {
        if matches!(stage, focusforge_core::pipeline::RunStage::Develop { .. }) {
            self.0.cancel();
        }
    }
}
