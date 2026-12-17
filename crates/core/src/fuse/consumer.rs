// SPDX-License-Identifier: GPL-3.0-only

//! [`FusionConsumer`]: the [`TileConsumer`] that drives *any* registered
//! [`StackAlgorithm`] through the tile scheduler and writes both of its
//! outputs -- the composite and the Z-Map. Algorithm-agnostic on purpose:
//! the golden tests, the CLI and every fusion algorithm all need exactly
//! this, and a copy living in a test file would be rewritten twice.

use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

use crate::algorithm::{AlgorithmError, Sharpness, StackAlgorithm, TileOutput};
use crate::display::preview::{PreviewMosaic, heat16};
use crate::fuse::error::algorithm_error;
use crate::io::raw::HighlightClip;
use crate::io::tiff::writer::encode_window;
use crate::io::{TiffSpec, TiffWriter};
use crate::params::ParamValues;
use crate::tile::{Rect, Sample, SampleFormat, TileConsumer, TileJob, TilePlan};
use crate::zmap::{ZMapInfo, ZMapWriter, validate_tile};

/// Drives one [`StackAlgorithm`] over every tile a scheduler hands it, and
/// writes the composite and, optionally, the Z-Map. Both writers are
/// `Mutex`-guarded, the `&self` + interior-mutability shape [`TileConsumer`]
/// requires, since `TiffWriter::write_encoded` takes `&mut self`. A tile is
/// encoded and its Z-Map indices validated before a lock is taken, so a lock
/// covers only the positioned write and the coverage update.
///
/// The algorithm itself still computes both outputs for *every* tile: the
/// algorithm never writes only one -- only the Z-Map *file* is skipped when
/// [`Self::create_as`] is given `None`.
///
/// **Every real run now passes `Some`**, because a stacking run writes a
/// project and a project carries its own Z-Map: the map is the document, so
/// a run that produced no map would produce nothing worth keeping. `None`
/// survives as the shape a caller that genuinely wants the composite alone
/// can still ask for -- the library oracle in `crates/cli/tests/it/stack_cli.rs`
/// is one -- and it costs one 89.6 MB plane per reference-scale run against
/// a 268 MB composite when it is not used.
///
/// The Z-Map's path is explicit and never inside a frames directory
/// (`crate::zmap`'s own module docs): this type takes two separate paths,
/// never one directory to scan.
pub struct FusionConsumer {
    algorithm: &'static dyn StackAlgorithm,
    values: ParamValues,
    composite: Mutex<Option<TiffWriter>>,
    zmap: Mutex<Option<ZMapWriter>>,
    /// The Z-Map's frame count when a Z-Map is written: the bound its indices
    /// are validated against before the Z-Map lock is taken. Set once, when
    /// the outputs open.
    zmap_frames: OnceLock<Option<u32>>,
    /// Encode buffers, one per `write_output` call in flight, reused across
    /// calls.
    buffers: Mutex<Vec<Vec<u8>>>,
    /// The composite's sample format: `consume` fuses with `fuse` for `U16`
    /// and `fuse_f32` for `F32`, and the composite file is a 16-bit or a
    /// 32-bit float TIFF to match.
    format: SampleFormat,
    /// `None` means both outputs are declared at the full frame extent;
    /// `Some(rect)` means both are declared at `rect`'s dimensions, and
    /// every written tile is clipped to `rect` and translated by
    /// `-(rect.x, rect.y)` before it reaches either writer. Set once, when
    /// the outputs open.
    crop: OnceLock<Option<Rect>>,
    /// What a front end subscribed to; set once, before the outputs open.
    preview: OnceLock<Preview>,
    /// Whether the outputs are open, so a write that arrives first can wait.
    gate: Mutex<Gate>,
    opened: Condvar,
}

/// The previews a front end subscribed to.
struct Preview {
    /// Folded each written tile.
    composite: Option<Arc<PreviewMosaic>>,
    /// How the composite preview narrows an `f32` RAW composite to 16 bits;
    /// `None` clamps each sample.
    clip: Option<HighlightClip>,
    /// Folded each written tile with the score that maps to the hottest
    /// value.
    heat: Option<(Arc<PreviewMosaic>, f64)>,
}

