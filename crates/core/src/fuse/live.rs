// SPDX-License-Identifier: GPL-3.0-or-later

//! [`LiveDepthMap`]: `depth-map` fused one frame at a time. Frames are read
//! tile by tile and folded in with the batch algorithm's own per-frame step,
//! so after frames `0..n` the result equals the unaligned batch fusion of
//! those `n`. Each fold also yields the mean unsmoothed score per 64x64-px
//! cell, independent of tile size and smoothing radius. [`LiveFold`] feeds it
//! one opened frame at a time, aligned to the first when asked to.

use std::any::Any;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::algorithm::{
    AlgorithmError, AlignAlgorithm, AlignContext, AlignStatus, StackAlgorithm, TileReader,
};
use crate::align::{Transform, WarpingReader};
use crate::fuse::depth_map::{DepthMap, FoldScratch, FoldState, fold_frame};
use crate::fuse::error::algorithm_error;
use crate::gpu::AlignBackend;
use crate::io::{FrameReader, TiffSpec, TiffWriter};
use crate::params::{ParamValue, ParamValues, StackContext};
use crate::registry;
use crate::tile::plan::TilePlan;
use crate::tile::{Rect, SampleFormat, Tile};
use crate::timing::measurement_scope;
use crate::zmap::{self, MAX_FRAMES, NO_SOURCE, ZMapInfo, ZMapWriter};

/// Side of a focus-measure cell, in pixels.
const CELL_SIZE: u32 = 64;

fn failed(detail: impl Into<String>) -> AlgorithmError {
    AlgorithmError::Failed {
        algorithm: "depth-map".to_string(),
        detail: detail.into(),
    }
}

struct TileState {
    interior: Rect,
    composite: Tile,
    best: Vec<f32>,
    winner: Vec<u16>,
}

/// What one [`LiveDepthMap::fold`] did.
#[derive(Debug, Clone)]
pub struct FoldReport {
    /// Tiles in which the frame won at least one pixel.
    pub tiles_updated: usize,
    /// Mean unsmoothed focus score per cell, row-major in
    /// [`LiveDepthMap::cells`] order.
    pub cell_scores: Vec<f32>,
    /// Wall time of the fold, an aligned one's registration included.
    pub elapsed: Duration,
    /// The map from the stack's pixels to the frame's that it was warped
    /// through; the identity for a frame folded as it is.
    pub transform: Transform,
    /// How the frame was registered.
    pub alignment: FoldAlignment,
    /// The loss of the align backend's device that this frame's registration
    /// hit and went on from on the CPU; set on that frame only.
    pub device_lost: Option<String>,
}

/// How a folded frame was registered; a diverged registration folds the frame
/// as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "status", content = "reason", rename_all = "kebab-case")]
pub enum FoldAlignment {
    /// Alignment is off.
    NotAligned,
    /// The stack's first aligned frame, which the later ones register to.
    Reference,
    /// Registered against the reference, with the solver's status.
    #[serde(untagged)]
    Solved(AlignStatus),
}

/// Partial cell sums of one tile: a block of `columns x rows` cells starting
/// at cell `(column, row)`.
struct CellBlock {
    column: u32,
    row: u32,
    columns: u32,
    sums: Vec<f64>,
}

/// An incrementally grown `depth-map` result. See the module docs.
pub struct LiveDepthMap {
    width: u32,
    height: u32,
    samples_per_pixel: u32,
    score_radius: u32,
    smoothing_radius: u32,
    tiles: Vec<TileState>,
    cells: Vec<Rect>,
    frames: usize,
    poisoned: bool,
    /// Buffers of finished rayon splits, reused by the next fold's.
    pool: Mutex<Vec<WorkerBuffers>>,
}

/// What one rayon worker keeps between tiles and folds: a fold scratch (it
/// is rebuilt when a tile's size differs) and the frame's samples of a tile.
#[derive(Default)]
struct WorkerBuffers {
    scratch: Option<FoldScratch>,
    frame_tile: Vec<u16>,
}

/// A worker's buffers, handed back to the pool when its split ends.
struct PooledBuffers<'a> {
    pool: &'a Mutex<Vec<WorkerBuffers>>,
    buffers: WorkerBuffers,
}

