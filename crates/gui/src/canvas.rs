// SPDX-License-Identifier: GPL-3.0-only

//! Canvas state as plain Rust: no `use slint::` and no `use wgpu::`
//! anywhere in this file. The `AppController` methods this state backs
//! live in
//! `crates/gui/src/controller.rs` (so they can reach `ShellState`'s private
//! field); this module owns only the types and the pure functions. The
//! wgpu half (texture creation, `slint::Image::try_from`) is
//! `crates/gui/src/gpu_canvas.rs`, the only module in the crate naming
//! `wgpu` or `slint::wgpu_30`.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use focusforge_core::TiffError;
use focusforge_core::algorithm::{AlgorithmError, ReadBuf, ReadReq, TileReader};
use focusforge_core::align::{Transform, WarpingReader};
use focusforge_core::display::{alpha_from_opacity, peaking_weight};
use focusforge_core::equalize::GainReader;
use focusforge_core::gpu::SharpnessBackend;
use focusforge_core::io::raw::HighlightClip;
use focusforge_core::io::{
    FrameError, FrameReader, JPEG_EXTENSIONS, JpegStack, RAW_EXTENSIONS, RawError, RawPrecision,
    TiffSpec, TiffStack, TiffWriter, has_extension, open_frame_set_with,
};
use focusforge_core::job::JobControl;
use focusforge_core::project::Op;
use focusforge_core::retouch::{needs_mode_conditions, overlay_colors};
use focusforge_core::sharp_areas::SharpAreasError;
use focusforge_core::sharpness_map::{
    sharpness_maps_on_workers, stack_sharpness_scale_with_backend,
};
use focusforge_core::tile::ScratchDir;
use focusforge_core::tile::plan::DEFAULT_TILE_SIZE;
use focusforge_core::tile::{HostBudget, Rect, Sample};
use focusforge_core::timing::{
    MeasurementScope, TimingCounter, measurement_scope, measurement_scope_with_fields,
    record_timing,
};
use focusforge_core::zmap::{ZMapError, ZMapInfo, ZMapReader, overlay_table};

use crate::viewport::PaneDraw;

/// What the open renderer cell should do for the frame about to draw --
/// [`crate::controller::AppController::canvas_feed`]'s answer, decided with
/// no GPU and no window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanvasFeed {
    /// The renderer already holds the active tab's planes; draw as is.
    Keep,
    /// No tab is active, or the active tab has nothing sealed to show yet.
    Clear,
    /// Open `composite`, and `zmap` when the row has a readable one, as
    /// `tab`'s own planes. `clip_source` is the row's first source frame and
    /// its equalization gains, which a RAW document's highlight clip is
    /// built from; `None` for a row that is not fused.
    Load {
        tab: usize,
        composite: PathBuf,
        zmap: Option<PathBuf>,
        clip_source: Option<(PathBuf, Vec<u32>)>,
    },
}

/// Which pane a piece of canvas state belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneSource {
    Frame,
    Composite,
}

/// The display texture's size, the whole "allocated once, re-allocated only
/// on a size change" rule reduced to one pure comparison
/// [`needs_realloc`] drives with no GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureSpec {
    pub width: u32,
    pub height: u32,
}

/// Whether a display texture of `current`'s spec must be re-allocated to
/// show `wanted`. `None` (no texture yet) always needs one.
pub fn needs_realloc(current: Option<TextureSpec>, wanted: TextureSpec) -> bool {
    current != Some(wanted)
}

/// The one format Slint's texture importer accepts that this crate uses
/// (`focusforge_gpu::display::DISPLAY_TEXTURE_FORMAT`, named here too so a
/// wrong format is refused by name at this seam rather than surfacing only
/// as `TextureImportError::InvalidFormat` at `try_from`).
pub const DISPLAY_FORMAT: &str = "Rgba8Unorm";

/// What can go wrong validating the display format, or finding a loaded
/// project's two panes at different sizes.
#[derive(Debug, thiserror::Error)]
pub enum CanvasError {
    #[error("unsupported display format {got:?}, only \"Rgba8Unorm\" is supported")]
    UnsupportedDisplayFormat { got: String },
    /// One viewport over two panes, enforced rather than assumed: a
    /// composite and a Z-Map of different
    /// sizes have no one rect a shared viewport could mean.
    #[error("composite is {composite:?}, Z-Map is {zmap:?} -- both panes must share one geometry")]
    PaneDimensionsDiffer {
        composite: (u32, u32),
        zmap: (u32, u32),
    },
}

#[cfg(feature = "test-hooks")]
/// Refuses any format name other than [`DISPLAY_FORMAT`], by name, rather
/// than leaving that to `slint::Image::try_from`'s
/// `TextureImportError::InvalidFormat`.
pub fn validate_display_format(name: &str) -> Result<(), CanvasError> {
    if name == DISPLAY_FORMAT {
        Ok(())
    } else {
        Err(CanvasError::UnsupportedDisplayFormat {
            got: name.to_string(),
        })
    }
}

#[cfg(feature = "test-hooks")]
/// Refuses a composite/Z-Map size mismatch by name -- one viewport over
/// two panes is enforced, not assumed.
pub fn check_pane_dimensions(composite: (u32, u32), zmap: (u32, u32)) -> Result<(), CanvasError> {
    if composite == zmap {
        Ok(())
    } else {
        Err(CanvasError::PaneDimensionsDiffer { composite, zmap })
    }
}

/// A frame's reference-to-frame [`Transform`], crop origin and composite
/// extent and equalization gain (Q16, unit when the run was not equalized),
/// as recorded by the fuse. [`FrameSource::read_into`] warps every read
/// through this so the left pane lines up with the composite. `None` means
/// the raw frame, read through identity at `(0, 0)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameView {
    pub transform: Transform,
    pub gain: u32,
    pub origin: (u32, u32),
    pub extent: (u32, u32),
}

/// Frames decoded on either side of the shown one while the view rests.
const NEIGHBOUR_REACH: usize = 2;

/// The frames to decode around `index` of a `len`-frame list, nearest first,
/// the side the last step moved towards (`forward` or not) before the other,
/// clamped at the list's ends.
pub fn neighbour_order(index: usize, len: usize, forward: bool) -> Vec<usize> {
    let (ahead, behind) = if forward { (1, -1) } else { (-1, 1) };
    (1..=NEIGHBOUR_REACH as isize)
        .flat_map(|distance| [ahead * distance, behind * distance])
        .filter_map(|offset| index.checked_add_signed(offset))
        .filter(|&neighbour| neighbour < len)
        .collect()
}

/// Decodes `order`'s frames of `reader` one pixel each, which decodes and
/// caches the whole frame, and re-reads `index` after each so the shown frame
/// stays the most recently used. Stops once `stop` says so.
fn warm(reader: &dyn FrameReader, index: usize, order: &[usize], stop: impl Fn() -> bool) {
    let one = Rect::new(0, 0, 1, 1);
    let mut sample = [0u16; 3];
    for &frame in order {
        if stop() {
            return;
        }
        for read in [frame, index] {
            let spp = reader.frame(read).samples_per_pixel as usize;
            if reader
                .read(ReadReq::plain(read, one), ReadBuf::U16(&mut sample[..spp]))
                .is_err()
            {
                break;
            }
        }
    }
}

/// Whether `path` is a JPEG frame, one a list's stack handle can read.
pub fn is_jpeg_frame(path: &Path) -> bool {
    has_extension(path, JPEG_EXTENSIONS)
}

/// Whether `path` is a RAW frame, one a tab's whole-stack reader can read.
pub fn is_raw_frame(path: &Path) -> bool {
    has_extension(path, RAW_EXTENSIONS)
}

/// The tab's whole-stack reader, which develops each RAW frame once for every
/// reader of that tab.
pub type SharedFrames = Arc<dyn FrameReader>;

/// The frame list's stack, once tried.
#[derive(Default)]
enum Stack {
    #[default]
    Unopened,
    Open(Arc<JpegStack>),
    /// The list cannot open as one stack; its frames open one at a time.
    Refused,
}

struct OpenFrame {
    path: PathBuf,
    reader: Arc<dyn FrameReader>,
    /// The frame's index in `reader`.
    index: usize,
    view: Option<FrameView>,
}

/// The one open source-frame handle the left canvas pane draws from. A TIFF
/// frame is one handle on that frame alone, as a whole stack held open would
/// map it; [`Self::set`] drops the previous one. A JPEG frame listed by
/// [`Self::set_stack`] is read through one handle on the list (headers and a
/// byte-bounded cache of decoded frames), so a revisit decodes nothing. A
/// listed RAW frame is read through the tab's shared reader
/// ([`Self::set_shared_frames`]), which develops each frame once.
#[derive(Default)]
pub struct FrameSource {
    open: Option<OpenFrame>,
    list: Vec<PathBuf>,
    stack: Stack,
    /// The reader of the tab's whole frame list, when it has one open.
    shared: Option<SharedFrames>,
    /// Raised by every switch and list change; a warm-up stops once it moves.
    switches: Arc<AtomicU64>,
    /// The stack index of the last frame opened from the stack.
    last_index: Option<usize>,
    stepped_back: bool,
    /// The index the warm-up already ran for.
    warmed: Option<usize>,
    /// The rect the open frame's neighbours were last advised for.
    advised: Option<Rect>,
    /// The develop precision of a RAW frame.
    precision: RawPrecision,
}