#[derive(Default)]
struct Gate {
    phase: Phase,
    /// Writes parked until the outputs open.
    #[cfg(test)]
    parked: usize,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Phase {
    #[default]
    Pending,
    Open,
    Aborted,
}

/// The frame extent and count [`FusionConsumer::create_as`] needs to size both
/// output files -- bundled so `create_as` stays under clippy's argument-count
/// lint rather than growing a ninth positional parameter.
///
/// `crop: None` and `description: None` produce both outputs at the full
/// frame extent with `TiffWriter`'s own default description. Not `Copy`,
/// since `description` is an owned `Option<String>`.
#[derive(Debug, Clone)]
pub struct FusionGeometry {
    pub width: u32,
    pub height: u32,
    pub samples_per_pixel: u32,
    pub frame_count: u32,
    pub crop: Option<Rect>,
    pub description: Option<String>,
}

impl FusionGeometry {
    /// The rect both output files are declared at: the crop when there is
    /// one, otherwise the whole frame -- the one computation `create_as`,
    /// `reopen_as` and `resume_as` each need before doing anything else.
    fn out_rect(&self) -> Rect {
        self.crop
            .unwrap_or(Rect::new(0, 0, self.width, self.height))
    }
}

impl FusionConsumer {
    /// [`Self::create_as`] with a `u16` composite.
    #[cfg(feature = "test-algorithms")]
    pub fn create(
        algorithm: &'static dyn StackAlgorithm,
        values: ParamValues,
        composite_path: &Path,
        zmap_path: Option<&Path>,
        geometry: FusionGeometry,
    ) -> Result<Self, AlgorithmError> {
        Self::create_as(
            algorithm,
            values,
            composite_path,
            zmap_path,
            geometry,
            SampleFormat::U16,
        )
    }

    /// Creates the composite file, and the Z-Map file when `zmap_path` is
    /// `Some`, writing their headers now. `F32` writes a float TIFF from
    /// [`StackAlgorithm::fuse_f32`], nothing clamped. `values` must be fully
    /// resolved (`crate::params::resolve`, then `resolved_values`).
    pub fn create_as(
        algorithm: &'static dyn StackAlgorithm,
        values: ParamValues,
        composite_path: &Path,
        zmap_path: Option<&Path>,
        geometry: FusionGeometry,
        format: SampleFormat,
    ) -> Result<Self, AlgorithmError> {
        let consumer = Self::pending(algorithm, values, format);
        consumer.open_outputs(composite_path, zmap_path, geometry)?;
        Ok(consumer)
    }

    /// A consumer whose output files do not exist yet: a write waits in
    /// [`Self::write_output`] until [`Self::open_outputs`] ran, and fails with
    /// [`AlgorithmError::Cancelled`] once [`TileConsumer::abort`] ran.
    pub fn pending(
        algorithm: &'static dyn StackAlgorithm,
        values: ParamValues,
        format: SampleFormat,
    ) -> Self {
        FusionConsumer {
            algorithm,
            values,
            composite: Mutex::new(None),
            zmap: Mutex::new(None),
            zmap_frames: OnceLock::new(),
            buffers: Mutex::new(Vec::new()),
            format,
            crop: OnceLock::new(),
            preview: OnceLock::new(),
            gate: Mutex::new(Gate::default()),
            opened: Condvar::new(),
        }
    }

    /// [`Self::create_as`] on a [`Self::pending`] consumer: creates the files
    /// at `geometry`'s output extent and releases the writes waiting for
    /// them. Opens once; a consumer already aborted refuses with
    /// [`AlgorithmError::Cancelled`] before it creates anything.
    pub fn open_outputs(
        &self,
        composite_path: &Path,
        zmap_path: Option<&Path>,
        geometry: FusionGeometry,
    ) -> Result<(), AlgorithmError> {
        if self.gate.lock().unwrap().phase == Phase::Aborted {
            return Err(AlgorithmError::Cancelled);
        }
        let out_rect = geometry.out_rect();
        let FusionGeometry {
            samples_per_pixel,
            frame_count,
            crop,
            description,
            ..
        } = geometry;
        let spec = TiffSpec {
            width: out_rect.width,
            height: out_rect.height,
            samples_per_pixel,
            description,
        };
        let composite = TiffWriter::create_as(composite_path, spec, self.format)?;
        let zmap = match zmap_path {
            Some(zmap_path) => {
                let zmap_info = ZMapInfo::new(out_rect.width, out_rect.height, frame_count)
                    .map_err(algorithm_error(self.algorithm.id()))?;
                let writer = ZMapWriter::create(zmap_path, zmap_info)
                    .map_err(algorithm_error(self.algorithm.id()))?;
                Some(writer)
            }
            None => None,
        };
        self.install(composite, zmap, frame_count, crop)
    }