impl<'a> PooledBuffers<'a> {
    fn take(pool: &'a Mutex<Vec<WorkerBuffers>>) -> Self {
        let buffers = pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
            .unwrap_or_default();
        PooledBuffers { pool, buffers }
    }
}

impl Drop for PooledBuffers<'_> {
    fn drop(&mut self) {
        let buffers = std::mem::take(&mut self.buffers);
        self.pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(buffers);
    }
}

impl LiveDepthMap {
    /// A live stack over `width x height` frames. `values` are checked
    /// against the `depth-map` parameters; absent keys take their defaults.
    pub fn new(
        width: u32,
        height: u32,
        samples_per_pixel: u32,
        values: &ParamValues,
        tile_size: u32,
    ) -> Result<Self, AlgorithmError> {
        crate::params::validate(DepthMap.params(), values)?;
        if samples_per_pixel == 0 {
            return Err(failed("samples per pixel must be non-zero"));
        }
        let plan = TilePlan::new(width, height, tile_size, DepthMap.tile_support(values))
            .map_err(algorithm_error("depth-map"))?;
        let spp = samples_per_pixel as usize;
        let tiles = plan
            .tiles()
            .iter()
            .map(|planned| {
                let read = planned.read();
                let pixels = read.width as usize * read.height as usize;
                TileState {
                    interior: planned.interior(),
                    composite: Tile {
                        rect: read,
                        samples_per_pixel,
                        samples: vec![0; pixels * spp],
                    },
                    best: vec![f32::NEG_INFINITY; pixels],
                    winner: vec![NO_SOURCE; pixels],
                }
            })
            .collect();
        let cells = (0..height.div_ceil(CELL_SIZE))
            .flat_map(|row| {
                (0..width.div_ceil(CELL_SIZE)).map(move |column| {
                    let (x, y) = (column * CELL_SIZE, row * CELL_SIZE);
                    Rect {
                        x,
                        y,
                        width: CELL_SIZE.min(width - x),
                        height: CELL_SIZE.min(height - y),
                    }
                })
            })
            .collect();
        Ok(LiveDepthMap {
            width,
            height,
            samples_per_pixel,
            score_radius: DepthMap::score_radius(values),
            smoothing_radius: DepthMap::smoothing_radius(values),
            tiles,
            cells,
            frames: 0,
            poisoned: false,
            pool: Mutex::new(Vec::new()),
        })
    }

    /// Frame width and height.
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Samples per pixel of every frame in the stack.
    pub fn samples_per_pixel(&self) -> u32 {
        self.samples_per_pixel
    }

    /// Frames folded in so far.
    pub fn frame_count(&self) -> usize {
        self.frames
    }

    /// The focus-measure cells, row-major; a cell at the right or bottom
    /// edge is smaller than 64 px.
    pub fn cells(&self) -> &[Rect] {
        &self.cells
    }