impl FrameSource {
    /// Records the frame list a JPEG frame is read through. A different list
    /// drops the stack opened for the previous one.
    pub fn set_stack(&mut self, paths: &[PathBuf]) {
        if self.list != paths {
            self.list = paths.to_vec();
            self.stack = Stack::Unopened;
            self.last_index = None;
            self.warmed = None;
            self.switches.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records the reader of the whole frame list set by [`Self::set_stack`];
    /// the next [`Self::set`] of a listed RAW frame reads through it. The
    /// frame already open keeps its handle.
    pub fn set_shared_frames(&mut self, shared: Option<SharedFrames>) {
        self.shared = shared;
    }

    /// Sets the develop precision a RAW frame is opened at. A change drops
    /// the open handle and returns `true`; the next [`Self::set`] reopens.
    pub fn set_raw_precision(&mut self, precision: RawPrecision) -> bool {
        let changed = self.precision != precision;
        if changed {
            self.precision = precision;
            self.open = None;
            self.switches.fetch_add(1, Ordering::Relaxed);
            self.warmed = None;
        }
        changed
    }

    /// Opens `path` under `budget`, dropping whatever was open first, and
    /// records `view` for [`Self::read_into`] to warp through. A RAW frame of
    /// the list served by the shared reader takes its size and sample count
    /// from that reader and is checked for existence alone; a file that no
    /// longer parses is refused by the pane read. Any other frame has its
    /// header read on every call; a file outside the list may also be a
    /// staged composite ([`TiffStack::open_staged`]).
    /// Nothing is left open on failure.
    pub fn set(
        &mut self,
        path: &Path,
        view: Option<FrameView>,
        budget: HostBudget,
    ) -> Result<(), FrameError> {
        {
            let _scope = measurement_scope("gui_frame_open_release");
            self.open = None;
        }
        self.switches.fetch_add(1, Ordering::Relaxed);
        self.warmed = None;
        self.advised = None;
        let listed = self.list.iter().position(|listed| listed == path);
        let served = match listed {
            Some(at) if is_raw_frame(path) => self.shared_for().map(|shared| (shared, at)),
            _ => None,
        };
        let (reader, index) = match served {
            Some(served) => {
                let _scope = measurement_scope("gui_frame_open_header");
                std::fs::metadata(path).map_err(|source| RawError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
                served
            }
            None => {
                let single = {
                    let _scope = measurement_scope("gui_frame_open_header");
                    open_frame_set_with(
                        std::slice::from_ref(&path.to_path_buf()),
                        budget,
                        Some(self.precision),
                    )
                };
                // A result's render is no listed frame, and a RAW fuse
                // writes it as float samples, which only the staged open
                // accepts.
                let single: Arc<dyn FrameReader> = match single {
                    Ok(single) => Arc::from(single.reader),
                    Err(err) if listed.is_none() => {
                        Arc::new(TiffStack::open_staged(path).map_err(|_| err)?)
                    }
                    Err(err) => return Err(err),
                };
                let _scope = measurement_scope("gui_frame_open_reader");
                // Moved in, so an unused probe is dropped inside the span.
                let single = single;
                match listed {
                    Some(at) if is_jpeg_frame(path) => match self.stack_for(&*single, at, budget) {
                        Some(stack) => (stack as Arc<dyn FrameReader>, at),
                        None => (single, 0),
                    },
                    _ => (single, 0),
                }
            }
        };
        if reader.len() > 1 {
            if let Some(last) = self.last_index.filter(|&last| last != index) {
                self.stepped_back = index < last;
            }
            self.last_index = Some(index);
        }
        self.open = Some(OpenFrame {
            path: path.to_path_buf(),
            reader,
            index,
            view,
        });
        Ok(())
    }

    /// The shared reader when it holds the whole list.
    fn shared_for(&self) -> Option<SharedFrames> {
        let shared = self.shared.as_ref()?;
        (shared.len() == self.list.len()).then(|| Arc::clone(shared))
    }

    /// The list's stack, opened or reopened first when `probe`, frame `at`'s
    /// own handle, differs in size or components from the stack's entry for
    /// it. `None` when the list does not open as one stack.
    fn stack_for(
        &mut self,
        probe: &dyn FrameReader,
        at: usize,
        budget: HostBudget,
    ) -> Option<Arc<JpegStack>> {
        if let Stack::Open(stack) = &self.stack {
            let (shown, found) = (stack.frame(at), probe.frame(0));
            if (shown.width, shown.height, shown.samples_per_pixel)
                != (found.width, found.height, found.samples_per_pixel)
            {
                self.stack = Stack::Unopened;
            }
        }
        if matches!(self.stack, Stack::Unopened) {
            let shares = budget.partition_for_decoded_cache();
            let opened = JpegStack::open_files_bounded(
                &self.list,
                shares.cache.bytes(),
                shares.cache_bound(),
            );
            self.stack = match opened {
                Ok(stack) => Stack::Open(Arc::new(stack)),
                Err(_) => Stack::Refused,
            };
        }
        match &self.stack {
            Stack::Open(stack) => Some(Arc::clone(stack)),
            _ => None,
        }
    }

    /// Drops the open handle, if any.
    pub fn clear(&mut self) {
        self.open = None;
    }

    /// The currently open frame's own path, if any.
    pub fn path(&self) -> Option<&Path> {
        self.open.as_ref().map(|open| open.path.as_path())
    }

    /// The currently recorded view, if any.
    pub fn view(&self) -> Option<FrameView> {
        self.open.as_ref().and_then(|open| open.view)
    }

    #[cfg(feature = "test-hooks")]
    /// The frames behind the open handle: one for a single frame, the list's
    /// length for a JPEG stack or a shared reader.
    pub fn stack_len(&self) -> Option<usize> {
        self.open.as_ref().map(|open| open.reader.len())
    }

    #[cfg(feature = "test-hooks")]
    /// The indices of the JPEG stack's decoded frames, ascending; `None` when
    /// the open frame is not read through a stack.
    pub fn resident_frames(&self) -> Option<Vec<usize>> {
        let Stack::Open(stack) = &self.stack else {
            return None;
        };
        self.open
            .as_ref()
            .filter(|open| open.reader.len() > 1)
            .map(|_| stack.resident_frames())
    }

    /// The frame-as-fused extent when a view is set, else the frame's own
    /// size, if any frame is open.
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        self.open.as_ref().map(|open| {
            open.view
                .map(|v| v.extent)
                .unwrap_or_else(|| open.reader.dimensions())
        })
    }

    /// The open frame's samples per pixel, if any.
    pub fn samples_per_pixel(&self) -> Option<u32> {
        self.open
            .as_ref()
            .map(|open| open.reader.frame(open.index).samples_per_pixel)
    }

    /// The open frame as [`Self::read_into`] reads it -- warped by the
    /// recorded view -- shared with a preparation worker's reads. With a
    /// `clip` and a three-sample frame the warped, gained samples are read as
    /// `f32` and narrowed through it, as the 16-bit export narrows them.
    pub fn reader(&self, clip: Option<&HighlightClip>) -> Option<Arc<dyn PaneReader>> {
        self.open.as_ref().map(|open| {
            let clip = clip.filter(|_| open.reader.frame(open.index).samples_per_pixel == 3);
            Arc::new(WarpedFrame {
                reader: open.reader.clone(),
                index: open.index,
                view: open.view,
                clip: clip.cloned(),
                ahead: neighbour_order(open.index, open.reader.len(), !self.stepped_back),
            }) as Arc<dyn PaneReader>
        })
    }

    /// Reads every `step`-th row and column of `rect` into `out`, warped by
    /// the recorded view's transform and offset by its crop origin -- an
    /// identity transform at origin `(0, 0)` with no view set. Callers check
    /// [`Self::dimensions`] first, so a frame is always open by the time
    /// this runs.
    pub fn read_into(
        &self,
        rect: Rect,
        step: NonZeroU32,
        out: &mut [u16],
    ) -> Result<(), AlgorithmError> {
        let open = self
            .open
            .as_ref()
            .expect("read_into is only called once a frame is confirmed open");
        read_warped(&*open.reader, open.index, open.view, rect, step, out)
    }

    /// Advises the reader of the frames beside the open one for `rect`, the
    /// view the pane rests on, unless it already was for that rect; `true`
    /// when it advised. A view the shown texture still covers reads nothing,
    /// so a read does not refresh the advice then.
    pub fn advise_neighbours(&mut self, rect: Rect) -> bool {
        let Some(reader) = self.reader(None).filter(|_| self.advised != Some(rect)) else {
            return false;
        };
        reader.advise_ahead(rect);
        self.advised = Some(rect);
        true
    }

    /// Starts decoding the open JPEG frame's neighbours on a background
    /// thread, once per frame the stack shows; `true` when it started one. A
    /// switch or a new list stops the decodes still to come.
    pub fn warm_neighbours(&mut self) -> bool {
        let Some(job) = self.warm_job() else {
            return false;
        };
        std::thread::Builder::new()
            .name("canvas-warm".into())
            .spawn(job)
            .is_ok()
    }

    /// The decode of the open JPEG frame's neighbours, not yet run, once per
    /// frame the stack shows; it stops at the first check after a switch or a
    /// list change.
    fn warm_job(&mut self) -> Option<impl FnOnce() + Send + 'static> {
        let open = self
            .open
            .as_ref()
            .filter(|open| open.reader.len() > 1 && is_jpeg_frame(&open.path))?;
        if self.warmed == Some(open.index) {
            return None;
        }
        self.warmed = Some(open.index);
        let order = neighbour_order(open.index, open.reader.len(), !self.stepped_back);
        let (reader, index) = (Arc::clone(&open.reader), open.index);
        let switches = Arc::clone(&self.switches);
        let seen = switches.load(Ordering::Relaxed);
        Some(move || {
            warm(&*reader, index, &order, || {
                switches.load(Ordering::Relaxed) != seen
            })
        })
    }
}

/// Reads every `step`-th row and column of `rect` from frame `index` of
/// `reader`, warped by `view`'s transform and offset by its crop origin.
/// Without a `view` the frame is read directly: an identity warp returns the
/// same samples but reads and converts about twice the data.
fn read_warped(
    reader: &dyn FrameReader,
    index: usize,
    view: Option<FrameView>,
    rect: Rect,
    step: NonZeroU32,
    out: &mut [u16],
) -> Result<(), AlgorithmError> {
    let samples_per_pixel = reader.frame(index).samples_per_pixel;
    let Some(view) = view else {
        let req = ReadReq::plain(index, rect).stepped(step, samples_per_pixel);
        return reader.read(req, out.into()).map(drop);
    };
    through_view(reader, index, view, rect, |warped, shifted| {
        let req = ReadReq::plain(index, shifted).stepped(step, samples_per_pixel);
        warped.read(req, out.into()).map(drop)
    })
}

/// [`read_warped`] in `f32` samples.
fn read_warped_f32(
    reader: &dyn FrameReader,
    index: usize,
    view: Option<FrameView>,
    rect: Rect,
    step: NonZeroU32,
    out: &mut [f32],
) -> Result<(), AlgorithmError> {
    let samples_per_pixel = reader.frame(index).samples_per_pixel;
    let Some(view) = view else {
        let req = ReadReq::plain(index, rect).stepped(step, samples_per_pixel);
        return reader.read(req, out.into()).map(drop);
    };
    through_view(reader, index, view, rect, |warped, shifted| {
        let req = ReadReq::plain(index, shifted).stepped(step, samples_per_pixel);
        warped.read(req, out.into()).map(drop)
    })
}

/// Runs `read` on frame `index` of `reader` gained and warped by `view`, with
/// `rect` moved to the view's crop origin. The gain and transform lists span
/// the stack up to `index`; only that entry is read.
fn through_view(
    reader: &dyn FrameReader,
    index: usize,
    view: FrameView,
    rect: Rect,
    read: impl FnOnce(&WarpingReader, Rect) -> Result<(), AlgorithmError>,
) -> Result<(), AlgorithmError> {
    let gains = vec![view.gain; index + 1];
    let gained = GainReader::new(reader, &gains);
    let warped = WarpingReader::new(
        &gained,
        reader.dimensions(),
        reader.frame(index).samples_per_pixel,
        vec![view.transform; index + 1],
    );
    let shifted = Rect {
        x: rect.x + view.origin.0,
        y: rect.y + view.origin.1,
        ..rect
    };
    read(&warped, shifted)
}

/// One open frame plus the view it is warped through, readable from a
/// worker thread with exactly [`FrameSource::read_into`]'s semantics, or
/// narrowed through `clip` when one is set.
struct WarpedFrame {
    reader: Arc<dyn FrameReader>,
    index: usize,
    view: Option<FrameView>,
    clip: Option<HighlightClip>,
    /// The frames either side of the shown one, those the last step moved
    /// towards first, nearest first.
    ahead: Vec<usize>,
}

impl PaneReader for WarpedFrame {
    fn samples_per_pixel(&self) -> u32 {
        self.reader.frame(self.index).samples_per_pixel
    }