    /// Hands the opened writers over and releases the waiting writes.
    fn install(
        &self,
        composite: TiffWriter,
        zmap: Option<ZMapWriter>,
        frame_count: u32,
        crop: Option<Rect>,
    ) -> Result<(), AlgorithmError> {
        let mut gate = self.gate.lock().unwrap();
        if gate.phase == Phase::Aborted {
            return Err(AlgorithmError::Cancelled);
        }
        assert!(gate.phase == Phase::Pending, "the outputs open once");
        self.zmap_frames
            .set(zmap.is_some().then_some(frame_count))
            .expect("set once, under the gate");
        self.crop.set(crop).expect("set once, under the gate");
        *self.composite.lock().unwrap() = Some(composite);
        *self.zmap.lock().unwrap() = zmap;
        gate.phase = Phase::Open;
        self.opened.notify_all();
        Ok(())
    }

    /// Reopens both output files a previous, interrupted [`Self::create_as`]
    /// run already wrote to in `format` -- never truncates, mirrors
    /// `create_as` in every argument except `covered`, whose rects reseed both
    /// writers' in-memory coverage trackers so a later `finish()` accepts the
    /// file once the remaining tiles are written.
    ///
    /// `covered` must be exactly the **output-file-coordinate** rects
    /// `written_rect` produced for every unit a resume is keeping as
    /// already complete -- the same rects [`Self::consume`] itself writes
    /// at, via that one shared function, so a resumed run cannot end up
    /// with a stripe of zeros at a crop edge that a fresh run would not
    /// have had.
    pub fn reopen_as(
        algorithm: &'static dyn StackAlgorithm,
        values: ParamValues,
        composite_path: &Path,
        zmap_path: Option<&Path>,
        geometry: FusionGeometry,
        covered: &[Rect],
        format: SampleFormat,
    ) -> Result<Self, AlgorithmError> {
        let out_rect = geometry.out_rect();
        let FusionGeometry {
            samples_per_pixel,
            frame_count,
            crop,
            description,
            ..
        } = geometry;
        let spec = TiffSpec {
            width: out_rect.width,
            height: out_rect.height,
            samples_per_pixel,
            description,
        };
        let mut composite = TiffWriter::reopen_as(composite_path, spec, format)?;
        for &rect in covered {
            composite.seed_coverage(rect);
        }
        let zmap = match zmap_path {
            Some(zmap_path) => {
                let zmap_info = ZMapInfo::new(out_rect.width, out_rect.height, frame_count)
                    .map_err(algorithm_error(algorithm.id()))?;
                let mut writer = ZMapWriter::reopen(zmap_path, zmap_info)
                    .map_err(algorithm_error(algorithm.id()))?;
                for &rect in covered {
                    writer.seed_coverage(rect);
                }
                Some(writer)
            }
            None => None,
        };
        let consumer = Self::pending(algorithm, values, format);
        consumer.install(composite, zmap, frame_count, crop)?;
        Ok(consumer)
    }

    /// [`Self::resume_as`] for a `u16` composite.
    #[cfg(feature = "test-algorithms")]
    pub fn resume(
        plan: &TilePlan,
        completed: &[usize],
        algorithm: &'static dyn StackAlgorithm,
        values: ParamValues,
        composite_path: &Path,
        zmap_path: Option<&Path>,
        geometry: FusionGeometry,
    ) -> Result<(Self, Vec<usize>), AlgorithmError> {
        Self::resume_as(
            plan,
            completed,
            algorithm,
            values,
            composite_path,
            zmap_path,
            geometry,
            SampleFormat::U16,
        )
    }

