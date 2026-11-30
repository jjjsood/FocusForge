// SPDX-License-Identifier: GPL-3.0-or-later

//! `sharpness-map`: the focus score of every frame of a directory, and of a
//! composite, on one scale for the whole stack, written as `f32` TIFFs by
//! [`focusforge_core::sharpness_map`].

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;

use focusforge_core::io::{FrameReader, TiffSpec, TiffWriter, open_frame_set};
use focusforge_core::job::JobControl;
use focusforge_core::project::container::PartialFile;
use focusforge_core::sharp_areas::SharpAreasError;
use focusforge_core::sharpness_map::{
    SHARPNESS_PERCENTILE, maps_score_on_cpu, sharpness_maps_on_workers, sharpness_value,
    stack_sharpness_scale_with_backend, stack_sharpness_scale_with_scores_on_workers,
};
use focusforge_core::tile::plan::DEFAULT_TILE_SIZE;
use focusforge_core::tile::{HostBudget, Rect, TileControl};

use crate::sharp_areas::Priority;

/// A source image and the map written for it.
struct Mapped {
    file: String,
    map: PathBuf,
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// A map write that failed, in the message the command prints.
struct MapFailed(String);

impl From<SharpAreasError> for MapFailed {
    fn from(err: SharpAreasError) -> Self {
        Self(err.to_string())
    }
}

/// A map's writer behind its own lock, so tiles of different maps are
/// written in parallel.
type MapWriter = Mutex<TiffWriter<File>>;

/// One `f32` map writer per path in `final_paths`, each on the partial file
/// that is renamed onto its path once the map is complete.
fn create_writers(
    (width, height): (u32, u32),
    final_paths: &[PathBuf],
) -> Result<(Vec<PartialFile>, Vec<MapWriter>), String> {
    let mut partials = Vec::with_capacity(final_paths.len());
    let mut writers = Vec::with_capacity(final_paths.len());
    for final_path in final_paths {
        let partial = PartialFile::new(final_path);
        writers.push(Mutex::new(
            TiffWriter::create_f32(
                partial.path(),
                TiffSpec {
                    width,
                    height,
                    samples_per_pixel: 1,
                    description: None,
                },
            )
            .map_err(|err| err.to_string())?,
        ));
        partials.push(partial);
    }
    Ok((partials, writers))
}

/// Writes `tile` into `writer` under its lock.
fn write_tile(writer: &MapWriter, tile: Rect, values: &[f32]) -> Result<(), MapFailed> {
    writer
        .lock()
        .expect("no thread panics while it writes a map tile")
        .write_tile_f32(tile, values)
        .map_err(|err| MapFailed(err.to_string()))
}

/// Runs `op` on every writer, the writers spread over up to one thread per
/// core, and returns the first error; the writers not yet taken are dropped
/// unfinished after it.
fn for_each_writer(
    writers: Vec<MapWriter>,
    op: impl Fn(TiffWriter<File>) -> Result<(), String> + Sync,
) -> Result<(), String> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let count = writers.len();
    let queue = Mutex::new(writers.into_iter());
    let first_error = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..threads.min(count) {
            scope.spawn(|| {
                loop {
                    if first_error
                        .lock()
                        .expect("no writer thread panics")
                        .is_some()
                    {
                        return;
                    }
                    let Some(writer) = queue.lock().expect("no writer thread panics").next() else {
                        return;
                    };
                    let writer = writer
                        .into_inner()
                        .expect("no thread panics while it writes a map tile");
                    if let Err(message) = op(writer) {
                        first_error
                            .lock()
                            .expect("no writer thread panics")
                            .get_or_insert(message);
                        return;
                    }
                }
            });
        }
    });
    match first_error.into_inner().expect("no writer thread panics") {
        Some(message) => Err(message),
        None => Ok(()),
    }
}

/// Writes the maps of the first `frames` frames of `reader` into `writers`,
/// one per frame, in one pass over the tiles, and finishes them.
fn write_maps(
    reader: &dyn FrameReader,
    frames: usize,
    scale: f32,
    writers: Vec<MapWriter>,
    control: &dyn TileControl,
) -> Result<(), String> {
    sharpness_maps_on_workers(
        reader,
        frames,
        reader.dimensions(),
        reader.frame(0).samples_per_pixel,
        scale,
        DEFAULT_TILE_SIZE,
        control,
        crate::sharpness_backend(),
        |frame, interior, map: &[f32]| write_tile(&writers[frame], interior, map),
    )
    .map_err(|MapFailed(message)| message)?;
    for_each_writer(writers, |writer| {
        writer.finish().map_err(|err| err.to_string())
    })
}