    fn read_step_into(
        &self,
        rect: Rect,
        step: NonZeroU32,
        out: &mut [u16],
    ) -> Result<(), PaneReadError> {
        let Some(clip) = &self.clip else {
            return Ok(read_warped(
                &*self.reader,
                self.index,
                self.view,
                rect,
                step,
                out,
            )?);
        };
        let mut band = vec![0f32; out.len()];
        read_warped_f32(&*self.reader, self.index, self.view, rect, step, &mut band)?;
        let _narrow = measurement_scope("gui_clip_narrow");
        clip.narrow_band(&band, out);
        Ok(())
    }

    /// Hints the reader that `rect`, as the reads see it through the view's
    /// crop origin, is read from each frame ahead next.
    fn advise_ahead(&self, rect: Rect) {
        let origin = self.view.map_or((0, 0), |view| view.origin);
        let shifted = Rect {
            x: rect.x + origin.0,
            y: rect.y + origin.1,
            ..rect
        };
        if !self.ahead.is_empty() {
            self.reader.advise_read(&self.ahead, shifted);
        }
    }
}

/// Collapses many repaint requests into one scheduled repaint: `request`
/// answers `true` only for the first request since the last `take`, which is
/// the caller's cue to schedule the one repaint that will `take` it.
#[derive(Debug, Default)]
pub struct RepaintGate {
    pending: Cell<bool>,
}

impl RepaintGate {
    /// Marks a repaint as wanted; `true` when none was pending yet.
    pub fn request(&self) -> bool {
        !self.pending.replace(true)
    }

    /// Whether a repaint is pending.
    pub fn pending(&self) -> bool {
        self.pending.get()
    }

    /// Clears the pending mark; `true` when a repaint was pending.
    pub fn take(&self) -> bool {
        self.pending.replace(false)
    }
}

/// Whether `src`'s rect lies fully inside a `frame`-sized image -- the same
/// bound `TiffStack::read_tile_into` enforces, decided before any read
/// happens so an out-of-range viewport rect never reaches the mmap.
pub fn draw_rect_fits(frame: (u32, u32), src: (u32, u32, u32, u32)) -> bool {
    let (frame_width, frame_height) = frame;
    let (x, y, width, height) = src;
    width > 0
        && height > 0
        && x.checked_add(width).is_some_and(|xw| xw <= frame_width)
        && y.checked_add(height).is_some_and(|yh| yh <= frame_height)
}

/// Characters `FFPaneLabel`'s 120 px pill holds, at `Theme.text-body` size,
/// with room left for the pill's own rounded edge -- measured against the
/// shipped Inter body face, where the pill's own width fits roughly 20
/// characters edge to edge.
const PANE_LABEL_MAX_CHARS: usize = 16;

/// Fits `label` into `max_chars` characters by keeping its tail: a label
/// short enough already passes through unchanged; a longer one is cut down
/// to `max_chars` with a leading `…` standing in for the dropped head, since
/// a long filename's distinguishing part is its end, not its shared prefix.
pub fn truncate_tail(label: &str, max_chars: usize) -> String {
    let count = label.chars().count();
    if count <= max_chars {
        return label.to_string();
    }
    let kept = max_chars.saturating_sub(1);
    let tail: String = label.chars().skip(count - kept).collect();
    format!("\u{2026}{tail}")
}

/// Fits `label` inside `FFPaneLabel`'s pill; see [`truncate_tail`].
pub fn truncate_pane_label(label: &str) -> String {
    truncate_tail(label, PANE_LABEL_MAX_CHARS)
}

/// Grows `scratch` to at least `len` elements, recording [`SampleBytes`]
/// only when its capacity actually grows -- a draw whose sample count stays
/// within an already-reached capacity costs nothing here.
///
/// [`SampleBytes`]: TimingCounter::SampleBytes
pub(crate) fn grow_scratch(scratch: &mut Vec<u16>, len: usize) -> &mut [u16] {
    let capacity_before = scratch.capacity();
    scratch.resize(len, 0);
    if scratch.capacity() > capacity_before {
        record_timing(
            TimingCounter::SampleBytes,
            (scratch.capacity() * std::mem::size_of::<u16>()) as u64,
        );
    }
    &mut scratch[..len]
}

/// What went wrong reading one pane's samples.
#[derive(Debug, thiserror::Error)]
pub enum PaneReadError {
    #[error(transparent)]
    Tiff(#[from] TiffError),
    #[error(transparent)]
    ZMap(#[from] ZMapError),
    #[error(transparent)]
    Frame(#[from] AlgorithmError),
    /// A newer request made the read worthless, and it stopped between bands.
    #[error("read abandoned")]
    Abandoned,
}

/// A source one pane draws from, readable from a worker thread.
pub trait PaneReader: Send + Sync {
    /// Samples per pixel of what [`Self::read_step_into`] writes.
    fn samples_per_pixel(&self) -> u32;

    /// Reads every `step`-th row and column of `rect` into `out`
    /// (`rect.width.div_ceil(step) * rect.height.div_ceil(step)` pixels).
    fn read_step_into(
        &self,
        rect: Rect,
        step: NonZeroU32,
        out: &mut [u16],
    ) -> Result<(), PaneReadError>;

    /// Hints that `rect` is read from the frames a step moves towards next.
    /// Called once per rect of a non-backdrop job, never per band; returns at once.
    fn advise_ahead(&self, _rect: Rect) {}
}

impl PaneReader for TiffStack {
    fn samples_per_pixel(&self) -> u32 {
        self.header(0).samples_per_pixel
    }

    fn read_step_into(
        &self,
        rect: Rect,
        step: NonZeroU32,
        out: &mut [u16],
    ) -> Result<(), PaneReadError> {
        Ok(self.read_tile_step_into(0, rect, step, out)?)
    }
}

/// The float composite of a RAW document as the pane reads it: the stored
/// samples narrowed with the document's highlight clip, so a saturated
/// highlight shows neutral as in the 16-bit export.
pub struct ClippedComposite {
    stack: Arc<TiffStack>,
    clip: HighlightClip,
}

impl ClippedComposite {
    /// `stack` read through `clip`; `stack` is a three-sample float TIFF.
    pub fn new(stack: Arc<TiffStack>, clip: HighlightClip) -> Self {
        Self { stack, clip }
    }
}

impl PaneReader for ClippedComposite {
    fn samples_per_pixel(&self) -> u32 {
        self.stack.header(0).samples_per_pixel
    }

    fn read_step_into(
        &self,
        rect: Rect,
        step: NonZeroU32,
        out: &mut [u16],
    ) -> Result<(), PaneReadError> {
        let mut band = vec![0f32; out.len()];
        self.stack
            .read_tile_step_f32_into(0, rect, step, &mut band)?;
        self.clip.narrow_band(&band, out);
        Ok(())
    }
}

impl PaneReader for ZMapReader {
    fn samples_per_pixel(&self) -> u32 {
        1
    }

    fn read_step_into(
        &self,
        rect: Rect,
        step: NonZeroU32,
        out: &mut [u16],
    ) -> Result<(), PaneReadError> {
        Ok(self.read_tile_step_into(rect, step, out)?)
    }
}

/// The canvas surfaces that draw from a [`PaneReader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Frame,
    Composite,
}

/// One pane's view to read: what to read, the stamp it was issued under and
/// what the display needs to render it.
#[derive(Clone)]
pub struct PaneJob {
    pub pane: Pane,
    pub draw: PaneDraw,
    pub stamp: u64,
    pub reader: Arc<dyn PaneReader>,
    /// The sealed Z-Map, read alongside a composite whose edit generation or
    /// overlay [`Self::state`] names; `None` when the sealed pixels draw as is.
    pub indices: Option<Arc<ZMapReader>>,
    /// The edit generation and overlay this job's result is drawn under.
    pub state: EditState,
    /// Whether this is the low-detail whole-image read behind the pane's
    /// exact texture rather than the exact view.
    pub backdrop: bool,
    /// Set when the job reads only parts of the draw's view.
    pub patch: Option<Patch>,
}

/// The coverage a pane's texture was last drawn from: the source rect, the
/// sampling step and the edit state.
pub type Coverage = ((u32, u32, u32, u32), NonZeroU32, EditState);

/// A job's reads of parts of its draw's view, in place of the whole view.
#[derive(Clone)]
pub struct Patch {
    /// Source rects on the draw's step lattice; their texels follow one
    /// another in the job's buffers.
    pub rects: Vec<Rect>,
    /// The coverage the result applies to; a result is dropped once the pane
    /// no longer shows it.
    pub base: Coverage,
}

/// Sampled rows one reader call reads: a newer request stops a read between
/// bands, and a band's scratch stays small. A stepped RAW band reads the
/// scratch blocks its rows touch, so a shorter band also bounds the wait
/// for a read that is going to be abandoned.
const READ_BAND_ROWS: u32 = 32;

/// [`READ_BAND_ROWS`] for a backdrop read, which a newer exact request cannot
/// stop inside a band: a cold stepped RAW band of 32 rows took 41-70 ms. A
/// band bounds how soon a superseded backdrop stops, not how long an exact
/// read waits: the backdrop has its own thread.
const BACKDROP_BAND_ROWS: u32 = 8;

/// The most source rows a backdrop band covers, one sampled row at least. A
/// stepped RAW band reads the scratch blocks its rows span, so a coarse step
/// shortens the band to keep a superseded backdrop's remaining wait where
/// [`BACKDROP_BAND_ROWS`] puts it at a fine step.
const BACKDROP_BAND_SOURCE_ROWS: u32 = 32;

/// How many texels the `step` lattice of `rect` holds.
fn lattice_len(rect: Rect, step: NonZeroU32) -> usize {
    rect.width.div_ceil(step.get()) as usize * rect.height.div_ceil(step.get()) as usize
}

/// What besides `src`/`step` a pane's content depends on: the edit session's
/// generation and the composite overlay. Equal states draw equal pixels.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EditState {
    pub generation: Option<u64>,
    pub overlay: Option<OverlayDraw>,
}

impl PaneJob {
    /// The source rects the job reads, in buffer order: its patch's, or the
    /// whole draw.
    fn rects(&self) -> std::borrow::Cow<'_, [Rect]> {
        match &self.patch {
            Some(patch) => std::borrow::Cow::Borrowed(&patch.rects),
            None => {
                let (x, y, width, height) = self.draw.src;
                std::borrow::Cow::Owned(vec![Rect::new(x, y, width, height)])
            }
        }
    }