    /// Reopens both output files of a composite [`Self::create_as`] made in
    /// `format`. A unit in `completed` (a ledger's recorded indices) is kept
    /// only when the composite file holds its rows; any other is recomputed.
    ///
    /// Returns the consumer and the surviving indices, which
    /// [`crate::job::Job::with_control`] must be built from, never `completed`.
    #[allow(clippy::too_many_arguments)]
    pub fn resume_as(
        plan: &TilePlan,
        completed: &[usize],
        algorithm: &'static dyn StackAlgorithm,
        values: ParamValues,
        composite_path: &Path,
        zmap_path: Option<&Path>,
        geometry: FusionGeometry,
        format: SampleFormat,
    ) -> Result<(Self, Vec<usize>), AlgorithmError> {
        let crop = geometry.crop;
        let out_rect = geometry.out_rect();
        let probe = TiffWriter::reopen_as(
            composite_path,
            TiffSpec {
                width: out_rect.width,
                height: out_rect.height,
                samples_per_pixel: geometry.samples_per_pixel,
                description: geometry.description.clone(),
            },
            format,
        )?;

        let mut surviving_indices = Vec::new();
        let mut surviving_rects = Vec::new();
        for &index in completed {
            let Some(tile) = plan.tiles().get(index) else {
                // An index outside this plan's geometry -- never trusted.
                // `ResumeStore::find` already refuses a changed tile
                // geometry before a caller ever reaches this method; this
                // is a defensive backstop, not a path a correct caller hits.
                continue;
            };
            match written_rect(tile.interior(), crop) {
                Some(rect) => {
                    if probe.holds_rows(rect) {
                        surviving_indices.push(index);
                        surviving_rects.push(rect);
                    }
                }
                None => {
                    // The tile wrote nothing at all (wholly outside the
                    // crop): trivially complete, nothing to seed.
                    surviving_indices.push(index);
                }
            }
        }
        drop(probe);

        let consumer = Self::reopen_as(
            algorithm,
            values,
            composite_path,
            zmap_path,
            geometry,
            &surviving_rects,
            format,
        )?;
        Ok((consumer, surviving_indices))
    }

    /// Folds every tile this consumer writes into `composite`, and its
    /// sharpness into `heat` (with the score that maps to the hottest value);
    /// `None` keeps the consumer free of that preview work. `clip` narrows an
    /// `f32` RAW composite for the preview as the export does.
    pub fn with_preview(
        self,
        composite: Option<Arc<PreviewMosaic>>,
        clip: Option<HighlightClip>,
        heat: Option<(Arc<PreviewMosaic>, f64)>,
    ) -> Self {
        self.set_preview(composite, clip, heat);
        self
    }

    /// [`Self::with_preview`] on a shared consumer; takes effect only when it
    /// runs before the outputs open, and only the first call counts.
    pub fn set_preview(
        &self,
        composite: Option<Arc<PreviewMosaic>>,
        clip: Option<HighlightClip>,
        heat: Option<(Arc<PreviewMosaic>, f64)>,
    ) {
        let _ = self.preview.set(Preview {
            composite,
            clip,
            heat,
        });
    }

    /// Waits until the outputs are open and returns the crop they were opened
    /// with; [`AlgorithmError::Cancelled`] if the consumer is aborted.
    fn await_open(&self) -> Result<Option<Rect>, AlgorithmError> {
        let mut gate = self.gate.lock().unwrap();
        if gate.phase == Phase::Pending {
            #[cfg(test)]
            {
                gate.parked += 1;
            }
            while gate.phase == Phase::Pending {
                gate = self.opened.wait(gate).unwrap();
            }
            #[cfg(test)]
            {
                gate.parked -= 1;
            }
        }
        match gate.phase {
            Phase::Open => Ok(*self.crop.get().expect("set before the gate opens")),
            _ => Err(AlgorithmError::Cancelled),
        }
    }