/// The stack's scale, with every frame's raw scores written into `writers`.
fn scale_with_scores(
    reader: &dyn FrameReader,
    writers: &[MapWriter],
    control: &dyn TileControl,
) -> Result<f32, String> {
    stack_sharpness_scale_with_scores_on_workers(
        reader,
        writers.len(),
        reader.dimensions(),
        reader.frame(0).samples_per_pixel,
        DEFAULT_TILE_SIZE,
        control,
        |frame, interior, scores: &[f32]| write_tile(&writers[frame], interior, scores),
    )
    .map_err(|MapFailed(message)| message)
}

/// Turns the raw scores `writers` hold into maps on `scale` and finishes them.
fn rescale_and_finish(writers: Vec<MapWriter>, scale: f32) -> Result<(), String> {
    for_each_writer(writers, |mut writer| {
        writer
            .map_f32_in_place(|score| sharpness_value(score, scale))
            .map_err(|err| err.to_string())?;
        writer.finish().map_err(|err| err.to_string())
    })
}

/// The scale and the maps of one run; nothing is on disk unless this is `Ok`.
fn build(
    dir: &Path,
    out: &Path,
    composite: Option<&Path>,
    priority: Priority,
) -> Result<(f32, Vec<Mapped>, Option<Mapped>), String> {
    let paths = crate::info_frame_paths(dir).map_err(|err| err.to_string())?;
    let budget = || HostBudget::host_derived(&focusforge_core::host::snapshot());
    let frames = open_frame_set(&paths, budget()).map_err(|err| err.to_string())?;
    let reader = frames.reader.as_ref();
    let extent = reader.dimensions();
    let spp = reader.frame(0).samples_per_pixel;

    let composite = match composite {
        None => None,
        Some(path) => {
            let set =
                open_frame_set(&[path.to_path_buf()], budget()).map_err(|err| err.to_string())?;
            let (size, found) = (
                set.reader.dimensions(),
                set.reader.frame(0).samples_per_pixel,
            );
            if size != extent || found != spp {
                return Err(format!(
                    "composite {} is {}x{} with {found} samples per pixel, the frames are {}x{} with {spp}",
                    path.display(),
                    size.0,
                    size.1,
                    extent.0,
                    extent.1,
                ));
            }
            Some((path, set))
        }
    };
    std::fs::create_dir_all(out)
        .map_err(|err| format!("cannot create output directory {}: {err}", out.display()))?;

    let control = JobControl::new();
    if priority == Priority::Low {
        control.set_admission_cap(Some(1));
    }
    let frame_maps: Vec<Mapped> = paths
        .iter()
        .map(|path| {
            let stem = path
                .file_stem()
                .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
            Mapped {
                file: file_name(path),
                map: out.join(format!("{stem}-sharpness.tif")),
            }
        })
        .collect();
    let map_paths: Vec<PathBuf> = frame_maps.iter().map(|mapped| mapped.map.clone()).collect();
    let (scale, mut partials) =
        if maps_score_on_cpu(crate::sharpness_backend(), reader.len(), extent) {
            // One pass scores each frame-tile once: the raw scores go into the
            // map files and are divided by the scale once it is known.
            let (partials, writers) = create_writers(extent, &map_paths)?;
            let scale = scale_with_scores(reader, &writers, &*control)?;
            rescale_and_finish(writers, scale)?;
            (scale, partials)
        } else {
            let scale = stack_sharpness_scale_with_backend(
                reader,
                reader.len(),
                extent,
                spp,
                DEFAULT_TILE_SIZE,
                &*control,
                crate::sharpness_backend(),
            )
            .map_err(|err| err.to_string())?
            .value;
            let (partials, writers) = create_writers(extent, &map_paths)?;
            write_maps(reader, reader.len(), scale, writers, &*control)?;
            (scale, partials)
        };
    let composite_map = match &composite {
        None => None,
        Some((path, set)) => {
            let map = out.join("composite-sharpness.tif");
            let (composite_partials, writers) = create_writers(extent, std::slice::from_ref(&map))?;
            partials.extend(composite_partials);
            write_maps(set.reader.as_ref(), 1, scale, writers, &*control)?;
            Some(Mapped {
                file: file_name(path),
                map,
            })
        }
    };

    let mut committed = Vec::new();
    for (partial, map) in partials
        .into_iter()
        .zip(frame_maps.iter().chain(&composite_map))
    {
        if let Err(err) = partial.commit() {
            for done in committed {
                let _ = std::fs::remove_file(done);
            }
            return Err(format!("cannot write {}: {err}", map.map.display()));
        }
        committed.push(&map.map);
    }
    Ok((scale, frame_maps, composite_map))
}