    /// Reads every rect of the job through `reader` into `out`, one run per
    /// rect, `per_texel` values a texel, in bands of [`READ_BAND_ROWS`]
    /// sampled rows (a backdrop's band is [`BACKDROP_BAND_ROWS`] rows, or fewer
    /// when that covers over [`BACKDROP_BAND_SOURCE_ROWS`] source rows).
    /// `keep_going` is asked before each band; once it answers `false` the
    /// read stops with [`PaneReadError::Abandoned`].
    fn read_runs(
        &self,
        reader: &dyn PaneReader,
        per_texel: usize,
        out: &mut [u16],
        keep_going: &dyn Fn() -> bool,
    ) -> Result<(), PaneReadError> {
        let step = self.draw.step;
        let band_rows = if self.backdrop {
            (BACKDROP_BAND_SOURCE_ROWS / step.get()).clamp(1, BACKDROP_BAND_ROWS)
        } else {
            READ_BAND_ROWS
        };
        let mut rest = out;
        for &rect in self.rects().iter() {
            if !self.backdrop {
                reader.advise_ahead(rect);
            }
            let (run, tail) = rest.split_at_mut(lattice_len(rect, step) * per_texel);
            let row_len = rect.width.div_ceil(step.get()) as usize * per_texel;
            let rows = rect.height.div_ceil(step.get());
            for first in (0..rows).step_by(band_rows as usize) {
                if !keep_going() {
                    return Err(PaneReadError::Abandoned);
                }
                let count = band_rows.min(rows - first);
                let above = first * step.get();
                let band = Rect {
                    y: rect.y + above,
                    height: (count * step.get()).min(rect.height - above),
                    ..rect
                };
                let at = first as usize * row_len;
                reader.read_step_into(band, step, &mut run[at..at + count as usize * row_len])?;
            }
            rest = tail;
        }
        Ok(())
    }

    fn texels(&self) -> usize {
        self.rects()
            .iter()
            .map(|&rect| lattice_len(rect, self.draw.step))
            .sum()
    }

    /// Sizes `samples` to the job's texels and reads the job's source into it,
    /// stopping when `keep_going` answers `false` between bands.
    pub(crate) fn read_into(
        &self,
        samples: &mut Vec<u16>,
        keep_going: &dyn Fn() -> bool,
    ) -> Result<(), PaneReadError> {
        let per_texel = self.reader.samples_per_pixel() as usize;
        let out = grow_scratch(samples, self.texels() * per_texel);
        self.read_runs(&*self.reader, per_texel, out, keep_going)
    }

    /// The focus peaking source the job draws, if it draws one.
    fn peaking(&self) -> Option<&SharedPeaking> {
        self.state.overlay.as_ref()?.peaking.as_ref()
    }

    /// Whether the job's result carries overlay colours: an overlay with a
    /// source to colour from.
    pub(crate) fn overlaid(&self) -> bool {
        self.state.overlay.is_some() && (self.peaking().is_some() || self.indices.is_some())
    }

    /// Sizes `indices` to the job's texels and reads the overlay's source
    /// into it, the focus peaking weights or else the sealed Z-Map; empties
    /// it when the job carries neither.
    pub(crate) fn read_sealed_indices(
        &self,
        indices: &mut Vec<u16>,
        keep_going: &dyn Fn() -> bool,
    ) -> Result<(), PaneReadError> {
        let reader: &dyn PaneReader = match (self.peaking(), &self.indices) {
            (Some(peaking), _) => &peaking.map.weights,
            (None, Some(zmap)) => &**zmap,
            (None, None) => {
                indices.clear();
                return Ok(());
            }
        };
        let out = grow_scratch(indices, self.texels());
        self.read_runs(reader, 1, out, keep_going)
    }

    /// The overlay's colour and weight per texel over `indices`, read for
    /// this job's view; both empty without an overlay or a source, and the
    /// weights empty for the Z-Map's colours.
    pub(crate) fn overlay_colors(&self, indices: &[u16]) -> (Vec<[u8; 3]>, Vec<u8>) {
        if let Some(peaking) = self.peaking() {
            let weights: Vec<u8> = indices
                .iter()
                .take(self.texels())
                .map(|&weight| weight.min(255) as u8)
                .collect();
            return (vec![peaking.tint; weights.len()], weights);
        }
        let (Some(overlay), Some(zmap)) = (&self.state.overlay, &self.indices) else {
            return Default::default();
        };
        let mut colors = Vec::new();
        let mut at = 0;
        for &rect in self.rects().iter() {
            let len = lattice_len(rect, self.draw.step);
            let Some(run) = indices.get(at..at + len) else {
                return Default::default();
            };
            let part = overlay.colors(zmap.info(), rect, self.draw.step, run);
            if colors.is_empty() {
                colors = part;
            } else {
                colors.extend(part);
            }
            at += len;
        }
        (colors, Vec::new())
    }
}

/// A [`PaneJob`] with its samples read.
pub struct Prepared {
    pub job: PaneJob,
    pub samples: Vec<u16>,
    /// The sealed Z-Map over the same texels; empty when the job has none.
    pub indices: Vec<u16>,
    /// The overlay's colour per texel; empty when the job has no overlay.
    pub colors: Vec<[u8; 3]>,
    /// The overlay's alpha weight per texel; empty for a uniform alpha.
    pub weights: Vec<u8>,
}

/// Accepts only stamps above the newest one it has seen or been reset to,
/// so a result issued before a newer publish or a reset is refused whatever
/// order results arrive in.
#[derive(Debug, Default, Clone, Copy)]
pub struct StampFloor(u64);

impl StampFloor {
    /// Whether `stamp` is above the floor; raises the floor to it if so.
    pub fn accept(&mut self, stamp: u64) -> bool {
        let fresh = stamp > self.0;
        if fresh {
            self.0 = stamp;
        }
        fresh
    }

    /// Refuses every stamp up to and including `stamp`.
    pub fn reset(&mut self, stamp: u64) {
        self.0 = self.0.max(stamp);
    }
}

/// Buffers kept for reuse: one active request's worth plus the completed
/// slot's, two panes each plus the composite's sealed indices.
const POOLED_BUFFERS: usize = 6;

#[derive(Default)]
struct PreparerState {
    pending: Option<Vec<PaneJob>>,
    /// Backdrop reads, served by their own thread and only while no exact
    /// request is pending or being read.
    pending_backdrop: Vec<PaneJob>,
    /// An exact read is running: set when the worker takes `pending`, cleared
    /// under the lock that stores its result.
    reading_exact: bool,
    /// Exact requests the worker has taken so far.
    exact_requests: u64,
    /// The newest exact request's results: one entry per pane read so far,
    /// the earlier request's replaced as soon as a newer one lands its first.
    done: Option<Vec<Prepared>>,
    /// The request `done` holds results of.
    done_request: u64,
    /// Finished backdrop reads, one per pane at most; never replaces `done`.
    done_backdrop: Vec<Prepared>,
    /// Patch reads queued in submit order; the worker serves them before any
    /// exact request.
    patches: VecDeque<PaneJob>,
    /// A patch read is running.
    reading_patch: bool,
    /// Finished patch reads, oldest first; a newer exact request never
    /// displaces them.
    done_patches: Vec<Prepared>,
    /// The stamps of exact frame-pane reads that failed, until taken.
    failed_frame_reads: Vec<u64>,
    pool: Vec<Vec<u16>>,
    shutdown: bool,
    spawned: bool,
}

impl PreparerState {
    fn pool_buffer(&mut self, buffer: Vec<u16>) {
        if self.pool.len() < POOLED_BUFFERS {
            self.pool.push(buffer);
        }
    }

    /// Stores `fresh` for the next [`Preparer::take`]: a patch result joins
    /// the earlier ones; an exact result joins the ones its request already
    /// landed and replaces an older request's; a backdrop result replaces the
    /// same pane's. Returns what it displaced.
    fn park(&mut self, fresh: Prepared, kind: ReadKind, request: u64) -> Vec<Prepared> {
        if kind == ReadKind::Patch {
            self.done_patches.push(fresh);
            return Vec::new();
        }
        if kind == ReadKind::Backdrop {
            let at = self
                .done_backdrop
                .iter()
                .position(|parked| parked.job.pane == fresh.job.pane);
            let stale = at.map(|at| self.done_backdrop.swap_remove(at));
            self.done_backdrop.push(fresh);
            return stale.into_iter().collect();
        }
        let stale = if self.done_request == request {
            Vec::new()
        } else {
            self.done.take().unwrap_or_default()
        };
        self.done_request = request;
        self.done.get_or_insert_default().push(fresh);
        stale
    }
}

/// Which queue a read came from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadKind {
    Patch,
    Exact,
    Backdrop,
}

struct PreparerShared {
    state: Mutex<PreparerState>,
    wakeup: Condvar,
}

impl PreparerShared {
    fn lock(&self) -> MutexGuard<'_, PreparerState> {
        self.state
            .lock()
            .expect("no code panics while holding the preparer lock")
    }
}

/// Reads panes' samples off the calling thread: one active request, one
/// replaceable newest pending request and one completed slot, all bounded.
/// Dropping it stops the worker after its current read without waiting for
/// it and without a wake.
pub struct Preparer {
    shared: Arc<PreparerShared>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Preparer {
    /// `wake` runs on the worker thread each time the completed slot goes
    /// from empty to full.
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            shared: Arc::new(PreparerShared {
                state: Mutex::new(PreparerState::default()),
                wakeup: Condvar::new(),
            }),
            wake: Arc::new(wake),
        }
    }

    /// Replaces the pending request with `jobs`; never blocks on a read. A
    /// running exact or backdrop read stops at its next band.
    pub fn submit(&self, jobs: Vec<PaneJob>) {
        let mut state = self.shared.lock();
        state.pending = Some(jobs);
        self.start_worker(&mut state);
    }

    /// Queues a read of parts of the view. The worker serves patches in
    /// submit order before any exact request, and a newer request replaces
    /// none of them; live patches queued behind one it takes are read as one
    /// (`fold_patches`). Never blocks on a read.
    pub fn submit_patch(&self, job: PaneJob) {
        let mut state = self.shared.lock();
        state.patches.push_back(job);
        self.start_worker(&mut state);
    }

    /// Queues low-priority backdrop reads: the backdrop thread takes them only
    /// while no exact request is pending or being read, and a blocked backdrop
    /// band never holds an exact read. A job replaces a pending one for the
    /// same pane and leaves the other panes' alone; never blocks on a read.
    pub fn submit_backdrop(&self, jobs: Vec<PaneJob>) {
        let mut state = self.shared.lock();
        for job in jobs {
            state
                .pending_backdrop
                .retain(|queued| queued.pane != job.pane);
            state.pending_backdrop.push(job);
        }
        self.start_worker(&mut state);
    }

    fn start_worker(&self, state: &mut PreparerState) {
        if !state.spawned {
            state.spawned = true;
            for (name, serves) in [
                ("canvas-prepare", Serves::PatchesAndExact),
                ("canvas-backdrop", Serves::Backdrop),
            ] {
                let shared = self.shared.clone();
                let wake = self.wake.clone();
                std::thread::Builder::new()
                    .name(name.into())
                    .spawn(move || prepare_loop(&shared, &*wake, serves))
                    .expect("the OS starts the canvas preparation threads");
            }
        }
        self.shared.wakeup.notify_all();
    }

    /// The patch reads landed since the last call, then the newest exact
    /// request's, then any completed backdrop reads.
    pub fn take(&self) -> Option<Vec<Prepared>> {
        let mut state = self.shared.lock();
        let mut done = std::mem::take(&mut state.done_patches);
        done.append(&mut state.done.take().unwrap_or_default());
        done.append(&mut state.done_backdrop);
        (!done.is_empty()).then_some(done)
    }

    /// The stamps of the exact frame-pane reads that failed since the last
    /// call; the pane they were read for shows nothing for them.
    pub fn take_failed_frame_reads(&self) -> Vec<u64> {
        std::mem::take(&mut self.shared.lock().failed_frame_reads)
    }

    /// Whether no exact work is left: nothing queued, no exact read running
    /// and its result taken, patch reads included. Backdrop reads are
    /// ignored.
    pub fn exact_idle(&self) -> bool {
        let state = self.shared.lock();
        state.pending.is_none()
            && !state.reading_exact
            && state.done.is_none()
            && Self::patches_settled(&state)
    }

    /// Whether no patch read is queued, running or waiting to be taken.
    pub fn patches_idle(&self) -> bool {
        Self::patches_settled(&self.shared.lock())
    }

    fn patches_settled(state: &PreparerState) -> bool {
        state.patches.is_empty() && !state.reading_patch && state.done_patches.is_empty()
    }

    /// Hands consumed buffers back for the next request to read into.
    pub fn recycle(&self, spent: Vec<Prepared>) {
        let mut state = self.shared.lock();
        for prepared in spent {
            state.pool_buffer(prepared.samples);
            if prepared.indices.capacity() > 0 {
                state.pool_buffer(prepared.indices);
            }
        }
    }
}