    /// The write tail: clips `output` against this consumer's crop (if any)
    /// and writes both the composite and, when one was created, the Z-Map.
    /// Extracted so a consumer that supplies its own pixels (never calling
    /// `self.algorithm.fuse` itself) can still reuse this exact tail --
    /// touches only [`TileJob::interior`]/[`TileJob::read_rect`], never
    /// [`TileJob::ctx`], which is what makes that reuse possible.
    pub fn write_output<S: Sample>(
        &self,
        job: &TileJob<'_>,
        output: &TileOutput<S>,
    ) -> Result<(), AlgorithmError> {
        let crop = self.await_open()?;
        let interior = job.interior();

        // Clip this job's interior against the crop, in absolute frame
        // coordinates: a tile wholly outside the crop writes nothing (both
        // outputs were declared at the crop's dimensions in `create`, so
        // there is nowhere for it to go), and a tile straddling the crop's
        // edge writes only its inside part.
        let target = match crop {
            Some(crop) => match interior.intersect(crop) {
                Some(clipped) => clipped,
                None => return Ok(()),
            },
            None => interior,
        };

        let mut buffer = self.buffers.lock().unwrap().pop().unwrap_or_default();
        let written = self.write_planes(job, output, target, crop, &mut buffer);
        self.buffers.lock().unwrap().push(buffer);
        written
    }

    /// The composite's sample format.
    pub fn format(&self) -> SampleFormat {
        self.format
    }

    /// Encodes `target`'s window of the composite and the Z-Map into `buffer`
    /// and writes each plane under its own lock.
    fn write_planes<S: Sample>(
        &self,
        job: &TileJob<'_>,
        output: &TileOutput<S>,
        target: Rect,
        crop: Option<Rect>,
        buffer: &mut Vec<u8>,
    ) -> Result<(), AlgorithmError> {
        let id = self.algorithm.id();
        let spp = output.tile.samples_per_pixel;

        // The same arithmetic `reopen`'s coverage-seeding uses, via the one
        // shared `written_rect` function -- never a second, independently
        // written `translate_for_crop` call here.
        let target_written = written_rect(job.interior(), crop)
            .expect("interior already clipped to the crop above, target is non-empty");

        encode_window(
            &output.tile.samples,
            output.tile.rect,
            spp as usize,
            target,
            buffer,
        )
        .map_err(algorithm_error(id))?;
        self.composite
            .lock()
            .unwrap()
            .as_mut()
            .expect("composite writer present")
            .write_encoded(target_written, S::FORMAT, buffer)?;

        let preview = self.preview.get();
        if let Some(mosaic) = preview.and_then(|p| p.composite.as_ref()) {
            // The preview narrows as the export does.
            let start = Instant::now();
            let mut cropped =
                vec![S::default(); target.width as usize * target.height as usize * spp as usize];
            output
                .tile
                .crop_into(target, &mut cropped)
                .map_err(algorithm_error(id))?;
            let shown: Vec<u16> = match preview.and_then(|p| p.clip.as_ref()) {
                Some(clip) => {
                    let wide: Vec<f32> = cropped.iter().map(|s| s.widen()).collect();
                    let mut shown = vec![0u16; wide.len()];
                    clip.narrow_band(&wide, &mut shown);
                    shown
                }
                None => cropped
                    .iter()
                    .map(|sample| u16::narrow(sample.widen()))
                    .collect(),
            };
            mosaic.charge(start.elapsed());
            mosaic.fold(target_written, &shown);
        }
        if let Some((mosaic, max_score)) = preview.and_then(|p| p.heat.as_ref())
            && let Some(sharpness) = &output.sharpness
        {
            let start = Instant::now();
            let heat = heat_window(sharpness, job.read_rect(), target, *max_score);
            mosaic.charge(start.elapsed());
            mosaic.fold(target_written, &heat);
        }

        if let Some(frame_count) = self.zmap_frames.get().copied().flatten() {
            let read = job.read_rect();
            encode_window(&output.zmap, read, 1, target, buffer).map_err(algorithm_error(id))?;
            for y in target.y..target.y + target.height {
                let row = ((y - read.y) * read.width + (target.x - read.x)) as usize;
                validate_tile(&output.zmap[row..row + target.width as usize], frame_count)
                    .map_err(algorithm_error(id))?;
            }
            if let Some(zmap_writer) = self.zmap.lock().unwrap().as_mut() {
                zmap_writer
                    .write_encoded(target_written, buffer)
                    .map_err(algorithm_error(id))?;
            }
        }

        Ok(())
    }