pub(crate) fn run(
    dir: &Path,
    out: &Path,
    composite: Option<&Path>,
    json: bool,
    priority: Priority,
) -> ExitCode {
    let (scale, frames, composite) = match build(dir, out, composite, priority) {
        Ok(built) => built,
        Err(message) => return crate::fail(message),
    };
    if json {
        let document = serde_json::json!({
            "percentile": SHARPNESS_PERCENTILE,
            "scale": f64::from(scale),
            "frames": frames
                .iter()
                .enumerate()
                .map(|(index, mapped)| serde_json::json!({
                    "index": index,
                    "file": mapped.file,
                    "map": mapped.map,
                }))
                .collect::<Vec<_>>(),
            "composite": composite.as_ref().map(|mapped| serde_json::json!({
                "file": mapped.file,
                "map": mapped.map,
            })),
        });
        match serde_json::to_string_pretty(&document) {
            Ok(text) => println!("{text}"),
            Err(err) => return crate::fail(format!("failed to serialize JSON: {err}")),
        }
    } else {
        println!("scale  {scale}");
        for (index, mapped) in frames.iter().enumerate() {
            println!("{index}  {}  {}", mapped.file, mapped.map.display());
        }
        if let Some(mapped) = &composite {
            println!("composite  {}  {}", mapped.file, mapped.map.display());
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use focusforge_core::io::FrameSet;

    use super::*;

    fn fixture_frames() -> FrameSet {
        let frames = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames");
        let paths = crate::info_frame_paths(&frames).unwrap();
        let budget = HostBudget::host_derived(&focusforge_core::host::snapshot());
        open_frame_set(&paths, budget).unwrap()
    }

    fn map_paths(dir: &Path, frames: usize) -> Vec<PathBuf> {
        (0..frames)
            .map(|index| dir.join(format!("{index}-sharpness.tif")))
            .collect()
    }

    #[test]
    fn sharpness_map_leaves_no_map_when_a_parallel_write_fails() {
        let set = fixture_frames();
        let reader = set.reader.as_ref();
        let (width, height) = reader.dimensions();
        for pass in ["scale pass", "map pass"] {
            let dir = tempfile::tempdir().unwrap();
            let finals = map_paths(dir.path(), reader.len());
            // One row short: the bottom tiles' writes fall outside the map.
            let (partials, writers) = create_writers((width, height - 1), &finals).unwrap();
            let control = JobControl::new();
            let result = if pass == "scale pass" {
                scale_with_scores(reader, &writers, &*control).map(|_| ())
            } else {
                write_maps(reader, reader.len(), 1.0, writers, &*control)
            };
            assert!(result.is_err(), "{pass}");
            drop(partials);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "{pass}");
        }
    }

    #[test]
    fn sharpness_map_leaves_no_map_when_the_rescale_fails() {
        let set = fixture_frames();
        let reader = set.reader.as_ref();
        let dir = tempfile::tempdir().unwrap();
        let finals = map_paths(dir.path(), reader.len());
        let (partials, writers) = create_writers(reader.dimensions(), &finals).unwrap();
        let scale = scale_with_scores(reader, &writers, &*JobControl::new()).unwrap();
        assert!(scale > 0.0);

        std::fs::OpenOptions::new()
            .write(true)
            .open(partials[3].path())
            .unwrap()
            .set_len(1000)
            .unwrap();
        assert!(rescale_and_finish(writers, scale).is_err());
        drop(partials);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