impl Drop for Preparer {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.wakeup.notify_all();
    }
}

/// The queues a preparer thread serves.
#[derive(Clone, Copy, PartialEq)]
enum Serves {
    PatchesAndExact,
    Backdrop,
}

fn prepare_loop(shared: &PreparerShared, wake: &(dyn Fn() + Send + Sync), serves: Serves) {
    loop {
        let (mut jobs, kind, request, mut buffers) = {
            let mut state = shared.lock();
            let (jobs, kind) = loop {
                if state.shutdown {
                    return;
                }
                if serves == Serves::PatchesAndExact {
                    if let Some(job) = state.patches.pop_front() {
                        state.reading_patch = true;
                        let job = fold_patches(job, &mut state.patches);
                        break (vec![job], ReadKind::Patch);
                    }
                    if let Some(jobs) = state.pending.take() {
                        state.reading_exact = true;
                        state.exact_requests += 1;
                        break (jobs, ReadKind::Exact);
                    }
                } else if state.pending.is_none()
                    && !state.reading_exact
                    && !state.pending_backdrop.is_empty()
                {
                    break (
                        std::mem::take(&mut state.pending_backdrop),
                        ReadKind::Backdrop,
                    );
                }
                state = shared
                    .wakeup
                    .wait(state)
                    .expect("no code panics while holding the preparer lock");
            };
            let wanted: usize = jobs
                .iter()
                .map(|job| 1 + usize::from(job.indices.is_some()))
                .sum();
            let keep = state.pool.len().saturating_sub(wanted);
            let buffers = state.pool.split_off(keep);
            (jobs, kind, state.exact_requests, buffers)
        };
        // A plane maps a file and reads at once; a frame can develop a RAW
        // image for seconds. Planes go first and every result is parked as
        // it lands, so none waits behind a slower pane.
        jobs.sort_by_key(|job| job.pane == Pane::Frame);
        let mut jobs = jobs.into_iter();
        while let Some(job) = jobs.next() {
            let samples = buffers.pop().unwrap_or_default();
            let indices = if job.indices.is_some() {
                buffers.pop().unwrap_or_default()
            } else {
                Vec::new()
            };
            // A newer exact request makes an exact read worthless, and so does
            // one taken after a backdrop read began; a patch read always
            // finishes.
            let keep_going = || {
                let state = shared.lock();
                match kind {
                    ReadKind::Patch => true,
                    ReadKind::Exact => state.pending.is_none(),
                    ReadKind::Backdrop => {
                        state.pending.is_none() && state.exact_requests == request
                    }
                }
            };
            let read = {
                let _scope = read_scope(&job, kind);
                read_job(job, samples, indices, &keep_going)
            };
            let prepared = match read {
                Ok(prepared) => prepared,
                Err(unread) if !unread.abandoned => {
                    if kind == ReadKind::Exact && unread.job.pane == Pane::Frame {
                        shared.lock().failed_frame_reads.push(unread.job.stamp);
                        wake();
                    }
                    continue;
                }
                Err(unread) => {
                    let Unread {
                        job,
                        samples,
                        indices,
                        ..
                    } = *unread;
                    let mut state = shared.lock();
                    state.pool_buffer(samples);
                    if indices.capacity() > 0 {
                        state.pool_buffer(indices);
                    }
                    for unused in buffers.drain(..) {
                        state.pool_buffer(unused);
                    }
                    if kind == ReadKind::Backdrop {
                        for job in std::iter::once(job).chain(jobs.by_ref()) {
                            if !state.pending_backdrop.iter().any(|q| q.pane == job.pane) {
                                state.pending_backdrop.push(job);
                            }
                        }
                    }
                    break;
                }
            };
            let mut state = shared.lock();
            if state.shutdown {
                return;
            }
            let was_empty = state.done.is_none()
                && state.done_backdrop.is_empty()
                && state.done_patches.is_empty();
            let stale = state.park(prepared, kind, request);
            for spent in stale {
                state.pool_buffer(spent.samples);
                if spent.indices.capacity() > 0 {
                    state.pool_buffer(spent.indices);
                }
            }
            drop(state);
            if was_empty {
                wake();
            }
        }
        let mut state = shared.lock();
        match kind {
            ReadKind::Exact => {
                state.reading_exact = false;
                shared.wakeup.notify_all();
            }
            ReadKind::Patch => state.reading_patch = false,
            ReadKind::Backdrop => {}
        }
        if state.shutdown {
            return;
        }
    }
}

/// Whether `next` is a live Composite patch that applies on top of `job`'s:
/// both patch the one view and `next`'s base is the state `job` leaves. A pan
/// strip (a patch whose base view differs from its own) never is.
fn chains_onto(job: &PaneJob, next: &PaneJob) -> bool {
    let live = |job: &PaneJob| {
        job.pane == Pane::Composite
            && !job.backdrop
            && job
                .patch
                .as_ref()
                .is_some_and(|patch| patch.base.0 == job.draw.src)
    };
    live(job)
        && live(next)
        && (next.draw.src, next.draw.step) == (job.draw.src, job.draw.step)
        && next
            .patch
            .as_ref()
            .is_some_and(|patch| patch.base.1 == job.draw.step && patch.base.2 == job.state)
}

/// The smallest rect holding every non-empty rect of `rects`, as a list of
/// none or one. Rects on one step lattice give a rect on it.
fn bounding_rect(rects: impl Iterator<Item = Rect>) -> Vec<Rect> {
    let mut rects = rects.filter(|rect| rect.width > 0 && rect.height > 0);
    let Some(first) = rects.next() else {
        return Vec::new();
    };
    let (x0, y0, x1, y1) = rects.fold(
        (
            first.x,
            first.y,
            first.x + first.width,
            first.y + first.height,
        ),
        |(x0, y0, x1, y1), rect| {
            (
                x0.min(rect.x),
                y0.min(rect.y),
                x1.max(rect.x + rect.width),
                y1.max(rect.y + rect.height),
            )
        },
    );
    vec![Rect::new(x0, y0, x1 - x0, y1 - y0)]
}

/// `job` with the live patches at the front of `queue` that chain onto it
/// folded in: the last one's state and stamp over the first one's base, and
/// one rect around all their rects. Every change between the first base and
/// the last state lies in one of their rects, so the one read puts the pane
/// where the sequence would.
pub(crate) fn fold_patches(mut job: PaneJob, queue: &mut VecDeque<PaneJob>) -> PaneJob {
    while queue.front().is_some_and(|next| chains_onto(&job, next)) {
        let mut next = queue.pop_front().expect("the front was just seen");
        let first = job.patch.take().expect("a chained job is a patch");
        let last = next.patch.take().expect("a chained job is a patch");
        next.patch = Some(Patch {
            rects: bounding_rect(first.rects.into_iter().chain(last.rects)),
            base: first.base,
        });
        job = next;
    }
    job
}

/// The rectangle common to `a` and `b`, or `None` when they do not overlap.
fn rect_intersect(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width).min(b.x + b.width);
    let y1 = (a.y + a.height).min(b.y + b.height);
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
    }
}

/// One resident tile: its samples, and which texels hold an edited pixel.
/// Samples are `f32` on the 16-bit scale for both project kinds: a `u16` value
/// widens and narrows back exactly.
#[derive(Clone)]
struct Tile {
    samples: Vec<f32>,
    filled: Vec<bool>,
}

impl Tile {
    fn empty(tile_size: u32, samples_per_pixel: usize) -> Self {
        let texels = tile_size as usize * tile_size as usize;
        Self {
            samples: vec![0.0; texels * samples_per_pixel],
            filled: vec![false; texels],
        }
    }
}

/// The next cache's first generation; each cache takes `1 << 32` of room.
static NEXT_GENERATION_BASE: AtomicU64 = AtomicU64::new(0);

/// A resident cache of the edited image's samples over a fixed grid of
/// tiles, installed only where a stroke has touched them -- a tile is
/// allocated empty on first install, so a texel no install has covered
/// carries no sample at all ([`overlay_edited`] shows the sealed pixel
/// there). Memory is proportional to the edited area, never to the image.
/// Tiles are shared between clones, subsets and captures, and copied only when
/// one holder installs into a tile another still holds.
#[derive(Clone)]
pub struct ResidentTiles {
    tile_size: u32,
    width: u32,
    height: u32,
    samples_per_pixel: u32,
    tiles: HashMap<(u32, u32), Arc<Tile>>,
    generation: u64,
    /// Every region installed since the last [`Self::take_rendered_regions`],
    /// oldest first: the display patches exactly these.
    rendered_regions: Vec<Rect>,
    /// The generation the latest [`Self::restore`] moved to.
    last_restore: Option<u64>,
}

impl ResidentTiles {
    /// An empty cache over a `width` x `height` map, gridded at `tile_size`.
    pub fn new(tile_size: u32, width: u32, height: u32, samples_per_pixel: u32) -> Self {
        Self {
            tile_size: tile_size.max(1),
            width,
            height,
            samples_per_pixel,
            tiles: HashMap::new(),
            generation: NEXT_GENERATION_BASE.fetch_add(1 << 32, Ordering::Relaxed),
            rendered_regions: Vec::new(),
            last_restore: None,
        }
    }

    /// Bumped once per [`Self::install`], starting from a value no other
    /// cache of this process has used: a generation names one cache's content
    /// at one point, never another's.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Drains the log of every region installed since the last call.
    pub fn take_rendered_regions(&mut self) -> Vec<Rect> {
        std::mem::take(&mut self.rendered_regions)
    }