    /// Finishes the composite writer, and the Z-Map writer when one was
    /// created -- both already refuse an incompletely covered frame. The
    /// planes are staged intermediates that this process reads back from the
    /// page cache and then deletes or holds for the session, so they are
    /// flushed but not synced to disk.
    pub fn finish(self) -> Result<(), AlgorithmError> {
        let composite = self
            .composite
            .lock()
            .unwrap()
            .take()
            .expect("composite writer present");
        composite.finish_unsynced()?;
        if let Some(zmap) = self.zmap.lock().unwrap().take() {
            zmap.finish_unsynced()
                .map_err(algorithm_error(self.algorithm.id()))?;
        }
        Ok(())
    }
}

/// The heat of the per-pixel window `interior` (in absolute frame
/// coordinates) of a read-rect-sized sharpness plane.
fn heat_window(sharpness: &Sharpness, read_rect: Rect, interior: Rect, max_score: f64) -> Vec<u16> {
    let x_off = (interior.x - read_rect.x) as usize;
    let y_off = (interior.y - read_rect.y) as usize;
    let stride = read_rect.width as usize;
    let mut heat = Vec::with_capacity(interior.width as usize * interior.height as usize);
    for row in 0..interior.height as usize {
        let start = (y_off + row) * stride + x_off;
        heat.extend(
            (start..start + interior.width as usize)
                .map(|pixel| heat16(sharpness.score(pixel), max_score)),
        );
    }
    heat
}

/// `rect`, translated by `-(crop.x, crop.y)` when `crop` is `Some` --
/// absolute frame coordinates in, output-file coordinates out. `rect` must
/// already lie inside `crop` (guaranteed by [`Rect::intersect`]), so the
/// subtraction never underflows.
fn translate_for_crop(rect: Rect, crop: Option<Rect>) -> Rect {
    match crop {
        Some(crop) => Rect::new(rect.x - crop.x, rect.y - crop.y, rect.width, rect.height),
        None => rect,
    }
}

/// The rectangle one tile's `interior` is actually written at in the output
/// files, given an optional crop -- [`Rect::intersect`] then
/// [`translate_for_crop`], factored out of [`FusionConsumer::consume`] so a
/// resume's [`FusionConsumer::reopen_as`] seeds coverage with **exactly** the
/// same arithmetic `consume` used to write it in the first place. `None`
/// when `interior` lies wholly outside `crop` -- that tile wrote nothing,
/// so there is nothing to seed.
pub(crate) fn written_rect(interior: Rect, crop: Option<Rect>) -> Option<Rect> {
    let target = match crop {
        Some(crop) => interior.intersect(crop)?,
        None => interior,
    };
    Some(translate_for_crop(target, crop))
}

impl TileConsumer for FusionConsumer {
    fn consume(&self, job: &TileJob<'_>) -> Result<(), AlgorithmError> {
        match self.format {
            SampleFormat::U16 => {
                let output = self.algorithm.fuse(job.ctx(), &self.values)?;
                self.write_output(job, &output)
            }
            SampleFormat::F32 => {
                let output = self.algorithm.fuse_f32(job.ctx(), &self.values)?;
                self.write_output(job, &output)
            }
        }
    }