    /// Folds `frame` of `reader` in as the next frame of the stack, reading
    /// it tile by tile; a pixel the reader reports as uncovered cannot win.
    /// After a failed fold the stack refuses further folds and writes, since
    /// some tiles already took the frame.
    pub fn fold<R: TileReader + ?Sized>(
        &mut self,
        reader: &R,
        frame: usize,
    ) -> Result<FoldReport, AlgorithmError> {
        if self.poisoned {
            return Err(failed(
                "an earlier fold failed part-way; the stack is unusable",
            ));
        }
        if self.frames >= MAX_FRAMES as usize {
            return Err(failed(format!("a stack holds at most {MAX_FRAMES} frames")));
        }
        let start = Instant::now();
        let index = self.frames as u16;
        let (score_radius, smoothing_radius) = (self.score_radius, self.smoothing_radius);
        let spp = self.samples_per_pixel as usize;
        let columns = self.width.div_ceil(CELL_SIZE);

        let folded: Result<Vec<(bool, CellBlock)>, AlgorithmError> = self
            .tiles
            .par_iter_mut()
            .map_init(
                || PooledBuffers::take(&self.pool),
                |worker, state| {
                    let read = state.composite.rect;
                    let WorkerBuffers {
                        scratch: slot,
                        frame_tile,
                    } = &mut worker.buffers;
                    // A reader need not write every sample (an uncovered
                    // pixel), so each read starts from zeros.
                    frame_tile.clear();
                    frame_tile.resize(read.width as usize * read.height as usize * spp, 0);
                    let covered = reader.read_tile_coverage_into(frame, read, frame_tile)?;
                    if slot
                        .as_ref()
                        .is_none_or(|scratch| scratch.dimensions() != (read.width, read.height))
                    {
                        *slot = Some(FoldScratch::new(
                            read.width,
                            read.height,
                            self.samples_per_pixel,
                            score_radius,
                            smoothing_radius,
                        )?);
                    }
                    let scratch = slot
                        .as_mut()
                        .expect("a scratch of this tile's size is in place");
                    let changed = fold_frame(
                        scratch,
                        FoldState {
                            best: &mut state.best,
                            winner: &mut state.winner,
                            out: &mut state.composite.samples,
                        },
                        index,
                        frame_tile,
                        covered.as_deref(),
                    )?;
                    Ok((
                        changed,
                        cell_block(state.interior, read, scratch.raw_score()),
                    ))
                },
            )
            .collect();
        let folded = folded.inspect_err(|_| self.poisoned = true)?;

        let mut sums = vec![0f64; self.cells.len()];
        for (_, block) in &folded {
            for (i, sum) in block.sums.iter().enumerate() {
                let i = i as u32;
                let cell =
                    (block.row + i / block.columns) * columns + block.column + i % block.columns;
                sums[cell as usize] += sum;
            }
        }
        let cell_scores = sums
            .iter()
            .zip(&self.cells)
            .map(|(sum, cell)| (sum / (f64::from(cell.width) * f64::from(cell.height))) as f32)
            .collect();
        self.frames += 1;
        Ok(FoldReport {
            tiles_updated: folded.iter().filter(|(changed, _)| *changed).count(),
            cell_scores,
            elapsed: start.elapsed(),
            transform: Transform::identity(),
            alignment: FoldAlignment::NotAligned,
            device_lost: None,
        })
    }

    /// Writes the composite, and the Z-Map when `zmap` is given, of the
    /// frames folded so far, each tile's interior in turn.
    pub fn write(&self, composite: &Path, zmap: Option<&Path>) -> Result<(), AlgorithmError> {
        if self.poisoned {
            return Err(failed(
                "an earlier fold failed part-way; the stack is unusable",
            ));
        }
        if self.frames == 0 {
            return Err(failed("no frame has been folded in"));
        }
        let frame_count = self.frames as u32;
        let spp = self.samples_per_pixel as usize;
        let mut composite_writer = TiffWriter::create(
            composite,
            TiffSpec {
                width: self.width,
                height: self.height,
                samples_per_pixel: self.samples_per_pixel,
                description: None,
            },
        )?;
        let mut zmap_writer = zmap
            .map(|path| {
                let info = ZMapInfo::new(self.width, self.height, frame_count)?;
                ZMapWriter::create(path, info)
            })
            .transpose()
            .map_err(algorithm_error("depth-map"))?;

        for state in &self.tiles {
            let interior = state.interior;
            let pixels = interior.width as usize * interior.height as usize;
            zmap::validate_tile(&state.winner, frame_count)
                .map_err(algorithm_error("depth-map"))?;
            let mut samples = vec![0u16; pixels * spp];
            state
                .composite
                .crop_into(interior, &mut samples)
                .map_err(algorithm_error("depth-map"))?;
            composite_writer.write_tile(interior, &samples)?;
            if let Some(writer) = zmap_writer.as_mut() {
                let mut indices = vec![0u16; pixels];
                crop_zmap_into(&state.winner, state.composite.rect, interior, &mut indices);
                writer
                    .write_tile(interior, &indices)
                    .map_err(algorithm_error("depth-map"))?;
            }
        }
        composite_writer.finish()?;
        if let Some(writer) = zmap_writer {
            writer.finish().map_err(algorithm_error("depth-map"))?;
        }
        Ok(())
    }
}