    /// Whether a [`Self::restore`] logged a region after `generation`: such a
    /// region can hold texels an install filled and the restore unfilled.
    pub(crate) fn restored_after(&self, generation: u64) -> bool {
        self.last_restore.is_some_and(|at| at > generation)
    }

    /// The edited pixel at `(x, y)`, if an install has covered it --
    /// `None` outside every installed region.
    fn pixel_at(&self, x: u32, y: u32) -> Option<&[f32]> {
        let key = (x / self.tile_size, y / self.tile_size);
        let tile = self.tiles.get(&key)?;
        let local_x = (x % self.tile_size) as usize;
        let local_y = (y % self.tile_size) as usize;
        let texel = local_y * self.tile_size as usize + local_x;
        if !*tile.filled.get(texel)? {
            return None;
        }
        let spp = self.samples_per_pixel as usize;
        tile.samples.get(texel * spp..texel * spp + spp)
    }

    /// Every grid tile `region` meets, with its rect inside the map.
    fn grid(&self, region: Rect) -> Vec<((u32, u32), Rect)> {
        let ts = self.tile_size;
        let (x1, y1) = (
            (region.x + region.width - 1) / ts,
            (region.y + region.height - 1) / ts,
        );
        let mut out = Vec::new();
        for ty in region.y / ts..=y1 {
            for tx in region.x / ts..=x1 {
                let rect = Rect::new(
                    tx * ts,
                    ty * ts,
                    ts.min(self.width.saturating_sub(tx * ts)),
                    ts.min(self.height.saturating_sub(ty * ts)),
                );
                out.push(((tx, ty), rect));
            }
        }
        out
    }

    /// The rect of every grid tile any of `regions` meets, each once.
    pub fn tile_rects(&self, regions: &[Rect]) -> Vec<Rect> {
        let mut tiles = std::collections::BTreeMap::new();
        for &region in regions {
            tiles.extend(self.grid(region));
        }
        tiles.into_values().collect()
    }

    /// A cache holding only the tiles `regions` meet, sharing their storage
    /// with this one.
    pub fn subset(&self, regions: &[Rect]) -> Self {
        let mut out = Self::new(
            self.tile_size,
            self.width,
            self.height,
            self.samples_per_pixel,
        );
        for &region in regions {
            for (key, _) in self.grid(region) {
                if let Some(tile) = self.tiles.get(&key) {
                    out.tiles.entry(key).or_insert_with(|| Arc::clone(tile));
                }
            }
        }
        out
    }

    /// Takes each tile `region` meets from `from` -- empty where `from`
    /// holds none -- unless this cache already holds it, so the first call
    /// per tile fixes what that tile looked like. A tile `from` holds is
    /// shared, not copied; the tiles it lacks share one empty tile.
    pub fn capture(&mut self, from: &Self, region: Rect) {
        let (ts, spp) = (self.tile_size, self.samples_per_pixel as usize);
        let mut empty = None;
        for (key, _) in self.grid(region) {
            self.tiles.entry(key).or_insert_with(|| {
                from.tiles.get(&key).map_or_else(
                    || Arc::clone(empty.get_or_insert_with(|| Arc::new(Tile::empty(ts, spp)))),
                    Arc::clone,
                )
            });
        }
    }

    #[cfg(feature = "test-hooks")]
    /// Whether every tile this cache holds is the very allocation `other`
    /// holds under the same key, not a copy of it.
    pub fn shares_tiles_with(&self, other: &Self) -> bool {
        self.tiles
            .iter()
            .all(|(key, tile)| other.tiles.get(key).is_some_and(|t| Arc::ptr_eq(tile, t)))
    }

    /// Drops every tile.
    pub fn clear(&mut self) {
        self.tiles.clear();
    }

    /// Puts back every tile `image` holds, samples and filled texels as they
    /// were captured, sharing its storage; an empty tile leaves no texel
    /// filled. Returns the tiles it replaced under the same keys, empty where
    /// this cache held none, so restoring them undoes this call. Bumps
    /// [`Self::generation`] once and logs `region` like [`Self::install`],
    /// which `restored_after` then reports.
    pub fn restore(&mut self, image: &Self, region: Rect) -> Self {
        let (ts, spp) = (self.tile_size, self.samples_per_pixel as usize);
        let mut replaced = Self::new(ts, self.width, self.height, self.samples_per_pixel);
        let mut empty = None;
        for (&key, tile) in &image.tiles {
            let old = self.tiles.insert(key, Arc::clone(tile)).unwrap_or_else(|| {
                Arc::clone(empty.get_or_insert_with(|| Arc::new(Tile::empty(ts, spp))))
            });
            replaced.tiles.insert(key, old);
        }
        self.generation += 1;
        self.last_restore = Some(self.generation);
        self.rendered_regions.push(region);
        replaced
    }

    /// The bytes the tiles held would take each at full size, whether or not
    /// another cache shares them.
    pub fn retained_bytes(&self) -> u64 {
        let texels = u64::from(self.tile_size) * u64::from(self.tile_size);
        let tile = texels * u64::from(self.samples_per_pixel) * 4 + texels;
        self.tiles.len() as u64 * tile
    }

    /// Copies the filled texels inside `region` onto `out`, `region`'s own
    /// row-major samples, narrowed to `S`, and leaves every other texel as it
    /// is.
    pub fn overlay_into<S: Sample>(&self, region: Rect, out: &mut [S]) {
        let (ts, spp) = (self.tile_size as usize, self.samples_per_pixel as usize);
        for (key, tile_rect) in self.grid(region) {
            let (Some(tile), Some(part)) =
                (self.tiles.get(&key), rect_intersect(region, tile_rect))
            else {
                continue;
            };
            for y in part.y..part.y + part.height {
                for x in part.x..part.x + part.width {
                    let local = (y - tile_rect.y) as usize * ts + (x - tile_rect.x) as usize;
                    if !tile.filled[local] {
                        continue;
                    }
                    let at = ((y - region.y) as usize * region.width as usize
                        + (x - region.x) as usize)
                        * spp;
                    for (dst, &src) in out[at..at + spp]
                        .iter_mut()
                        .zip(&tile.samples[local * spp..(local + 1) * spp])
                    {
                        *dst = S::narrow(src);
                    }
                }
            }
        }
    }

    /// Splices `samples` -- `region`'s edited composite, row-major --
    /// into every grid tile `region` meets, allocating a tile empty on first
    /// touch and marking the texels filled; a tile another cache still shares
    /// is copied first, so that cache keeps its samples. Bumps
    /// [`Self::generation`] once and logs `region`, regardless of how many
    /// tiles it spans.
    pub fn install<S: Sample>(&mut self, region: Rect, samples: &[S]) {
        let ts = self.tile_size;
        let spp = self.samples_per_pixel as usize;
        for (key, tile_rect) in self.grid(region) {
            let Some(part) = rect_intersect(region, tile_rect) else {
                continue;
            };
            let tile = Arc::make_mut(
                self.tiles
                    .entry(key)
                    .or_insert_with(|| Arc::new(Tile::empty(ts, spp))),
            );
            let local_x0 = (part.x - tile_rect.x) as usize;
            let local_y0 = (part.y - tile_rect.y) as usize;
            let row_len = part.width as usize;
            for row in 0..part.height as usize {
                let src_row = (part.y - region.y) as usize + row;
                let src = (src_row * region.width as usize + (part.x - region.x) as usize) * spp;
                let texel = (local_y0 + row) * ts as usize + local_x0;
                for (dst, &sample) in tile.samples[texel * spp..(texel + row_len) * spp]
                    .iter_mut()
                    .zip(&samples[src..src + row_len * spp])
                {
                    *dst = sample.widen();
                }
                tile.filled[texel..texel + row_len].fill(true);
            }
        }
        self.generation += 1;
        self.rendered_regions.push(region);
    }
}

/// The renderer's view of an open edit session: the resident cache of
/// edited composite samples.
#[derive(Clone, Copy)]
pub struct EditedView<'a> {
    pub tiles: &'a ResidentTiles,
}

/// The `Composite` pane's overlay draw parameters: the colour table, the
/// strokes drawn over the stored Z-Map's colours and the alpha
/// `display::overlay_cpu` blends with.
#[derive(Debug, Clone)]
pub struct OverlayDraw {
    pub table: Vec<[u8; 3]>,
    pub ops: Arc<[Op]>,
    /// The colour of each checkpoint a stroke in `ops` was painted from,
    /// by checkpoint key; a stroke whose checkpoint is not here is skipped.
    pub checkpoint_colors: Arc<BTreeMap<String, [u8; 3]>>,
    pub alpha: u8,
    /// The readers that tell where a Lighten or Darken stroke acts; `None`
    /// until they are open.
    pub origin: Option<SharedOrigin>,
    /// The checkpoint renders a Lighten or Darken stroke from a checkpoint
    /// compares against; a checkpoint missing here leaves its strokes showing
    /// what lies beneath.
    pub checkpoint_sources: SharedCheckpointSources,
    /// What `ops` was built from; not part of equality.
    pub ops_key: OpsKey,
    /// Set for focus peaking, which colours from its own map in place of the
    /// Z-Map, `table` and `ops`.
    pub peaking: Option<SharedPeaking>,
}

/// A focus peaking map in its own scratch directory, which goes with it.
pub struct PeakingFile {
    /// One 16-bit sample per composite pixel: the pixel's alpha weight,
    /// `0..=255`. Declared first, so the file is unmapped before its
    /// directory is removed.
    pub(crate) weights: TiffStack,
    pub(crate) _scratch: ScratchDir,
}

pub(crate) struct PeakingFailed(pub(crate) String);

impl From<SharpAreasError> for PeakingFailed {
    fn from(error: SharpAreasError) -> Self {
        Self(error.to_string())
    }
}

/// Writes the focus peaking weights of `composite`, from its sharpness map on
/// its own scale, into a scratch file under `dir` and maps it.
pub(crate) fn peaking_map<B: SharpnessBackend>(
    composite: &Path,
    dir: &Path,
    control: &JobControl,
    backend: Option<&B>,
) -> Result<PeakingFile, PeakingFailed> {
    let backend = backend.map(|backend| backend as &dyn SharpnessBackend);
    let failed = |error: &dyn std::fmt::Display| PeakingFailed(error.to_string());
    // The staged reader takes a float composite as well as a 16-bit one.
    let reader = &TiffStack::open_staged(composite).map_err(|err| failed(&err))?;
    let (extent, spp) = (reader.dimensions(), reader.header(0).samples_per_pixel);
    let scale = stack_sharpness_scale_with_backend(
        reader,
        1,
        extent,
        spp,
        DEFAULT_TILE_SIZE,
        control,
        backend,
    )?
    .value;
    let scratch = ScratchDir::create_in(dir).map_err(|err| failed(&err))?;
    let path = scratch.path().join("weights.tif");
    let writer = Mutex::new(
        TiffWriter::create(
            &path,
            TiffSpec {
                width: extent.0,
                height: extent.1,
                samples_per_pixel: 1,
                description: None,
            },
        )
        .map_err(|err| failed(&err))?,
    );
    sharpness_maps_on_workers(
        reader,
        1,
        extent,
        spp,
        scale,
        DEFAULT_TILE_SIZE,
        control,
        backend,
        |_, tile, map: &[f32]| {
            let weights: Vec<u16> = map.iter().map(|&v| peaking_weight(v).into()).collect();
            writer
                .lock()
                .expect("no thread panics while it writes a map tile")
                .write_tile(tile, &weights)
                .map_err(|err| failed(&err))
        },
    )?;
    writer
        .into_inner()
        .expect("no thread panics while it writes a map tile")
        .finish()
        .map_err(|err| failed(&err))?;
    let weights = TiffStack::open_files(std::slice::from_ref(&path)).map_err(|err| failed(&err))?;
    Ok(PeakingFile {
        weights,
        _scratch: scratch,
    })
}