    /// Takes both writers out of their mutexes and drops them, and fails every
    /// later or waiting write with [`AlgorithmError::Cancelled`]: called only
    /// after a genuine error, never on pause or cancel, so no half-covered
    /// file stays open and a later `finish()` cannot be attempted against
    /// it. Removing the `.partial` files themselves stays with the caller
    /// -- a job neither creates nor deletes output files.
    fn abort(&self) {
        {
            let mut gate = self.gate.lock().unwrap();
            gate.phase = Phase::Aborted;
            self.opened.notify_all();
        }
        self.composite.lock().unwrap().take();
        self.zmap.lock().unwrap().take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_rect_matches_intersect_then_translate_with_no_crop() {
        let interior = Rect::new(10, 20, 5, 6);
        assert_eq!(written_rect(interior, None), Some(interior));
    }

    #[test]
    fn written_rect_clips_and_translates_against_a_crop() {
        let interior = Rect::new(0, 0, 10, 10);
        let crop = Rect::new(5, 5, 10, 10);
        // Overlap in absolute coordinates is [5,10) -- a 5x5 rect --
        // translated by -(5,5) to output-file coordinates.
        assert_eq!(
            written_rect(interior, Some(crop)),
            Some(Rect::new(0, 0, 5, 5))
        );
    }

    #[test]
    fn written_rect_is_none_when_wholly_outside_the_crop() {
        let interior = Rect::new(0, 0, 4, 4);
        let crop = Rect::new(100, 100, 10, 10);
        assert_eq!(written_rect(interior, Some(crop)), None);
    }

    use crate::tile::{PlannedTile, TilePlan};
    use std::time::Duration;

    const FRAME: u32 = 16;

    fn pending_consumer() -> FusionConsumer {
        let algorithm = crate::registry::find_stack("depth-map").unwrap();
        FusionConsumer::pending(algorithm, ParamValues::new(), SampleFormat::U16)
    }

    /// A 16 px frame in four 8 px tiles: tile 0 is the top-left quadrant,
    /// tile 3 the bottom-right one.
    fn quadrants() -> TilePlan {
        TilePlan::new(FRAME, FRAME, 8, 0u32).unwrap()
    }

    fn output_for(tile: &PlannedTile) -> TileOutput<u16> {
        let read = tile.read();
        let pixels = read.width as usize * read.height as usize;
        TileOutput {
            tile: crate::tile::Tile {
                rect: read,
                samples_per_pixel: 1,
                samples: vec![7; pixels],
            },
            zmap: vec![0; pixels],
            sharpness: None,
        }
    }

    fn write(consumer: &FusionConsumer, tile: &PlannedTile) -> Result<(), AlgorithmError> {
        let job = TileJob::without_frame_tiles(tile, Path::new("."));
        consumer.write_output(&job, &output_for(tile))
    }

    /// Runs one `write_output` per tile on its own thread, waits until every
    /// one is parked in `write_output`, then runs `release` and returns the
    /// writes' results.
    fn parked_writes(
        consumer: &FusionConsumer,
        plan: &TilePlan,
        tiles: &[usize],
        release: impl FnOnce(),
    ) -> Vec<Result<(), AlgorithmError>> {
        std::thread::scope(|scope| {
            let handles: Vec<_> = tiles
                .iter()
                .map(|&index| scope.spawn(move || write(consumer, &plan.tiles()[index])))
                .collect();
            let deadline = Instant::now() + Duration::from_secs(10);
            while consumer.gate.lock().unwrap().parked < tiles.len() {
                assert!(
                    handles.iter().all(|handle| !handle.is_finished()),
                    "a write returned before the outputs opened"
                );
                assert!(Instant::now() < deadline, "the writes never parked");
                std::thread::yield_now();
            }
            release();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        })
    }

    #[test]
    fn a_write_parked_before_open_lands_at_the_cropped_extent() {
        let dir = tempfile::tempdir().unwrap();
        let plan = quadrants();
        let consumer = pending_consumer();
        // The crop is the bottom-right quadrant: tile 3 lands in it whole,
        // tile 0 lies wholly outside and writes nothing.
        let geometry = FusionGeometry {
            width: FRAME,
            height: FRAME,
            samples_per_pixel: 1,
            frame_count: 2,
            crop: Some(Rect::new(8, 8, 8, 8)),
            description: None,
        };
        let results = parked_writes(&consumer, &plan, &[3, 0], || {
            consumer
                .open_outputs(
                    &dir.path().join("composite.tif"),
                    Some(&dir.path().join("zmap.bin")),
                    geometry,
                )
                .unwrap();
        });
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        // The file is declared at the crop's 8 px extent, so `finish` only
        // accepts it once tile 3 covered all of it.
        consumer.finish().unwrap();
    }

    #[test]
    fn a_write_parked_before_open_is_released_by_abort() {
        let plan = quadrants();
        let consumer = pending_consumer();
        let results = parked_writes(&consumer, &plan, &[0, 3], || consumer.abort());
        for result in results {
            assert!(
                matches!(result, Err(AlgorithmError::Cancelled)),
                "{result:?}"
            );
        }
        // A write that arrives after the abort is refused the same way.
        assert!(matches!(
            write(&consumer, &plan.tiles()[0]),
            Err(AlgorithmError::Cancelled)
        ));
    }
}