/// A [`LiveDepthMap`] fed one opened frame at a time. When aligning, each
/// frame is registered against the first one folded through this value with
/// the default aligner, anchored at that frame and otherwise at its defaults,
/// and folded warped onto it; a frame whose registration diverges is folded as
/// it is. Each report says how its frame was registered
/// ([`FoldAlignment`]). Without alignment a fold is [`LiveDepthMap::fold`] of
/// the frame.
pub struct LiveFold {
    live: LiveDepthMap,
    align: bool,
    /// Offered each registration's large solves until it reports a lost device.
    align_backend: Option<&'static dyn AlignBackend>,
    /// The first frame, once an aligning fold has taken it.
    reference: Option<Reference>,
}

/// What every later registration of a stack reuses.
struct Reference {
    reader: Box<dyn FrameReader>,
    aligner: &'static dyn AlignAlgorithm,
    cfg: ParamValues,
    prepared: Option<Arc<dyn Any + Send + Sync>>,
}

impl Reference {
    fn new(reader: Box<dyn FrameReader>, stack: StackContext) -> Result<Self, AlgorithmError> {
        let aligner = registry::default_align().expect("an aligner is registered");
        // Anchored at the first frame: the only one there is when a stack
        // begins, and no drift accumulates over a chain.
        let anchored = [("reference-policy", "anchor"), ("reference-frame", "first")]
            .map(|(id, value)| (id.to_string(), ParamValue::Enum(value.to_string())))
            .into_iter()
            .collect();
        let resolved = crate::params::resolve(aligner.params(), &anchored, &stack)?;
        let cfg = crate::params::resolved_values(&resolved);
        let prepared = aligner.prepare_run(&AlignContext::new(stack, 0, reader.as_ref()), &cfg)?;
        Ok(Reference {
            reader,
            aligner,
            cfg,
            prepared,
        })
    }
}

/// The reference as frame 0 and a new frame as frame 1.
struct Pair<'a> {
    reference: &'a dyn FrameReader,
    new: &'a dyn FrameReader,
}

impl Pair<'_> {
    fn of(&self, frame: usize) -> &dyn FrameReader {
        if frame == 0 { self.reference } else { self.new }
    }
}

impl TileReader for Pair<'_> {
    fn sample_format(&self) -> SampleFormat {
        self.new.sample_format()
    }

    fn read_tile_into(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [u16],
    ) -> Result<(), AlgorithmError> {
        self.of(frame).read_tile_into(0, rect, out)
    }

    fn read_tile_f32_into(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.of(frame).read_tile_f32_into(0, rect, out)
    }
}

impl LiveFold {
    /// A fold into `live`, aligning each frame when `align` is set.
    pub fn new(live: LiveDepthMap, align: bool) -> Self {
        LiveFold {
            live,
            align,
            align_backend: None,
            reference: None,
        }
    }

    /// Offers every registration's solves to `backend` as batch alignment
    /// does. A lost device registers that frame again on the CPU and ends the
    /// offers for the rest of the fold.
    pub fn with_align_backend(mut self, backend: Option<&'static dyn AlignBackend>) -> Self {
        self.align_backend = backend;
        self
    }

    /// The stack folded so far.
    pub fn live(&self) -> &LiveDepthMap {
        &self.live
    }

    /// Whether frames are aligned before they are folded.
    pub fn aligns(&self) -> bool {
        self.align
    }