/// A focus peaking source, its map compared by identity.
#[derive(Clone)]
pub struct SharedPeaking {
    pub map: Arc<PeakingFile>,
    pub tint: [u8; 3],
}

impl PartialEq for SharedPeaking {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.map, &other.map) && self.tint == other.tint
    }
}

impl std::fmt::Debug for SharedPeaking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedPeaking")
    }
}

/// What an overlay draw's op list was built from, so that two draws are told
/// apart without walking their ops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OpsKey {
    /// One value per build of the ops listed before the dragged stroke; never
    /// shared between two builds.
    pub base: u64,
    /// The dragged stroke's id and the length of its path so far.
    pub live: Option<(u64, usize)>,
    /// The dragged stroke that landed as the last op, when landing it was the
    /// only change to the list since the build it was dragged over.
    pub landed: Option<LandedStroke>,
}

/// A dragged stroke that landed as the last op of a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LandedStroke {
    /// The [`OpsKey::base`] it was dragged over.
    pub from: u64,
    pub id: u64,
    /// The length of its path when it landed.
    pub len: usize,
}

/// Draws are equal when they draw the same pixels: the op list and the
/// checkpoint colours are shared (or both empty), the rest equal by value.
impl PartialEq for OverlayDraw {
    fn eq(&self, other: &Self) -> bool {
        (Arc::ptr_eq(&self.ops, &other.ops) || (self.ops.is_empty() && other.ops.is_empty()))
            && (Arc::ptr_eq(&self.checkpoint_colors, &other.checkpoint_colors)
                || (self.checkpoint_colors.is_empty() && other.checkpoint_colors.is_empty()))
            && self.table == other.table
            && self.alpha == other.alpha
            && self.origin == other.origin
            && self.checkpoint_sources == other.checkpoint_sources
            && self.peaking == other.peaking
    }
}

/// The tab's checkpoint renders, compared by key and render identity so that
/// a render's arrival changes the draw.
#[derive(Clone, Default)]
pub struct SharedCheckpointSources(pub HashMap<String, Arc<crate::job::CheckpointSource>>);

impl PartialEq for SharedCheckpointSources {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len()
            && self.0.iter().all(|(id, source)| {
                other
                    .0
                    .get(id)
                    .is_some_and(|theirs| Arc::ptr_eq(source, theirs))
            })
    }
}

impl std::fmt::Debug for SharedCheckpointSources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

/// The tab's open origin readers, compared by identity so that their arrival
/// changes the draw.
#[derive(Clone)]
pub struct SharedOrigin(pub Arc<crate::job::OriginReaders>);

impl PartialEq for SharedOrigin {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl std::fmt::Debug for SharedOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedOrigin")
    }
}

impl OverlayDraw {
    /// The overlay's own palette table for `sources` frames, with nothing
    /// soloed, no strokes and `opacity`'s (`0.0..=1.0`) alpha.
    pub fn for_opacity(sources: u32, opacity: f32) -> Self {
        Self {
            table: overlay_table(sources, None),
            ops: Arc::from([]),
            checkpoint_colors: Arc::default(),
            alpha: alpha_from_opacity(opacity),
            origin: None,
            checkpoint_sources: SharedCheckpointSources::default(),
            ops_key: OpsKey::default(),
            peaking: None,
        }
    }

    /// Whether this draw is `earlier` with the dragged stroke begun, its path
    /// grown or the stroke landed on at least the path `earlier` drew, and
    /// nothing else changed. A landed stroke is the dragged one: same source,
    /// mode, opacity, radius and path, so it draws the same pixels.
    pub fn extends(&self, earlier: &Self) -> bool {
        let (now, was) = (&self.ops_key, &earlier.ops_key);
        let grown = match (now.live, was.live) {
            (Some(_), None) => now.base == was.base,
            (Some((id, len)), Some((was_id, before))) => {
                now.base == was.base && id == was_id && len > before
            }
            (None, Some((was_id, before))) => now.landed.is_some_and(|landed| {
                landed.from == was.base && landed.id == was_id && landed.len >= before
            }),
            (None, None) => false,
        };
        grown
            && self.table == earlier.table
            && self.alpha == earlier.alpha
            && self.origin == earlier.origin
            && self.checkpoint_sources == earlier.checkpoint_sources
            && self.peaking == earlier.peaking
    }

    /// Whether this draw is `earlier` with its dragged stroke landed on the
    /// path `earlier` drew: the same pixels under a new op list.
    pub fn lands_exactly_on(&self, earlier: &Self) -> bool {
        self.extends(earlier)
            && self.ops_key.landed.map(|landed| landed.len)
                == earlier.ops_key.live.map(|(_, len)| len)
    }

    /// The colour of each texel of the `step` lattice of `rect`, from its
    /// stored Z-Map index in `indices`. A Lighten or Darken stroke shows its
    /// source only where the readers say it acts, against the checkpoint's
    /// render in `checkpoint_sources` for a checkpoint source; without the
    /// readers or a render, or when a read fails, the stored colour stays. A
    /// stroke painted from a checkpoint shows that checkpoint's colour from
    /// `checkpoint_colors`.
    pub fn colors(
        &self,
        info: ZMapInfo,
        rect: Rect,
        step: NonZeroU32,
        indices: &[u16],
    ) -> Vec<[u8; 3]> {
        let conditions = self
            .origin
            .as_ref()
            .filter(|_| needs_mode_conditions(&self.ops, info, rect))
            .and_then(|origin| {
                origin
                    .0
                    .conditions(&self.ops, info, rect, step, &self.checkpoint_sources.0)
                    .inspect_err(|error| {
                        tracing::warn!(%error, "the overlay's stroke conditions could not be read");
                    })
                    .ok()
            })
            .unwrap_or_default();
        let mut colors = vec![[0u8; 3]; indices.len()];
        overlay_colors(
            &self.ops,
            info,
            rect,
            step,
            &conditions,
            &self.table,
            &|id| self.checkpoint_colors.get(id).copied(),
            indices,
            &mut colors,
        );
        colors
    }
}

/// The trace span of one preparer read: the pane's read kind with the step
/// and the texel count; none for a patch read.
fn read_scope(job: &PaneJob, kind: ReadKind) -> Option<MeasurementScope> {
    let name = match (kind, job.pane) {
        (ReadKind::Patch, _) => return None,
        (ReadKind::Backdrop, _) => "gui_canvas_backdrop_read",
        (ReadKind::Exact, Pane::Frame) => "gui_canvas_frame_read",
        (ReadKind::Exact, Pane::Composite) => "gui_canvas_composite_read",
    };
    let step = u64::from(job.draw.step.get());
    Some(measurement_scope_with_fields(
        name,
        step,
        step,
        job.texels() as u64,
        0,
        false,
        0,
    ))
}

/// A job [`read_job`] gave no result for, with its buffers back. `abandoned`
/// says the read stopped between bands and the job can be read again;
/// otherwise the read failed.
pub(crate) struct Unread {
    job: PaneJob,
    samples: Vec<u16>,
    indices: Vec<u16>,
    abandoned: bool,
}

impl std::fmt::Debug for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Unread")
            .field("pane", &self.job.pane)
            .field("abandoned", &self.abandoned)
            .finish_non_exhaustive()
    }
}

/// Reads `job` into `samples` and `indices`; `keep_going` is asked before
/// every band of the read.
pub(crate) fn read_job(
    job: PaneJob,
    mut samples: Vec<u16>,
    mut indices: Vec<u16>,
    keep_going: &dyn Fn() -> bool,
) -> Result<Prepared, Box<Unread>> {
    match job
        .read_into(&mut samples, keep_going)
        .and_then(|()| job.read_sealed_indices(&mut indices, keep_going))
    {
        Ok(()) => {
            let (colors, weights) = {
                let _scope = job
                    .patch
                    .is_some()
                    .then(|| measurement_scope("gui_patch_overlay_colors"));
                job.overlay_colors(&indices)
            };
            Ok(Prepared {
                job,
                samples,
                indices,
                colors,
                weights,
            })
        }
        Err(error) => {
            let abandoned = matches!(error, PaneReadError::Abandoned);
            if !abandoned {
                tracing::warn!(%error, pane = ?job.pane, "pane read failed");
            }
            Err(Box::new(Unread {
                job,
                samples,
                indices,
                abandoned,
            }))
        }
    }
}

/// Overlays `samples` (already the sealed composite, decimated over `rect`
/// at `step`) with `tiles`' edited pixel at every texel it holds one for --
/// left as the sealed pixel everywhere else. An edited texel narrows to 16
/// bits as the sealed composite's own read does: through `clip` when the
/// document has one and the texel is RGB, else sample by sample with
/// [`u16::narrow`].
pub fn overlay_edited(
    samples: &mut [u16],
    rect: Rect,
    step: NonZeroU32,
    samples_per_pixel: u32,
    tiles: &ResidentTiles,
    clip: Option<&HighlightClip>,
) {
    let step = step.get();
    let spp = samples_per_pixel as usize;
    let out_w = rect.width.div_ceil(step);
    let mut oy = 0u32;
    let mut sy = rect.y;
    while sy < rect.y + rect.height {
        let mut ox = 0u32;
        let mut sx = rect.x;
        while sx < rect.x + rect.width {
            let t = (oy * out_w + ox) as usize;
            if let Some(pixel) = tiles.pixel_at(sx, sy) {
                let texel = &mut samples[t * spp..t * spp + spp];
                match (clip, pixel) {
                    (Some(clip), &[r, g, b]) => texel.copy_from_slice(&clip.narrow([r, g, b])),
                    _ => {
                        for (dst, &src) in texel.iter_mut().zip(pixel) {
                            *dst = u16::narrow(src);
                        }
                    }
                }
            }
            ox += 1;
            sx += step;
        }
        oy += 1;
        sy += step;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Seven flat 16 x 16 JPEGs in a fresh directory, removed with the guard.
    fn jpeg_list() -> (tempfile::TempDir, Vec<PathBuf>) {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let list = (0..7u8)
            .map(|i| {
                let mut bytes = Vec::new();
                jpeg_encoder::Encoder::new(&mut bytes, 90)
                    .encode(&[i * 30; 16 * 16 * 3], 16, 16, jpeg_encoder::ColorType::Rgb)
                    .expect("frame encodes");
                let path = dir.path().join(format!("{i}.jpg"));
                std::fs::write(&path, bytes).expect("frame file");
                path
            })
            .collect();
        (dir, list)
    }

    /// A source with the list set and its frame 3 open.
    fn open_at_three(list: &[PathBuf]) -> FrameSource {
        let mut frame = FrameSource::default();
        frame.set_stack(list);
        frame
            .set(&list[3], None, HostBudget::explicit(1 << 30))
            .expect("a listed frame opens");
        frame
    }

    /// The frames decoded when the warm-up asked to stop after `allowed`
    /// checks.
    fn resident_after(allowed: usize) -> Vec<usize> {
        let (_dir, list) = jpeg_list();
        let frame = open_at_three(&list);
        let open = frame.open.as_ref().expect("a frame is open");
        let asked = AtomicUsize::new(0);
        warm(&*open.reader, open.index, &[4, 2, 5, 1], || {
            asked.fetch_add(1, Ordering::Relaxed) >= allowed
        });
        frame.resident_frames().expect("a stack is open")
    }

    /// The frames the stack holds once the warm-up `warm_job` hands out for
    /// frame 3 has run after `switch`.
    fn resident_after_switch(switch: impl FnOnce(&mut FrameSource, &[PathBuf])) -> Vec<usize> {
        let (_dir, list) = jpeg_list();
        let mut frame = open_at_three(&list);
        let Stack::Open(stack) = &frame.stack else {
            panic!("the list opens as a stack");
        };
        let stack = Arc::clone(stack);
        let job = frame.warm_job().expect("a stack frame has neighbours");
        switch(&mut frame, &list);
        job();
        stack.resident_frames()
    }

    #[test]
    fn peaking_map_reads_a_float_composite() {
        let reference =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-64/reference.tif");
        let source = TiffStack::open_staged(&reference).expect("the fixture reference opens");
        let (width, height) = source.dimensions();
        let samples_per_pixel = source.header(0).samples_per_pixel;
        let rect = Rect::new(0, 0, width, height);
        let pixels = (width * height) as usize;
        let mut samples = vec![0f32; pixels * samples_per_pixel as usize];
        source
            .read_tile_f32_into(0, rect, &mut samples)
            .expect("the reference reads");

        let dir = tempfile::tempdir().expect("a temporary directory");
        let composite = dir.path().join("composite.tif");
        let mut writer = TiffWriter::create_as(
            &composite,
            TiffSpec {
                width,
                height,
                samples_per_pixel,
                description: None,
            },
            focusforge_core::tile::SampleFormat::F32,
        )
        .expect("the float copy is created");
        writer.write_tile(rect, &samples).expect("it is written");
        writer.finish().expect("it is sealed");

        let map = peaking_map(
            &composite,
            dir.path(),
            &JobControl::new(),
            None::<&focusforge_gpu::harness::LazySharpnessBackend>,
        )
        .unwrap_or_else(|failed| panic!("a float composite has a map: {}", failed.0));
        assert_eq!(map.weights.dimensions(), (width, height));
        let mut weights = vec![0u16; pixels];
        map.weights
            .read_tile_into(0, rect, &mut weights)
            .expect("the map reads");
        assert!(weights.iter().any(|&w| w > 0));
    }

    #[test]
    fn a_warm_up_stops_when_told_to() {
        assert_eq!(resident_after(0), Vec::<usize>::new());
        // One neighbour decodes, and the shown frame is read again after it.
        assert_eq!(resident_after(1), vec![3, 4]);
        assert_eq!(resident_after(4), vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_warm_up_runs_to_the_end_without_a_switch() {
        assert_eq!(resident_after_switch(|_, _| {}), vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_frame_switch_stops_the_warm_up_in_flight() {
        let resident = resident_after_switch(|frame, list| {
            frame
                .set(&list[5], None, HostBudget::explicit(1 << 30))
                .expect("a listed frame opens");
        });
        assert_eq!(resident, Vec::<usize>::new());
    }

    #[test]
    fn a_list_change_stops_the_warm_up_in_flight() {
        let resident = resident_after_switch(|frame, list| frame.set_stack(&list[..6]));
        assert_eq!(resident, Vec::<usize>::new());
    }

    /// What a [`Recorder`] saw, in order.
    #[derive(Debug, PartialEq)]
    enum Seen {
        Advised(Vec<usize>, Rect),
        Read,
    }

    /// A reader that serves what `inner` does and records the advice it gets
    /// and that a read began.
    struct Recorder {
        inner: Arc<dyn FrameReader>,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl TileReader for Recorder {
        fn read_plain(
            &self,
            frame: usize,
            rect: Rect,
            out: &mut [u16],
        ) -> Result<(), AlgorithmError> {
            self.seen.lock().unwrap().push(Seen::Read);
            self.inner
                .read(ReadReq::plain(frame, rect), out.into())
                .map(drop)
        }
    }

    impl FrameReader for Recorder {
        fn len(&self) -> usize {
            self.inner.len()
        }

        fn dimensions(&self) -> (u32, u32) {
            self.inner.dimensions()
        }

        fn frame(&self, index: usize) -> &focusforge_core::io::FrameDesc {
            self.inner.frame(index)
        }

        fn advise_read(&self, frames: &[usize], rect: Rect) {
            self.seen
                .lock()
                .unwrap()
                .push(Seen::Advised(frames.to_vec(), rect));
        }
    }

    #[test]
    fn a_frame_advises_the_frames_ahead_of_the_step() {
        let (_dir, list) = jpeg_list();
        let rect = Rect::new(2, 3, 8, 8);
        let advised = |index: usize, back: bool, view: Option<FrameView>| {
            let mut frame = FrameSource::default();
            frame.set_stack(&list);
            frame
                .set(&list[index], view, HostBudget::explicit(1 << 30))
                .expect("a listed frame opens");
            frame.stepped_back = back;
            let seen = Arc::new(Mutex::new(Vec::new()));
            let open = frame.open.as_mut().expect("a frame is open");
            open.reader = Arc::new(Recorder {
                inner: Arc::clone(&open.reader),
                seen: Arc::clone(&seen),
            });
            let reader = frame.reader(None).expect("a frame is open");
            let mut out = vec![0u16; 8 * 8 * 3];
            reader
                .read_step_into(rect, NonZeroU32::MIN, &mut out)
                .expect("the frame reads");
            assert!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .all(|event| *event == Seen::Read),
                "a band read advises nothing"
            );
            reader.advise_ahead(rect);
            let seen = seen.lock().unwrap();
            seen.iter()
                .filter_map(|event| match event {
                    Seen::Advised(frames, rect) => Some((frames.clone(), *rect)),
                    Seen::Read => None,
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(advised(4, false, None), [(vec![5, 3, 6, 2], rect)]);
        assert_eq!(advised(4, true, None), [(vec![3, 5, 2, 6], rect)]);
        assert_eq!(
            advised(0, false, None),
            [(vec![1, 2], rect)],
            "nothing lies before the start"
        );
        assert_eq!(
            advised(6, false, None),
            [(vec![5, 4], rect)],
            "nothing lies past the end"
        );

        let view = FrameView {
            transform: Transform::identity(),
            gain: focusforge_core::equalize::UNIT_GAIN,
            origin: (4, 5),
            extent: (16, 16),
        };
        let shifted = Rect { x: 6, y: 8, ..rect };
        assert_eq!(
            advised(4, false, Some(view)),
            [(vec![5, 3, 6, 2], shifted)],
            "the advice follows the view's crop origin"
        );
    }

    #[test]
    fn a_rested_view_advises_the_frames_beside_it_once_per_rect() {
        let (_dir, list) = jpeg_list();
        let (first, second) = (Rect::new(2, 3, 8, 8), Rect::new(4, 3, 6, 8));
        let mut frame = FrameSource::default();
        frame.set_stack(&list);
        frame
            .set(&list[4], None, HostBudget::explicit(1 << 30))
            .expect("a listed frame opens");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let open = frame.open.as_mut().expect("a frame is open");
        open.reader = Arc::new(Recorder {
            inner: Arc::clone(&open.reader),
            seen: Arc::clone(&seen),
        });

        let mut advise = |rect| frame.advise_neighbours(rect);
        assert!(advise(first), "a view nothing advised for is advised");
        assert!(!advise(first), "the same view is not advised twice");
        assert!(advise(second), "another view is advised");
        assert!(advise(first), "returning to a view advises it again");

        let advice = |rect| Seen::Advised(vec![5, 3, 6, 2], rect);
        assert_eq!(
            *seen.lock().unwrap(),
            [advice(first), advice(second), advice(first)]
        );

        frame
            .set(&list[3], None, HostBudget::explicit(1 << 30))
            .expect("a listed frame opens");
        assert!(
            frame.advise_neighbours(first),
            "the next frame advises its own neighbours"
        );
    }

    /// Counts the advice and the band reads a job makes through it.
    #[derive(Default)]
    struct Counting {
        advised: Mutex<Vec<Rect>>,
        reads: AtomicUsize,
    }

    impl PaneReader for Counting {
        fn samples_per_pixel(&self) -> u32 {
            1
        }

        fn read_step_into(
            &self,
            _: Rect,
            _: NonZeroU32,
            _: &mut [u16],
        ) -> Result<(), PaneReadError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn advise_ahead(&self, rect: Rect) {
            self.advised.lock().unwrap().push(rect);
        }
    }

    #[test]
    fn a_step_is_advised_once_per_rect_not_per_band() {
        let src = (3, 5, 8, 100);
        let job = |backdrop: bool, patch: Option<Patch>| {
            let reader = Arc::new(Counting::default());
            let job = PaneJob {
                pane: Pane::Frame,
                draw: PaneDraw {
                    src,
                    dst: (0.0, 0.0, 8.0, 100.0),
                    crop: (0.0, 0.0, 8.0, 100.0),
                    pixelated: false,
                    step: NonZeroU32::MIN,
                },
                stamp: 1,
                reader: reader.clone(),
                indices: None,
                state: EditState::default(),
                backdrop,
                patch,
            };
            job.read_into(&mut Vec::new(), &|| true)
                .expect("the job reads");
            reader
        };
        let rect = |y, height| Rect::new(3, y, 8, height);

        let exact = job(false, None);
        assert_eq!(exact.reads.load(Ordering::SeqCst), 4, "four bands");
        assert_eq!(*exact.advised.lock().unwrap(), [rect(5, 100)]);

        assert!(
            job(true, None).advised.lock().unwrap().is_empty(),
            "a backdrop read advises nothing"
        );

        let patch = Patch {
            rects: vec![rect(5, 40), rect(60, 45)],
            base: (src, NonZeroU32::MIN, EditState::default()),
        };
        assert_eq!(
            *job(false, Some(patch)).advised.lock().unwrap(),
            [rect(5, 40), rect(60, 45)],
            "a patch advises each of its rects once"
        );
    }
}