    /// Folds the first frame of `reader` in as the next frame of the stack. A
    /// frame of another size or sample count than the stack's is refused. The
    /// reader of the first aligned frame is kept as the reference.
    pub fn fold(&mut self, reader: Box<dyn FrameReader>) -> Result<FoldReport, AlgorithmError> {
        let (width, height) = reader.dimensions();
        let samples = reader.frame(0).samples_per_pixel;
        let (stack_width, stack_height) = self.live.dimensions();
        let stack_samples = self.live.samples_per_pixel();
        if (width, height, samples) != (stack_width, stack_height, stack_samples) {
            return Err(failed(format!(
                "a frame of {width} x {height} with {samples} samples per pixel does not fit a \
                 stack of {stack_width} x {stack_height} with {stack_samples}"
            )));
        }
        if !self.align {
            return self.live.fold(reader.as_ref(), 0);
        }
        let stack = StackContext::new(2, width, height, samples);
        let Some(reference) = &self.reference else {
            let first = Reference::new(reader, stack)?;
            let mut report = self.live.fold(first.reader.as_ref(), 0)?;
            report.alignment = FoldAlignment::Reference;
            self.reference = Some(first);
            return Ok(report);
        };
        let start = Instant::now();
        let pair = Pair {
            reference: reference.reader.as_ref(),
            new: reader.as_ref(),
        };
        let register = |backend| {
            let ctx = AlignContext::new(stack, 0, &pair)
                .with_prepared(reference.prepared.as_deref())
                .with_align_backend(backend);
            reference.aligner.align_frame(&ctx, 1, &reference.cfg)
        };
        let registration = measurement_scope("live_register");
        let mut outcome = register(
            self.align_backend
                .map(|backend| backend as &dyn AlignBackend),
        );
        let mut device_lost = None;
        if let Err(AlgorithmError::BackendLost { detail }) = &outcome {
            tracing::warn!(%detail, "live alignment lost its device; registering on the CPU");
            device_lost = Some(detail.clone());
            self.align_backend = None;
            outcome = register(None);
        }
        let outcome = outcome?;
        drop(registration);
        let transform = match outcome.status {
            AlignStatus::Diverged(_) => Transform::identity(),
            _ => outcome.transform,
        };
        let warped = WarpingReader::new(
            &pair,
            (width, height),
            samples,
            vec![Transform::identity(), transform],
        );
        let mut report = {
            let _fold = measurement_scope("live_fold");
            self.live.fold(&warped, 1)?
        };
        report.elapsed = start.elapsed();
        report.transform = transform;
        report.alignment = FoldAlignment::Solved(outcome.status);
        report.device_lost = device_lost;
        Ok(report)
    }
}

/// Copies the per-pixel window `interior` (in absolute frame coordinates)
/// out of a read-rect-sized Z-Map buffer into `out`. [`crate::tile::Tile::crop_into`]
/// cannot do this: it is `samples_per_pixel`-aware and a Z-Map has one
/// index per *pixel*, never per sample -- hence this hand-rolled row copy.
fn crop_zmap_into(zmap: &[u16], read_rect: Rect, interior: Rect, out: &mut [u16]) {
    debug_assert_eq!(out.len(), (interior.width * interior.height) as usize);
    let x_off = (interior.x - read_rect.x) as usize;
    let y_off = (interior.y - read_rect.y) as usize;
    let src_stride = read_rect.width as usize;
    let row_len = interior.width as usize;
    for row in 0..interior.height as usize {
        let src_start = (y_off + row) * src_stride + x_off;
        let dst_start = row * row_len;
        out[dst_start..dst_start + row_len].copy_from_slice(&zmap[src_start..src_start + row_len]);
    }
}

/// Sums `raw_score` (over `read`) across `interior`, split by the 64-px cell
/// each pixel falls in.
fn cell_block(interior: Rect, read: Rect, raw_score: &[f32]) -> CellBlock {
    let column = interior.x / CELL_SIZE;
    let row = interior.y / CELL_SIZE;
    let columns = (interior.x + interior.width - 1) / CELL_SIZE - column + 1;
    let rows = (interior.y + interior.height - 1) / CELL_SIZE - row + 1;
    let mut sums = vec![0f64; columns as usize * rows as usize];
    let stride = read.width as usize;
    for y in interior.y..interior.y + interior.height {
        let line = (y - read.y) as usize * stride;
        let cell_row = (y / CELL_SIZE - row) as usize * columns as usize;
        for c in 0..columns {
            let from = interior.x.max((column + c) * CELL_SIZE);
            let to = (interior.x + interior.width).min((column + c + 1) * CELL_SIZE);
            let span = line + (from - read.x) as usize..line + (to - read.x) as usize;
            sums[cell_row + c as usize] +=
                raw_score[span].iter().map(|&s| f64::from(s)).sum::<f64>();
        }
    }
    CellBlock {
        column,
        row,
        columns,
        sums,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuse::laplacian::score_plane;
    use crate::fuse::sharpness::detail_plane;

    struct Frames {
        width: u32,
        spp: u32,
        frames: Vec<Vec<u16>>,
    }

    impl TileReader for Frames {
        fn read_tile_into(
            &self,
            frame: usize,
            rect: Rect,
            out: &mut [u16],
        ) -> Result<(), AlgorithmError> {
            let spp = self.spp as usize;
            let row_len = rect.width as usize * spp;
            for row in 0..rect.height as usize {
                let src = ((rect.y as usize + row) * self.width as usize + rect.x as usize) * spp;
                out[row * row_len..(row + 1) * row_len]
                    .copy_from_slice(&self.frames[frame][src..src + row_len]);
            }
            Ok(())
        }
    }

    fn noisy_frame(width: u32, height: u32, spp: u32, seed: u32) -> Vec<u16> {
        let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
        (0..width * height * spp)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 16) as u16
            })
            .collect()
    }

    #[test]
    fn crop_zmap_into_extracts_the_interior_window() {
        // A 6x6 read rect (read origin (2,3) in absolute frame coordinates)
        // with a 2x2 interior starting at (5,6) -- exercising a nonzero
        // offset on both axes, the case a copy-paste from `crop_into`'s
        // spp-aware stride would get wrong.
        let read_rect = Rect {
            x: 2,
            y: 3,
            width: 6,
            height: 6,
        };
        let interior = Rect {
            x: 5,
            y: 6,
            width: 2,
            height: 2,
        };
        let zmap: Vec<u16> = (0..36).collect();
        let mut out = vec![0u16; 4];
        crop_zmap_into(&zmap, read_rect, interior, &mut out);
        // x_off = 5-2 = 3, y_off = 6-3 = 3, stride = 6.
        // row 0: idx (3*6+3)=21, 22 -> [21, 22]
        // row 1: idx (4*6+3)=27, 28 -> [27, 28]
        assert_eq!(out, vec![21, 22, 27, 28]);
    }

    #[test]
    fn cell_scores_are_cell_means_of_the_raw_score() {
        let (width, height, spp) = (200u32, 136u32, 3u32);
        let samples = noisy_frame(width, height, spp, 7);
        let raw = score_plane(&detail_plane(&samples, width, height, spp).unwrap(), 4);
        let reader = Frames {
            width,
            spp,
            frames: vec![samples],
        };
        let mut live = LiveDepthMap::new(width, height, spp, &ParamValues::new(), 128).unwrap();
        assert_eq!(live.cells().len(), 4 * 3);
        let report = live.fold(&reader, 0).unwrap();
        assert_eq!(report.cell_scores.len(), live.cells().len());
        for (cell, &score) in live.cells().iter().zip(&report.cell_scores) {
            let mut sum = 0f64;
            for y in cell.y..cell.y + cell.height {
                for x in cell.x..cell.x + cell.width {
                    sum += f64::from(raw[(y * width + x) as usize]);
                }
            }
            let mean = sum / f64::from(cell.width * cell.height);
            assert!(
                (f64::from(score) - mean).abs() <= 1e-6 * mean.abs(),
                "{cell:?}: {score} vs {mean}"
            );
        }
        let edge = live.cells().last().unwrap();
        assert_eq!((edge.width, edge.height), (200 - 192, 136 - 128));
    }

    #[test]
    fn a_fold_past_the_frame_limit_is_refused() {
        let (width, height) = (32u32, 32u32);
        let reader = Frames {
            width,
            spp: 1,
            frames: vec![noisy_frame(width, height, 1, 1)],
        };
        let mut live = LiveDepthMap::new(width, height, 1, &ParamValues::new(), 704).unwrap();
        live.frames = MAX_FRAMES as usize - 1;
        live.fold(&reader, 0).expect("the last frame fits");
        let error = live.fold(&reader, 0).expect_err("one more must be refused");
        assert!(error.to_string().contains("65534"), "{error}");
        assert_eq!(live.frame_count(), MAX_FRAMES as usize);
    }

    #[test]
    fn writing_before_any_fold_is_an_error() {
        let live = LiveDepthMap::new(32, 32, 1, &ParamValues::new(), 704).unwrap();
        let dir = tempfile::tempdir().unwrap();
        assert!(live.write(&dir.path().join("c.tif"), None).is_err());
    }
}
