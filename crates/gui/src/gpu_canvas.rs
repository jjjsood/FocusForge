// SPDX-License-Identifier: GPL-3.0-only

//! The wgpu half of the canvas: texture creation and
//! `slint::Image::try_from`, the only module in the crate naming `wgpu` or
//! `slint::wgpu_30` -- the way `src/bridge.rs` is the only one naming
//! `winit`. `CanvasRenderer` reads pixels
//! tile-shaped off the mmap'd TIFF/Z-Map for whichever rect the viewport is
//! currently showing and re-uploads a *sub*-rect per gesture.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use focusforge_core::timing::{EditSpanFields, measurement_scope, measurement_scope_with_edit};

use focusforge_core::TiffError;
use focusforge_core::io::raw::{HighlightClip, document_clip};
use focusforge_core::io::{FrameError, TiffStack};
use focusforge_core::project::Op;
use focusforge_core::retouch::preview::{
    BRUSH_PREVIEW_STRENGTH_Q16, BrushPreviewGrid, BrushPreviewSpec, brush_preview_bounds,
};
use focusforge_core::retouch::{ModeConditions, needs_mode_conditions, overlay_stroke_colors};
use focusforge_core::tile::{HostBudget, Rect};
use focusforge_core::zmap::ZMapReader;
use focusforge_gpu::device::GpuError;
use focusforge_gpu::display::preview::{BrushPreviewRenderer, plan as plan_brush_preview};
use focusforge_gpu::display::{DisplayRenderer, DisplayTexture};
use slint::wgpu_30::wgpu;

use crate::canvas::{
    ClippedComposite, Coverage, EditState, EditedView, FrameView, OverlayDraw, Pane, PaneJob,
    PaneReader, Patch, StampFloor, TextureSpec,
};
use crate::job::footprint;
use crate::viewport::{ImageSize, PaneDraw};

/// What [`CanvasRenderer::publish_installed`] did with the installs.
pub enum InstallResult {
    /// The Composite now shows this edit generation.
    Shown(u64),
    /// The overlay colours over the installs need reads (a Lighten or Darken
    /// stroke, a patch read in flight, or no retained colours); the result
    /// goes through [`CanvasRenderer::publish_for_generation`].
    Patch(Box<PaneJob>),
}

fn rect_contains(outer: (u32, u32, u32, u32), inner: (u32, u32, u32, u32)) -> bool {
    let end = |pos: u32, len: u32| u64::from(pos) + u64::from(len);
    outer.0 <= inner.0
        && outer.1 <= inner.1
        && end(outer.0, outer.2) >= end(inner.0, inner.2)
        && end(outer.1, outer.3) >= end(inner.1, inner.3)
}

fn visible_draw_fits(source_size: (u32, u32), draw: &PaneDraw) -> bool {
    crate::canvas::draw_rect_fits(source_size, draw.src)
}

/// Which pair of textures answered a brush-preview read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewTier {
    /// The frame and composite panes at the current view.
    Exact,
    /// The two whole-image backdrops.
    Backdrop,
}

/// The samples a brush preview is built from, borrowed from the renderer.
#[derive(Debug, Clone, Copy)]
pub struct PreviewGrids<'a> {
    pub tier: PreviewTier,
    /// The composite's size in pixels.
    pub image_size: (u32, u32),
    pub result: BrushPreviewGrid<'a>,
    pub source: BrushPreviewGrid<'a>,
}

/// One pane's wgpu-owned state: the display texture, the `slint::Image`
/// wrapping it -- re-created only when the texture is (re)allocated
/// (`crate::canvas::needs_realloc`), never every frame: `try_from` takes
/// the texture by value, so the image property is set once at setup and
/// never again -- and the content coverage it was last drawn from, plus the
/// stamp floor that refuses results issued before its content last changed.
#[derive(Default)]
pub struct PaneTexture {
    display_texture: Option<DisplayTexture>,
    spec: Option<TextureSpec>,
    image: Option<slint::Image>,
    coverage: Option<Coverage>,
    /// The source-type samples `coverage` was drawn from (for the composite,
    /// the merged result before any overlay colouring), `retained_spp` per
    /// texel; empty until a publish and dropped with the pane.
    retained: Vec<u16>,
    retained_spp: u32,
    /// The overlay colour of each texel of `coverage` when it was drawn with
    /// the overlay; empty otherwise.
    retained_colors: Vec<[u8; 3]>,
    /// The alpha weight per texel beside `retained_colors`; empty for a
    /// uniform alpha.
    retained_weights: Vec<u8>,
    /// The content last requested for a backdrop texture, so one still in
    /// flight is not requested again; unused by exact textures.
    requested: Option<Coverage>,
    /// Whether the held image shows the previous source: still placed, but
    /// covering no draw and no brush source until the next publish.
    stale: bool,
    floor: StampFloor,
    /// The content a pan read still in flight shows once it lands.
    pending_pan: Option<Coverage>,
}

/// Moves every texel of `grid` (`width` x `height` texels of `spp` samples) by
/// `(dx, dy)` texels; the texels that move in from outside keep their value.
fn shift_texels<T: Copy>(
    grid: &mut [T],
    (width, height): (usize, usize),
    spp: usize,
    (dx, dy): (i64, i64),
) {
    let (kept_width, kept_height) = (
        width - dx.unsigned_abs() as usize,
        height - dy.unsigned_abs() as usize,
    );
    let (from_x, to_x) = ((-dx).max(0) as usize, dx.max(0) as usize);
    let (from_y, to_y) = ((-dy).max(0) as usize, dy.max(0) as usize);
    let row = width * spp;
    let mut copy = |line: usize| {
        let from = (from_y + line) * row + from_x * spp;
        grid.copy_within(
            from..from + kept_width * spp,
            (to_y + line) * row + to_x * spp,
        );
    };
    if dy > 0 {
        (0..kept_height).rev().for_each(&mut copy);
    } else {
        (0..kept_height).for_each(&mut copy);
    }
}

/// Writes `rows`, the texels of `target` at `spp` samples each, into `grid`,
/// which is `width` texels wide.
fn blit_texels<T: Copy>(grid: &mut [T], width: u32, target: Rect, spp: usize, rows: &[T]) {
    let row = target.width as usize * spp;
    for (line, source) in rows.chunks_exact(row).enumerate() {
        let start = ((target.y as usize + line) * width as usize + target.x as usize) * spp;
        grid[start..start + row].copy_from_slice(source);
    }
}

impl PaneTexture {
    /// An empty pane that refuses every stamp up to `stamp`.
    fn fresh(stamp: u64) -> Self {
        let mut pane = Self::default();
        pane.floor.reset(stamp);
        pane
    }

    /// A pane that keeps showing its image while refusing every stamp up to
    /// `stamp`, covering no draw and holding no brush samples.
    fn retire(&mut self, stamp: u64) {
        self.retained.clear();
        self.retained_colors.clear();
        self.retained_weights.clear();
        self.requested = None;
        self.pending_pan = None;
        self.floor.reset(stamp);
        self.stale = true;
    }

    /// A pane whose draw was refused: it keeps showing its image, is read
    /// again, and re-allocates its texture on the next draw, which a refused
    /// texture allocation needs.
    fn refused(&mut self) {
        self.stale = true;
        self.spec = None;
    }

    /// The `slint::Image` to bind to `FFPane::source` -- a default (empty)
    /// image before the first render.
    pub fn image(&self) -> slint::Image {
        self.image.clone().unwrap_or_default()
    }

    /// Whether this pane's retained source rect contains `src` at the same
    /// sampling step and edit state.
    fn covers(&self, src: (u32, u32, u32, u32), step: NonZeroU32, state: &EditState) -> bool {
        !self.stale
            && self
                .coverage
                .as_ref()
                .is_some_and(|(s, t, e)| rect_contains(*s, src) && *t == step && e == state)
    }

    /// Whether this pane covers `src` at `step` and shows `state`, or will
    /// once the patch reads that end in `queued` land, or shows it up to the
    /// dragged stroke's path having grown.
    fn covers_live(
        &self,
        src: (u32, u32, u32, u32),
        step: NonZeroU32,
        state: &EditState,
        queued: Option<&EditState>,
    ) -> bool {
        !self.stale
            && self
                .coverage
                .as_ref()
                .is_some_and(|(shown_src, shown_step, shown)| {
                    let shown = queued.unwrap_or(shown);
                    rect_contains(*shown_src, src)
                        && *shown_step == step
                        && shown.generation == state.generation
                        && match (&shown.overlay, &state.overlay) {
                            (Some(was), Some(now)) => now == was || now.extends(was),
                            (None, None) => queued.is_some(),
                            _ => false,
                        }
                })
    }

    /// Takes `state` as what the pane shows when it is the shown overlay's
    /// dragged stroke landed on the path already drawn: the pixels are the
    /// same, and the next stroke's draw extends this list, not the old one.
    fn adopt_landing(&mut self, state: &EditState) {
        let Some((_, _, shown)) = self.coverage.as_mut() else {
            return;
        };
        if let (Some(was), Some(now)) = (&shown.overlay, &state.overlay)
            && shown.generation == state.generation
            && now.lands_exactly_on(was)
        {
            shown.overlay = state.overlay.clone();
        }
    }

    /// Whether a backdrop read of exactly this content was already issued.
    fn requested(&self, src: (u32, u32, u32, u32), step: NonZeroU32, state: &EditState) -> bool {
        self.requested
            .as_ref()
            .is_some_and(|(s, t, e)| *s == src && *t == step && e == state)
    }

    /// Whether a pan read of this content was already issued.
    fn pan_pending(&self, src: (u32, u32, u32, u32), step: NonZeroU32, state: &EditState) -> bool {
        self.pending_pan
            .as_ref()
            .is_some_and(|(s, t, e)| rect_contains(*s, src) && *t == step && e == state)
    }

    /// The read that brings the texels this pane shows to `draw`: the bands of
    /// `draw` the shown view does not hold. `None` unless the shown texels can
    /// be moved into `draw`: same state, step and texture extent, an origin
    /// that differs by whole texels, and an overlap.
    fn pan_patch(&self, draw: &PaneDraw, state: &EditState) -> Option<Patch> {
        let coverage = self.coverage.as_ref()?;
        let (shown, step, shown_state) = coverage;
        let (width, height) = draw.extent();
        let texture = self.display_texture.as_ref()?;
        if self.stale
            || *step != draw.step
            || shown_state != state
            || (texture.width(), texture.height()) != (width, height)
            || self.retained.len() != width as usize * height as usize * self.retained_spp as usize
        {
            return None;
        }
        let texels = |new: u32, old: u32| {
            let delta = i64::from(new) - i64::from(old);
            (delta % i64::from(step.get()) == 0).then_some(delta / i64::from(step.get()))
        };
        let (dx, dy) = (texels(draw.src.0, shown.0)?, texels(draw.src.1, shown.1)?);
        let (w, h) = (i64::from(width), i64::from(height));
        if (dx == 0 && dy == 0) || dx.abs() >= w || dy.abs() >= h {
            return None;
        }
        // Texel ranges `(x0, x1, y0, y1)` of the new view: the full-width rows a
        // vertical pan exposes, then the columns a horizontal pan exposes beside
        // the rows both views hold.
        let (rows_from, rows_to) = ((-dy).max(0), h - dy.max(0));
        let mut bands = Vec::with_capacity(2);
        if dy != 0 {
            bands.push(if dy > 0 {
                (0, w, h - dy, h)
            } else {
                (0, w, 0, -dy)
            });
        }
        if dx != 0 {
            bands.push(if dx > 0 {
                (w - dx, w, rows_from, rows_to)
            } else {
                (0, -dx, rows_from, rows_to)
            });
        }
        let at = |origin: u32, texel: i64| origin + texel as u32 * step.get();
        let rects = bands
            .into_iter()
            .map(|(x0, x1, y0, y1)| {
                Rect::new(
                    at(draw.src.0, x0),
                    at(draw.src.1, y0),
                    (x1 - x0 - 1) as u32 * step.get() + 1,
                    (y1 - y0 - 1) as u32 * step.get() + 1,
                )
            })
            .collect();
        Some(Patch {
            rects,
            base: coverage.clone(),
        })
    }

    fn mark_covered(&mut self, src: (u32, u32, u32, u32), step: NonZeroU32, state: EditState) {
        self.coverage = Some((src, step, state));
        self.stale = false;
        self.pending_pan = None;
    }

    /// (Re)allocates this pane's texture for `width` x `height` if needed,
    /// importing it as the `slint::Image` [`Self::image`] returns -- the
    /// allocation half [`Self::ensure_and_render`] and
    /// [`Self::ensure_and_render_overlay`] both share. `None` once the
    /// device is known gone, or when a freshly (re)allocated texture's
    /// import fails; the previous image is kept either way.
    fn ensure_texture(
        &mut self,
        device: &wgpu::Device,
        width: u32,
        height: u32,
    ) -> Option<&DisplayTexture> {
        if focusforge_gpu::errors::device_lost() {
            return None;
        }
        let wanted = TextureSpec { width, height };
        if crate::canvas::needs_realloc(self.spec, wanted) {
            let texture = {
                let _scope = measurement_scope("gui_display_texture_allocate");
                DisplayTexture::new(device, width, height)
            };
            let imported = {
                let _scope = measurement_scope("gui_display_texture_import");
                slint::Image::try_from(texture.texture().clone())
            };
            self.apply_import(imported, texture, wanted);
        }
        self.display_texture.as_ref()
    }

    /// The single point where both a (re)allocation and a plain render
    /// happen, so one early return covers both halves of a lost device: no
    /// new `DisplayTexture` and no `render` call once the device is known
    /// gone.
    #[allow(clippy::too_many_arguments)]
    fn ensure_and_render(
        &mut self,
        renderer: &mut DisplayRenderer,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        src: &[u16],
        samples_per_pixel: u32,
    ) -> Result<(), GpuError> {
        let Some(texture) = self.ensure_texture(device, width, height) else {
            return Ok(());
        };
        renderer.render(device, queue, texture, src, samples_per_pixel, 0)
    }

    /// [`Self::ensure_and_render`]'s overlay-blend twin: the composite pane's
    /// own render call when the rainbow overlay is on.
    #[allow(clippy::too_many_arguments)]
    fn ensure_and_render_overlay(
        &mut self,
        renderer: &mut DisplayRenderer,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        composite: &[u16],
        colors: &[[u8; 3]],
        weights: &[u8],
        alpha: u8,
    ) -> Result<(), GpuError> {
        let Some(texture) = self.ensure_texture(device, width, height) else {
            return Ok(());
        };
        renderer.render_overlay(device, queue, texture, composite, colors, weights, alpha)
    }

    /// Keeps the samples this texture is drawn from by swapping them with the
    /// previously retained allocation, which `samples` then holds. `colors`
    /// is the overlay colour per texel, empty for a draw without an overlay.
    fn retain(
        &mut self,
        samples: &mut Vec<u16>,
        samples_per_pixel: u32,
        colors: &[[u8; 3]],
        weights: &[u8],
    ) {
        std::mem::swap(&mut self.retained, samples);
        self.retained_spp = samples_per_pixel;
        self.retained_colors.clear();
        self.retained_colors.extend_from_slice(colors);
        self.retained_weights.clear();
        self.retained_weights.extend_from_slice(weights);
    }

    /// The retained samples as a preview grid over the pane's covered source
    /// rect; `None` before the first publish.
    fn retained_grid(&self) -> Option<BrushPreviewGrid<'_>> {
        let ((x, y, width, height), step, _) = self.coverage.as_ref()?;
        if self.retained.is_empty() {
            return None;
        }
        Some(BrushPreviewGrid {
            rect: Rect::new(*x, *y, *width, *height),
            step: *step,
            samples_per_pixel: self.retained_spp,
            samples: &self.retained,
        })
    }

    /// Applies the outcome of importing a newly (re)allocated texture. On
    /// success the pane's texture, image and spec all advance together; on
    /// failure the previous image is kept and only `wanted` is recorded, so
    /// the same failing size is not retried on the next redraw.
    fn apply_import(
        &mut self,
        imported: Result<slint::Image, slint::wgpu_30::TextureImportError>,
        texture: DisplayTexture,
        wanted: TextureSpec,
    ) {
        match imported {
            Ok(image) => {
                self.image = Some(image);
                self.display_texture = Some(texture);
            }
            Err(e) => {
                tracing::error!(
                    error = %e,
                    width = wanted.width,
                    height = wanted.height,
                    "display texture import failed; keeping the previous frame"
                );
            }
        }
        self.spec = Some(wanted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn golden_plane_files(fixtures: &std::path::Path) -> (PathBuf, PathBuf) {
        let mut composite = None;
        let mut zmap = None;
        for entry in
            std::fs::read_dir(fixtures.join("mantis-512/golden")).expect("golden directory opens")
        {
            let path = entry.expect("golden directory entry reads").path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("tif") {
                continue;
            }
            if ZMapReader::open(&path).is_ok() {
                assert!(zmap.replace(path).is_none(), "one Z-Map golden is required");
            } else {
                assert!(
                    composite.replace(path).is_none(),
                    "one composite golden is required"
                );
            }
        }
        (
            composite.expect("composite golden exists"),
            zmap.expect("Z-Map golden exists"),
        )
    }

    type Shared = &'static focusforge_gpu::device::SharedDevice;

    fn import_failure_keeps_the_previous_image_and_records_the_spec(shared: Shared) {
        let mut pane = PaneTexture::default();
        let texture = DisplayTexture::new(shared.device(), 4, 4);
        let wanted = crate::canvas::TextureSpec {
            width: 4,
            height: 4,
        };

        pane.apply_import(
            Err(slint::wgpu_30::TextureImportError::InvalidFormat),
            texture,
            wanted,
        );

        assert!(
            pane.display_texture.is_none(),
            "a failed import must not store the texture it was given"
        );
        assert_eq!(
            pane.spec,
            Some(wanted),
            "the failing size must still be recorded"
        );
        assert!(
            !crate::canvas::needs_realloc(pane.spec, wanted),
            "the same failing size must not be retried on the next redraw"
        );
    }

    fn lifecycle_keeps_readers_and_rebuilds_gpu_draws(shared: Shared) {
        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        let frame = fixtures.join("mantis-64/frames/00.tif");
        let (composite, zmap) = golden_plane_files(&fixtures);
        let draw = PaneDraw {
            src: (0, 0, 64, 64),
            dst: (0.0, 0.0, 64.0, 64.0),
            crop: (0.0, 0.0, 64.0, 64.0),
            pixelated: false,
            step: NonZeroU32::MIN,
        };

        let mut empty = CanvasRenderer::new();
        assert!(empty.display_renderer.is_none());
        empty.attach_device(shared.device().clone(), shared.queue().clone());
        assert!(empty.display_renderer.is_some());
        empty.detach_device();
        assert!(empty.display_renderer.is_none());
        empty.detach_device();
        assert!(empty.device_queue().is_none());
        assert!(empty.display_renderer.is_none());

        let mut frame_only = CanvasRenderer::new();
        frame_only
            .set_frame(&frame, None, crate::job::host_budget())
            .expect("fixture frame opens");
        assert!(frame_only.redraw_frame(&draw).is_none());
        frame_only.attach_device(shared.device().clone(), shared.queue().clone());
        assert!(frame_only.redraw_frame(&draw).is_some());
        frame_only.detach_device();
        frame_only.detach_device();
        assert_eq!(frame_only.frame_path(), Some(frame.as_path()));
        assert!(frame_only.frame_pane.display_texture.is_none());
        assert!(frame_only.frame_pane.image.is_none());
        assert!(frame_only.frame_pane.coverage.is_none());
        frame_only.attach_device(shared.device().clone(), shared.queue().clone());
        assert!(frame_only.redraw_frame(&draw).is_some());

        let mut planes_and_frame = CanvasRenderer::new();
        planes_and_frame
            .set_frame(&frame, None, crate::job::host_budget())
            .expect("fixture frame opens");
        planes_and_frame
            .set_planes(&composite, Some(&zmap))
            .expect("fixture planes open");
        assert!(planes_and_frame.redraw_frame(&draw).is_none());
        assert!(planes_and_frame.redraw_planes(&draw, None, None).is_none());
        planes_and_frame.attach_device(shared.device().clone(), shared.queue().clone());
        assert!(planes_and_frame.redraw_frame(&draw).is_some());
        assert!(planes_and_frame.redraw_planes(&draw, None, None).is_some());
        planes_and_frame.detach_device();
        planes_and_frame.detach_device();
        assert_eq!(planes_and_frame.frame_path(), Some(frame.as_path()));
        assert!(planes_and_frame.composite.is_some());
        assert!(planes_and_frame.zmap.is_some());
        assert!(planes_and_frame.composite_pane.display_texture.is_none());
        assert!(planes_and_frame.composite_pane.image.is_none());
        assert!(planes_and_frame.frame_pane.display_texture.is_none());
        assert!(planes_and_frame.frame_pane.image.is_none());
        assert!(planes_and_frame.composite_pane.coverage.is_none());
        assert!(planes_and_frame.frame_pane.coverage.is_none());
        planes_and_frame.attach_device(shared.device().clone(), shared.queue().clone());
        assert!(planes_and_frame.redraw_frame(&draw).is_some());
        assert!(planes_and_frame.redraw_planes(&draw, None, None).is_some());

        let overlay = crate::canvas::OverlayDraw {
            table: focusforge_core::zmap::overlay_table(1, None),
            ops: Arc::from([]),
            checkpoint_colors: Arc::default(),
            alpha: focusforge_core::display::alpha_from_opacity(0.65),
            peaking: None,
            origin: None,
            checkpoint_sources: Default::default(),
            ops_key: Default::default(),
        };
        assert!(
            planes_and_frame
                .redraw_planes(&draw, None, Some(&overlay))
                .is_some(),
            "the composite pane still draws with the overlay on"
        );
        assert!(
            planes_and_frame.redraw_planes(&draw, None, None).is_some(),
            "and turning it back off"
        );
    }

    fn fixture_frame() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-64/frames/00.tif")
    }

    fn fixture_512_frame() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames/00.tif")
    }

    fn other_512_frame() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames/01.tif")
    }

    /// A step-1 draw of the `side`x`side` square at the source origin.
    fn square_draw(side: u32) -> PaneDraw {
        square_draw_at(0, 0, side)
    }

    fn square_draw_at(x: u32, y: u32, side: u32) -> PaneDraw {
        PaneDraw {
            src: (x, y, side, side),
            dst: (0.0, 0.0, side as _, side as _),
            crop: (0.0, 0.0, side as _, side as _),
            pixelated: false,
            step: NonZeroU32::MIN,
        }
    }

    /// Re-runs the test `name` alone in a child process, because timing
    /// accounting and device loss are process-global; returns `true` only
    /// inside that child, where the test body then runs.
    fn in_isolated_child(name: &str) -> bool {
        const CHILD: &str = "FOCUSFORGE_GUI_GPU_CANVAS_ISOLATED_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let output = std::process::Command::new(
            std::env::current_exe().expect("the test binary has a path"),
        )
        .args([
            "--exact",
            &format!("gpu_canvas::tests::{name}"),
            "--test-threads=1",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .expect("the isolated test starts");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "the isolated test {name} must run and pass:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    fn accounting_snapshot() -> focusforge_core::timing::TimingSnapshot {
        focusforge_core::timing::timing_snapshot().expect("trace accounting is enabled")
    }

    fn a_guarded_resize_or_source_replacement_releases_the_superseded_texture(shared: Shared) {
        let (composite, zmap) =
            golden_plane_files(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures"));
        let mut renderer = CanvasRenderer::new();
        renderer.attach_device(shared.device().clone(), shared.queue().clone());
        renderer
            .set_frame(&fixture_512_frame(), None, crate::job::host_budget())
            .expect("fixture frame opens");

        // A 64-pixel visible draw retains the 64-pixel guard and the three
        // texels of dither alignment, yielding a 195x195 texture. A separate
        // 8-pixel draw gets a 139x139 guarded texture and must replace that
        // larger allocation.
        assert!(renderer.redraw_frame(&square_draw_at(0, 160, 64)).is_some());
        let texture = renderer
            .frame_pane
            .display_texture
            .as_ref()
            .expect("the first guarded draw holds a texture");
        assert_eq!((texture.width(), texture.height()), (195, 195));

        assert!(
            renderer
                .redraw_frame(&square_draw_at(300, 160, 8))
                .is_some()
        );
        let texture = renderer
            .frame_pane
            .display_texture
            .as_ref()
            .expect("the resized guarded draw holds a texture");
        assert_eq!(
            (texture.width(), texture.height()),
            (139, 139),
            "the pane holds only the texture of the new guarded size"
        );

        renderer
            .set_frame(&other_512_frame(), None, crate::job::host_budget())
            .expect("a same-size frame opens");
        assert!(
            renderer.frame_pane.display_texture.is_some(),
            "a same-size frame keeps the texture on screen"
        );
        renderer
            .set_frame(&fixture_frame(), None, crate::job::host_budget())
            .expect("a frame of another size opens");
        assert!(renderer.frame_pane.display_texture.is_none());
        assert!(renderer.frame_pane.image.is_none());

        renderer
            .set_planes(&composite, Some(&zmap))
            .expect("fixture planes open");
        assert!(
            renderer
                .redraw_planes(&square_draw(8), None, None)
                .is_some()
        );
        assert!(renderer.composite_pane.display_texture.is_some());
        let scratch = tempfile::tempdir().unwrap();
        let replacement = scratch.path().join("composite.tif");
        std::fs::copy(&composite, &replacement).unwrap();
        renderer
            .set_planes(&replacement, Some(&zmap))
            .expect("replacement planes open");
        assert!(renderer.composite_pane.display_texture.is_none());
        assert!(renderer.composite_pane.image.is_none());
    }

    fn each_attach_builds_one_display_renderer_whose_source_buffer_follows_guarded_draws(
        shared: Shared,
    ) {
        let mut renderer = CanvasRenderer::new();
        renderer
            .set_frame(&fixture_frame(), None, crate::job::host_budget())
            .expect("fixture frame opens");
        let spp = renderer.frame.samples_per_pixel().expect("a frame is open");
        let packed_bytes = |side: u32| u64::from(side * side * spp).div_ceil(2) * 4;

        for attach in 0..2 {
            let before = accounting_snapshot();
            renderer.attach_device(shared.device().clone(), shared.queue().clone());
            let after = accounting_snapshot();
            assert!(renderer.display_renderer.is_some());
            assert_eq!(
                after.pipeline_creations - before.pipeline_creations,
                5,
                "attach {attach} builds the display and overlay pipelines and the three brush-preview ones"
            );
            assert_eq!(
                after.allocation_operations - before.allocation_operations,
                2,
                "attach {attach} allocates only the two params buffers"
            );

            // The 64x64 fixture bounds every guarded draw here to the full
            // image. The first upload creates the 64x64 source buffer; all
            // later visible draws are covered by that guarded texture, so
            // neither a source buffer nor a display texture is replaced.
            for (side, recreated) in [(64, true), (8, false), (4, false), (3, false), (5, false)] {
                let before = accounting_snapshot();
                assert!(renderer.redraw_frame(&square_draw(side)).is_some());
                let after = accounting_snapshot();
                assert_eq!(
                    after.pipeline_creations - before.pipeline_creations,
                    0,
                    "side {side}: no pipeline is rebuilt"
                );
                assert_eq!(
                    after.allocation_operations - before.allocation_operations,
                    u64::from(recreated),
                    "side {side}: source buffer re-created = {recreated}"
                );
                assert_eq!(
                    after.allocation_bytes - before.allocation_bytes,
                    if recreated { packed_bytes(side) } else { 0 },
                    "side {side}: a re-created source buffer is sized to the draw"
                );
            }

            renderer.detach_device();
            assert!(renderer.display_renderer.is_none());
        }
    }

    fn a_lost_device_creates_no_texture_buffer_or_render(shared: Shared) {
        let mut renderer = CanvasRenderer::new();
        renderer.attach_device(shared.device().clone(), shared.queue().clone());
        renderer
            .set_frame(&fixture_frame(), None, crate::job::host_budget())
            .expect("fixture frame opens");

        let draw = draw_of((200, 200, 64, 64), 1);
        let mut preview = renderer_with(shared, &fixture_512_frame());
        publish_exact(&mut preview, &draw);
        let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
        let mut patched = renderer_with(shared, &fixture_512_frame());
        publish_over(&mut patched, &draw, &tiles, None);
        let mut panning = renderer_with(shared, &fixture_512_frame());
        let first = ask(&mut panning, Pane::Frame, &draw, None, None).expect("a frame read");
        assert!(land(&mut panning, first, None));
        let strip = ask(
            &mut panning,
            Pane::Frame,
            &draw_of((268, 200, 64, 64), 1),
            None,
            None,
        )
        .expect("the pan reads");
        assert!(strip.patch.is_some());
        let mut strip = read(strip);
        let origin = lighten_origin();
        let (mut recolouring, sources) = renderer_with_zmap(shared);
        let mut overlaid = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
        publish_whole(
            &mut recolouring,
            &corner_draw(1),
            &overlaid,
            &stroke_overlay(&origin, sources, 6.0, &[], None),
        );
        let long = [(490, 490), (495, 495), (500, 500)].map(|(x, y)| Point { x, y });
        let normal_tick = with_live_mode(
            &stroke_overlay(&origin, sources, 6.0, &long, Some(3)),
            BrushMode::Normal,
            crate::job::StrokeSource::Frame(2),
        );

        focusforge_gpu::errors::install_handlers(shared.device());
        shared.device().destroy();
        // wgpu delivers the device-lost callback from a later poll, and a
        // software adapter can need several, so poll until the flag latches.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !focusforge_gpu::errors::device_lost() && std::time::Instant::now() < deadline {
            let _ = shared.device().poll(wgpu::PollType::Poll);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            focusforge_gpu::errors::device_lost(),
            "a destroyed device reports itself lost"
        );

        assert!(
            preview
                .brush_preview_layer(&brush(232, 232, 10.0, BrushMode::Lighten), &draw)
                .is_none(),
            "no preview layer on a lost device"
        );
        assert!(preview.brush_preview_pane.display_texture.is_none());

        let before = accounting_snapshot();
        let _ = renderer.redraw_frame(&square_draw(8));
        let after = accounting_snapshot();
        assert!(renderer.frame_pane.display_texture.is_none());
        assert!(renderer.frame_pane.image.is_none());
        assert_eq!(
            after.allocation_operations - before.allocation_operations,
            0,
            "no buffer is created on a lost device"
        );
        assert_eq!(
            after.packed_bytes - before.packed_bytes,
            0,
            "no render runs on a lost device"
        );
        assert_eq!(
            after.upload_bytes - before.upload_bytes,
            0,
            "nothing is uploaded to a lost device"
        );

        install_pattern(&mut tiles, (210, 210, 12, 12), 6);
        assert_eq!(
            publish_logged(&mut patched, &mut tiles, None),
            None,
            "no in-place publish on a lost device"
        );
        assert_eq!(
            accounting_snapshot().upload_bytes,
            after.upload_bytes,
            "nothing is uploaded for it either"
        );

        install_pattern(&mut overlaid, (480, 480, 12, 12), 7);
        assert_eq!(
            publish_logged(&mut recolouring, &mut overlaid, Some(&normal_tick)),
            None,
            "no in-place recolour on a lost device"
        );
        assert_eq!(
            accounting_snapshot().upload_bytes,
            after.upload_bytes,
            "nothing is uploaded for it either"
        );

        let retained = panning.frame_pane.retained.clone();
        let before = accounting_snapshot();
        assert!(
            panning
                .publish_edited(&strip.job, &mut strip.samples, &[], &[], None)
                .is_none(),
            "no pan publish on a lost device"
        );
        let after = accounting_snapshot();
        assert_eq!(
            after.allocation_operations - before.allocation_operations,
            0,
            "a pan creates no texture or buffer on a lost device"
        );
        assert_eq!(after.upload_bytes, before.upload_bytes, "no pan upload");
        assert!(
            panning.frame_pane.retained == retained,
            "the retained samples stay unshifted"
        );
    }

    use focusforge_core::io::{TiffSpec, TiffWriter};
    use focusforge_core::project::{BrushMode, Point};
    use focusforge_core::retouch::preview::{
        BRUSH_PREVIEW_STRENGTH_Q16, brush_preview, brush_preview_layout,
    };

    const SIDE: u32 = 512;

    fn tuple(rect: Rect) -> (u32, u32, u32, u32) {
        (rect.x, rect.y, rect.width, rect.height)
    }

    fn draw_of(src: (u32, u32, u32, u32), step: u32) -> PaneDraw {
        PaneDraw {
            src,
            dst: (0.0, 0.0, src.2 as f32, src.3 as f32),
            crop: (0.0, 0.0, src.2 as f32, src.3 as f32),
            pixelated: false,
            step: NonZeroU32::new(step).expect("a step is nonzero"),
        }
    }

    fn brush(x: i32, y: i32, radius: f32, mode: BrushMode) -> BrushPreviewSpec {
        BrushPreviewSpec {
            centre: Point { x, y },
            radius,
            softness: 0.3,
            mode,
            opacity: 1.0,
        }
    }

    /// Distinct, deterministic samples for `len` values.
    fn pattern(len: usize, seed: u32) -> Vec<u16> {
        (0..len as u32)
            .map(|i| (i.wrapping_mul(2_654_435_761).wrapping_add(seed * 7919) >> 16) as u16)
            .collect()
    }

    fn composite_file() -> PathBuf {
        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        golden_plane_files(&fixtures).0
    }

    /// A renderer on `shared` with `frame` and the 512 px golden composite open.
    fn renderer_with(shared: Shared, frame: &Path) -> CanvasRenderer {
        let mut renderer = CanvasRenderer::new();
        renderer.attach_device(shared.device().clone(), shared.queue().clone());
        renderer
            .set_frame(frame, None, crate::job::host_budget())
            .expect("frame opens");
        renderer
            .set_planes(&composite_file(), None)
            .expect("composite opens");
        renderer
    }

    /// Publishes `pattern` samples sized to `job` and returns them.
    fn publish_pattern(renderer: &mut CanvasRenderer, job: &PaneJob, seed: u32) -> Vec<u16> {
        let (width, height) = job.draw.extent();
        let samples = pattern(
            width as usize * height as usize * job.reader.samples_per_pixel() as usize,
            seed,
        );
        assert!(
            renderer
                .publish_edited(job, &mut samples.to_vec(), &[], &[], None)
                .is_some(),
            "the job publishes"
        );
        samples
    }

    /// What `publish_all` published, per texture.
    struct Published {
        frame: Vec<u16>,
        composite: Vec<u16>,
        frame_backdrop: Vec<u16>,
        composite_backdrop: Vec<u16>,
    }

    /// Both exact panes around (232, 232) and both backdrops (steps 4 and 8)
    /// of a 512 px image, the exact panes' guarded `src` being
    /// (136, 136, 195, 195).
    fn publish_all(renderer: &mut CanvasRenderer) -> Published {
        let visible = draw_of((200, 200, 64, 64), 1);
        let job = renderer.request_frame(&visible).expect("frame job");
        let frame = publish_pattern(renderer, &job, 1);
        let job = renderer.request_planes(&visible, None, None).expect("job");
        let composite = publish_pattern(renderer, &job, 2);
        let job = renderer
            .request_frame_backdrop(&draw_of((0, 0, SIDE, SIDE), 4))
            .expect("frame backdrop job");
        let frame_backdrop = publish_pattern(renderer, &job, 3);
        let job = renderer
            .request_plane_backdrop(&draw_of((0, 0, SIDE, SIDE), 8), None, None)
            .expect("composite backdrop job");
        let composite_backdrop = publish_pattern(renderer, &job, 4);
        Published {
            frame,
            composite,
            frame_backdrop,
            composite_backdrop,
        }
    }

    fn retained_lengths(renderer: &CanvasRenderer) -> [usize; 4] {
        [
            renderer.frame_pane.retained.len(),
            renderer.composite_pane.retained.len(),
            renderer.frame_backdrop.retained.len(),
            renderer.composite_backdrop.retained.len(),
        ]
    }

    fn one_spp_frame(dir: &Path) -> PathBuf {
        let path = dir.join("frame.tif");
        let mut writer = TiffWriter::create(
            &path,
            TiffSpec {
                width: SIDE,
                height: SIDE,
                samples_per_pixel: 1,
                description: None,
            },
        )
        .expect("the frame file is created");
        let rect = Rect::new(0, 0, SIDE, SIDE);
        writer
            .write_tile(rect, &pattern((SIDE * SIDE) as usize, 9))
            .expect("the frame tile is written");
        writer.finish().expect("the frame file is finished");
        path
    }

    #[test]
    fn retained_exact_samples_match_the_published_ones() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let one_spp = one_spp_frame(scratch.path());
        let steps = [(1, 1), (1, 2)];
        let cases = [
            (fixture_512_frame(), steps[0]),
            (fixture_512_frame(), steps[1]),
            (one_spp, steps[0]),
        ];
        let spec = brush(232, 232, 10.0, BrushMode::Lighten);
        for (frame, (frame_step, composite_step)) in cases {
            let mut renderer = renderer_with(shared, &frame);
            let frame_spp = renderer.frame.samples_per_pixel().expect("a frame is open");
            let frame_job = renderer
                .request_frame(&draw_of(
                    (200, 200, 64 * frame_step, 64 * frame_step),
                    frame_step,
                ))
                .expect("frame job");
            let frame_samples = publish_pattern(&mut renderer, &frame_job, 1);
            let composite_job = renderer
                .request_planes(
                    &draw_of(
                        (200, 200, 64 * composite_step, 64 * composite_step),
                        composite_step,
                    ),
                    None,
                    None,
                )
                .expect("composite job");
            let composite_samples = publish_pattern(&mut renderer, &composite_job, 2);
            let label = format!("frame {frame_spp} spp, steps {frame_step}/{composite_step}");

            let bounds = brush_preview_bounds(
                (SIDE, SIDE),
                &spec,
                NonZeroU32::new(composite_step).expect("a step is nonzero"),
            )
            .expect("the brush has a box");
            assert!(
                rect_contains(composite_job.draw.src, tuple(bounds)),
                "{label}"
            );
            assert!(rect_contains(frame_job.draw.src, tuple(bounds)), "{label}");

            let grids = renderer
                .brush_preview_grids(&spec)
                .unwrap_or_else(|| panic!("{label}: the exact panes answer"));
            assert_eq!(grids.tier, PreviewTier::Exact, "{label}");
            assert_eq!(grids.image_size, (SIDE, SIDE), "{label}");
            assert_eq!(grids.result.samples, composite_samples, "{label}: result");
            assert_eq!(grids.source.samples, frame_samples, "{label}: source");
            assert_eq!(tuple(grids.result.rect), composite_job.draw.src, "{label}");
            assert_eq!(tuple(grids.source.rect), frame_job.draw.src, "{label}");
            assert_eq!(grids.result.step, composite_job.draw.step, "{label}");
            assert_eq!(grids.source.step, frame_job.draw.step, "{label}");
            assert_eq!(grids.result.samples_per_pixel, 3, "{label}");
            assert_eq!(grids.source.samples_per_pixel, frame_spp, "{label}");
            let preview = brush_preview(
                grids.image_size,
                &grids.result,
                &grids.source,
                &spec,
                BRUSH_PREVIEW_STRENGTH_Q16,
            );
            assert_eq!(preview.is_some(), frame_spp == 3, "{label}: the preview");
        }

        // Under an edit generation the result is the merged composite.
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
        let region = Rect::new(224, 224, 8, 8);
        tiles.install(region, &vec![65_000u16; 8 * 8 * 3]);
        let view = EditedView { tiles: &tiles };
        let visible = draw_of((200, 200, 64, 64), 1);
        let frame_job = renderer.request_frame(&visible).expect("frame job");
        publish_pattern(&mut renderer, &frame_job, 1);
        let job = renderer
            .request_planes(&visible, Some(tiles.generation()), None)
            .expect("composite job");
        let (width, height) = job.draw.extent();
        let sealed = pattern(width as usize * height as usize * 3, 2);
        assert!(
            renderer
                .publish_edited(&job, &mut sealed.clone(), &[], &[], Some(&view))
                .is_some()
        );
        let mut merged = sealed.clone();
        let (x, y, w, h) = job.draw.src;
        crate::canvas::overlay_edited(
            &mut merged,
            Rect::new(x, y, w, h),
            job.draw.step,
            3,
            &tiles,
            None,
        );
        assert_ne!(merged, sealed, "the edit changes samples");
        let grids = renderer.brush_preview_grids(&spec).expect("answers");
        assert_eq!(grids.result.samples, merged, "the merged samples");
    }

    #[test]
    fn a_restore_that_unfills_texels_publishes_the_sealed_composite() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let origin = lighten_origin();
        let modes = [
            None,
            Some(BrushMode::Normal),
            Some(BrushMode::Lighten),
            Some(BrushMode::Darken),
            Some(BrushMode::Detail),
        ];
        for step in [1u32, 3] {
            for mode in modes {
                let label = format!("step {step}, overlay {mode:?}");
                let draw = corner_draw(step);
                let (mut in_place, sources) = renderer_with_zmap(shared);
                let overlay = mode.map(|mode| {
                    let (path, _) = live_stroke_ticks((SIDE - 40 * step, SIDE - 40 * step));
                    let drawn = stroke_overlay(&origin, sources, 6.0, &path, Some(path.len()));
                    with_live_mode(&drawn, mode, crate::job::StrokeSource::Frame(1))
                });
                let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
                publish_view(&mut in_place, &draw, &tiles, overlay.as_ref());
                let (x, y, ..) = in_place
                    .composite_pane
                    .coverage
                    .as_ref()
                    .expect("covered")
                    .0;
                let region = Rect::new(x + 7, y + 10, 21, 17);
                let mut before = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
                before.capture(&tiles, region);
                install_pattern(
                    &mut tiles,
                    (region.x, region.y, region.width, region.height),
                    9,
                );
                publish_pending(&mut in_place, &draw, &mut tiles, overlay.as_ref(), &label);
                let painted = in_place.composite_pane.retained.clone();

                tiles.restore(&before, region);
                publish_pending(&mut in_place, &draw, &mut tiles, overlay.as_ref(), &label);
                let mut full = renderer_with_zmap(shared).0;
                publish_view(&mut full, &draw, &tiles, overlay.as_ref());
                assert_ne!(
                    painted, full.composite_pane.retained,
                    "{label}: the stroke showed"
                );
                assert_eq!(
                    in_place.composite_pane.retained, full.composite_pane.retained,
                    "{label}: the retained samples after the restore"
                );
                assert!(
                    composite_bytes(shared, &in_place) == composite_bytes(shared, &full),
                    "{label}: the texture bytes"
                );
                assert_eq!(
                    in_place.composite_pane.coverage, full.composite_pane.coverage,
                    "{label}: the coverage"
                );
            }
        }
    }

    /// Publishes the whole Composite view of `draw` over `tiles` under
    /// `overlay` from the reads the preparer would make.
    fn publish_view(
        renderer: &mut CanvasRenderer,
        draw: &PaneDraw,
        tiles: &crate::canvas::ResidentTiles,
        overlay: Option<&OverlayDraw>,
    ) {
        let job = renderer
            .request_planes(draw, Some(tiles.generation()), overlay)
            .expect("a whole-view read");
        let mut prepared =
            crate::canvas::read_job(job, Vec::new(), Vec::new(), &|| true).expect("the view reads");
        let view = EditedView { tiles };
        assert!(
            renderer
                .publish_edited(
                    &prepared.job,
                    &mut prepared.samples,
                    &prepared.colors,
                    &prepared.weights,
                    Some(&view)
                )
                .is_some(),
            "the whole view publishes"
        );
    }

    /// Publishes what `tiles` logged as the bridge does: shown at once, or
    /// through the patch read it asks for, landed before anything else.
    fn publish_pending(
        renderer: &mut CanvasRenderer,
        draw: &PaneDraw,
        tiles: &mut crate::canvas::ResidentTiles,
        overlay: Option<&OverlayDraw>,
        label: &str,
    ) {
        let generation = tiles.generation();
        let regions = tiles.take_rendered_regions();
        let view = EditedView { tiles };
        match renderer.publish_installed(&regions, generation, overlay, &view) {
            Some(InstallResult::Shown(shown)) => assert_eq!(shown, generation, "{label}"),
            Some(InstallResult::Patch(job)) => {
                assert!(
                    renderer
                        .request_planes(draw, Some(generation), overlay)
                        .is_none(),
                    "{label}: no whole-view read while the patch is in flight"
                );
                let mut prepared = crate::canvas::read_job(*job, Vec::new(), Vec::new(), &|| true)
                    .expect("the patch reads");
                assert_eq!(
                    renderer.publish_for_generation(
                        &prepared.job,
                        &mut prepared.samples,
                        &prepared.colors,
                        &prepared.weights,
                        Some(&view)
                    ),
                    Some(generation),
                    "{label}: the generation the patch shows"
                );
            }
            None => panic!("{label}: the pane takes the publish"),
        }
    }

    /// Publishes pattern samples for `job` as one prepared read and checks the
    /// pane kept that allocation and the read now holds the pane's previous
    /// one. Returns the samples as read.
    fn publish_swapped(
        renderer: &mut CanvasRenderer,
        job: &PaneJob,
        colors: &[[u8; 3]],
        edited: Option<&EditedView>,
        label: &str,
    ) -> Vec<u16> {
        assert!(job.patch.is_none(), "{label}: a whole-view read");
        let (width, height) = job.draw.extent();
        let read = pattern(
            width as usize * height as usize * job.reader.samples_per_pixel() as usize,
            7,
        );
        let mut prepared = read.clone();
        let prepared_ptr = prepared.as_ptr();
        let (previous_ptr, previous_capacity) = {
            let pane = renderer.texture_mut(job.pane, job.backdrop);
            (pane.retained.as_ptr(), pane.retained.capacity())
        };
        renderer.publish_for_generation(job, &mut prepared, colors, &[], edited);
        let pane = renderer.texture_mut(job.pane, job.backdrop);
        assert_eq!(
            pane.retained.as_ptr(),
            prepared_ptr,
            "{label}: retained is the prepared allocation"
        );
        assert_eq!(
            prepared.as_ptr(),
            previous_ptr,
            "{label}: the read holds the previous retained"
        );
        if previous_capacity == 0 {
            assert_eq!(prepared.capacity(), 0, "{label}: a first publish");
        }
        read
    }

    #[test]
    fn whole_view_publish_swaps_the_prepared_buffer() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let one_spp = one_spp_frame(scratch.path());
        let overlay = crate::canvas::OverlayDraw::for_opacity(8, 0.5);
        let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
        tiles.install(Rect::new(224, 224, 8, 8), &vec![65_000u16; 8 * 8 * 3]);
        let view = EditedView { tiles: &tiles };
        let generation = Some(tiles.generation());
        for (frame, step) in [
            (fixture_512_frame(), 1),
            (fixture_512_frame(), 2),
            (one_spp.clone(), 1),
            (one_spp, 2),
        ] {
            let mut renderer = renderer_with(shared, &frame);
            let spp = renderer.frame.samples_per_pixel().expect("a frame is open");
            // The second round zooms one step out, so it reads the whole view
            // again and displaces the first round's allocation.
            for round in 0..2u32 {
                let label = format!("{spp} spp, step {step}, round {round}");
                let step = step + round;
                let draw = draw_of((200, 200, 64 * step, 64 * step), step);
                let job = renderer.request_frame(&draw).expect("frame job");
                publish_swapped(&mut renderer, &job, &[], None, &format!("{label}: frame"));

                let job = renderer
                    .request_planes(&draw, None, None)
                    .expect("composite job");
                publish_swapped(
                    &mut renderer,
                    &job,
                    &[],
                    None,
                    &format!("{label}: composite"),
                );

                let job = renderer
                    .request_planes(&draw, generation, None)
                    .expect("edited composite job");
                let read = publish_swapped(
                    &mut renderer,
                    &job,
                    &[],
                    Some(&view),
                    &format!("{label}: edited composite"),
                );
                let mut merged = read.clone();
                let (x, y, w, h) = job.draw.src;
                crate::canvas::overlay_edited(
                    &mut merged,
                    Rect::new(x, y, w, h),
                    job.draw.step,
                    3,
                    &tiles,
                    None,
                );
                assert_eq!(
                    renderer.composite_pane.retained, merged,
                    "{label}: the merged samples"
                );

                let job = renderer
                    .request_planes(&draw, generation, Some(&overlay))
                    .expect("overlay composite job");
                let (width, height) = job.draw.extent();
                let colors = vec![[255u8, 0, 0]; width as usize * height as usize];
                publish_swapped(
                    &mut renderer,
                    &job,
                    &colors,
                    Some(&view),
                    &format!("{label}: overlay composite"),
                );
                assert_eq!(renderer.composite_pane.retained_colors, colors, "{label}");

                let coarse = draw_of((0, 0, SIDE, SIDE), 4 << round);
                let job = renderer
                    .request_frame_backdrop(&coarse)
                    .expect("frame backdrop job");
                publish_swapped(
                    &mut renderer,
                    &job,
                    &[],
                    None,
                    &format!("{label}: backdrop"),
                );
                let job = renderer
                    .request_plane_backdrop(&coarse, None, None)
                    .expect("composite backdrop job");
                publish_swapped(
                    &mut renderer,
                    &job,
                    &[],
                    None,
                    &format!("{label}: composite backdrop"),
                );
            }
        }
    }

    #[test]
    fn refused_publish_keeps_both_buffers() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        // Publishes a read for `job` that the pane refuses or does not take
        // whole, then checks the read and the pane's retained samples as they
        // were.
        let refused =
            |renderer: &mut CanvasRenderer, job: &PaneJob, colors: &[[u8; 3]], label: &str| {
                let (width, height) = job.draw.extent();
                let mut prepared = pattern(
                    width as usize * height as usize * job.reader.samples_per_pixel() as usize,
                    9,
                );
                let read = (prepared.as_ptr(), prepared.clone());
                let held = |renderer: &mut CanvasRenderer| {
                    let pane = renderer.texture_mut(job.pane, job.backdrop);
                    (pane.retained.as_ptr(), pane.retained.clone())
                };
                let pane = held(renderer);
                renderer.publish_for_generation(job, &mut prepared, colors, &[], None);
                assert!(
                    (prepared.as_ptr(), prepared.clone()) == read,
                    "{label}: read"
                );
                assert!(held(renderer) == pane, "{label}: retained");
            };
        let overlay = crate::canvas::OverlayDraw::for_opacity(8, 0.5);
        let draw = draw_of((200, 200, 64, 64), 1);
        let (mut renderer, _) = renderer_with_zmap(shared);
        let job = renderer.request_frame(&draw).expect("frame job");
        publish_pattern(&mut renderer, &job, 1);
        let covered = renderer.request_planes(&draw, None, None).expect("job");
        publish_pattern(&mut renderer, &covered, 2);

        let stale = renderer
            .request_frame_backdrop(&draw_of((0, 0, SIDE, SIDE), 4))
            .expect("frame backdrop job");
        let newer = renderer
            .request_frame_backdrop(&draw_of((0, 0, SIDE, SIDE), 8))
            .expect("frame backdrop job");
        publish_pattern(&mut renderer, &newer, 3);
        refused(&mut renderer, &stale, &[], "a stale stamp");

        refused(&mut renderer, &covered, &[], "a covered view");

        let short = renderer
            .request_planes(&draw_of((100, 100, 64, 64), 1), Some(1), Some(&overlay))
            .expect("overlay job");
        let (width, height) = short.draw.extent();
        let colors = vec![[1u8, 2, 3]; width as usize * height as usize - 1];
        refused(&mut renderer, &short, &colors, "a short overlay read");

        let mut no_device = CanvasRenderer::new();
        refused(&mut no_device, &stale, &[], "no device");
    }

    /// Publishes pattern samples for `draw` to both exact panes.
    fn publish_exact(renderer: &mut CanvasRenderer, draw: &PaneDraw) {
        let frame_job = renderer.request_frame(draw).expect("frame job");
        publish_pattern(renderer, &frame_job, 1);
        let job = renderer
            .request_planes(draw, None, None)
            .expect("composite job");
        publish_pattern(renderer, &job, 2);
    }

    #[test]
    fn only_an_accepted_exact_composite_job_reports_its_generation() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        let draw = draw_of((200, 200, 64, 64), 1);
        let coarse = draw_of((0, 0, SIDE, SIDE), 8);
        let publish = |renderer: &mut CanvasRenderer, job: &PaneJob| {
            let (width, height) = job.draw.extent();
            let mut samples = pattern(
                width as usize * height as usize * job.reader.samples_per_pixel() as usize,
                3,
            );
            renderer.publish_for_generation(job, &mut samples, &[], &[], None)
        };

        // A composite from an earlier session carries a high generation.
        let old = renderer
            .request_planes(&draw, Some(9), None)
            .expect("composite job");
        assert_eq!(publish(&mut renderer, &old), Some(9), "the exact composite");

        let frame = renderer.request_frame(&draw).expect("frame job");
        assert_eq!(publish(&mut renderer, &frame), None, "the frame pane");
        let backdrop = renderer
            .request_plane_backdrop(&coarse, Some(12), None)
            .expect("composite backdrop job");
        assert_eq!(publish(&mut renderer, &backdrop), None, "the backdrop");
        let frame_backdrop = renderer
            .request_frame_backdrop(&coarse)
            .expect("frame backdrop job");
        assert_eq!(
            publish(&mut renderer, &frame_backdrop),
            None,
            "frame backdrop"
        );

        // The newer job publishes; the one issued before it is refused.
        let first = renderer
            .request_planes(&draw, Some(2), None)
            .expect("first job");
        let second = renderer
            .request_planes(&draw, Some(3), None)
            .expect("second job");
        assert_eq!(publish(&mut renderer, &second), Some(3), "the newer job");
        assert_eq!(publish(&mut renderer, &first), None, "a stale job");
    }

    #[test]
    fn brush_preview_kernel_draws_on_the_calling_thread() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        let draw = draw_of((200, 200, 64, 64), 1);
        publish_exact(&mut renderer, &draw);
        let spec = brush(232, 232, 10.0, BrushMode::Lighten);

        let (image, place) = renderer
            .brush_preview_layer(&spec, &draw)
            .expect("the layer draws");
        let grids = renderer
            .brush_preview_grids(&spec)
            .expect("the panes answer");
        let layout = brush_preview_layout(grids.image_size, &grids.result, &spec)
            .expect("the brush has a layout");
        assert_eq!((layout.column % 4, layout.row % 4), (0, 0));
        assert_eq!(
            (image.size().width, image.size().height),
            (layout.width, layout.height),
            "the image is the layout's texel size"
        );
        let step = grids.result.step.get();
        let (x, y) = (
            grids.result.rect.x + layout.column * step,
            grids.result.rect.y + layout.row * step,
        );
        assert_eq!(
            place,
            (
                (x - 200) as f32,
                (y - 200) as f32,
                (layout.width * step) as f32,
                (layout.height * step) as f32
            ),
            "the layer lands on its pixels under the draw"
        );

        let texture = |renderer: &CanvasRenderer| {
            renderer
                .brush_preview_pane
                .display_texture
                .as_ref()
                .expect("the layer has a texture")
                .texture()
                .clone()
        };
        let first = texture(&renderer);
        renderer
            .brush_preview_layer(&spec, &draw)
            .expect("the layer draws again");
        assert!(
            texture(&renderer) == first,
            "the same texel size reuses the texture"
        );
    }

    #[test]
    fn brush_preview_kernel_returns_none_on_refusal_or_lost_device() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let draw = draw_of((200, 200, 64, 64), 1);
        let spec = brush(232, 232, 10.0, BrushMode::Lighten);

        // A one-sample frame has no layer, and allocates no texture.
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let mut grey = renderer_with(shared, &one_spp_frame(scratch.path()));
        publish_exact(&mut grey, &draw);
        assert!(
            grey.brush_preview_grids(&spec).is_some(),
            "the panes answer"
        );
        assert!(grey.brush_preview_layer(&spec, &draw).is_none());
        assert!(grey.brush_preview_pane.display_texture.is_none());

        // A brush outside the retained grids keeps the previous image.
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        publish_exact(&mut renderer, &draw);
        let (image, _) = renderer
            .brush_preview_layer(&spec, &draw)
            .expect("the layer draws");
        let before = renderer
            .brush_preview_pane
            .display_texture
            .as_ref()
            .expect("the layer has a texture")
            .texture()
            .clone();
        let outside = brush(400, 400, 10.0, BrushMode::Lighten);
        assert!(renderer.brush_preview_grids(&outside).is_none());
        assert!(renderer.brush_preview_layer(&outside, &draw).is_none());
        let after = renderer
            .brush_preview_pane
            .display_texture
            .as_ref()
            .expect("the texture stays")
            .texture()
            .clone();
        assert!(after == before, "the texture is the previous one");
        assert_eq!(renderer.brush_preview_pane.image().size(), image.size());
    }

    #[test]
    fn brush_preview_follows_a_source_step_on_the_next_frame_publish() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let other_frame = other_512_frame();
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        let draw = draw_of((200, 200, 64, 64), 1);
        let spec = brush(232, 232, 10.0, BrushMode::Lighten);
        publish_exact(&mut renderer, &draw);
        let (image, rect) = renderer
            .brush_preview_layer(&spec, &draw)
            .expect("both panes published");

        // The same inputs answer from the memo: with the kernel gone a rebuild
        // would find none.
        let kernel = renderer.brush_preview.take();
        let (again, again_rect) = renderer
            .brush_preview_layer(&spec, &draw)
            .expect("the memo answers");
        assert_eq!(again_rect, rect, "the same rect");
        assert_eq!(again.size(), image.size(), "the same image");
        renderer.brush_preview = kernel;

        // A source step empties the frame pane and its backdrop.
        renderer
            .set_frame(&other_frame, None, crate::job::host_budget())
            .expect("the other frame opens");
        assert!(renderer.brush_preview_grids(&spec).is_none(), "no source");
        let (kept, kept_rect) = renderer
            .brush_preview_layer(&spec, &draw)
            .expect("the previous layer stays while the new frame has not published");
        assert_eq!(kept_rect, rect, "the previous rect");
        assert_eq!(kept.size(), image.size(), "the previous image");

        // Another brush or draw would put the old layer in the wrong place.
        let moved = brush(233, 232, 10.0, BrushMode::Lighten);
        assert!(
            renderer.brush_preview_layer(&moved, &draw).is_none(),
            "a moved brush in the gap"
        );
        let panned = draw_of((201, 200, 64, 64), 1);
        assert!(
            renderer.brush_preview_layer(&spec, &panned).is_none(),
            "a panned draw in the gap"
        );

        // The new frame's first publish builds from its own samples.
        let frame_job = renderer.request_frame(&draw).expect("frame job");
        let samples = publish_pattern(&mut renderer, &frame_job, 5);
        let (_, rebuilt_rect) = renderer
            .brush_preview_layer(&spec, &draw)
            .expect("rebuilt after the publish");
        assert_eq!(rebuilt_rect, rect, "the same brush lands in the same place");
        let grids = renderer.brush_preview_grids(&spec).expect("answers");
        assert_eq!(grids.source.samples, samples, "the new frame is the source");
    }

    /// A renderer whose backdrop tier answers `spec` at `draw`, stepped to
    /// another frame whose exact pane has published and whose backdrop has not.
    fn stepped_to_exact_published_gap(
        shared: Shared,
        spec: &BrushPreviewSpec,
        draw: &PaneDraw,
    ) -> CanvasRenderer {
        let other_frame = other_512_frame();
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        publish_all(&mut renderer);
        assert!(
            renderer.brush_preview_layer(spec, draw).is_some(),
            "both backdrops published"
        );
        renderer
            .set_frame(&other_frame, None, crate::job::host_budget())
            .expect("the other frame opens");
        let job = renderer
            .request_frame(&draw_of((200, 200, 64, 64), 1))
            .expect("frame job");
        publish_pattern(&mut renderer, &job, 5);
        renderer
    }

    #[test]
    fn brush_preview_keeps_the_layer_until_the_new_source_can_be_drawn() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let spec = brush(24, 24, 10.0, BrushMode::Lighten);
        let draw = draw_of((0, 0, SIDE, SIDE), 8);
        let other_frame = other_512_frame();
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        publish_all(&mut renderer);
        assert_eq!(
            renderer.brush_preview_grids(&spec).expect("answers").tier,
            PreviewTier::Backdrop,
            "the disc is outside the exact panes"
        );
        let (image, rect) = renderer
            .brush_preview_layer(&spec, &draw)
            .expect("both backdrops published");

        renderer
            .set_frame(&other_frame, None, crate::job::host_budget())
            .expect("the other frame opens");
        let (kept, kept_rect) = renderer
            .brush_preview_layer(&spec, &draw)
            .expect("the previous layer stays after the source step");
        assert_eq!((kept.size(), kept_rect), (image.size(), rect));

        let job = renderer
            .request_frame(&draw_of((200, 200, 64, 64), 1))
            .expect("frame job");
        publish_pattern(&mut renderer, &job, 5);
        let (kept, kept_rect) = renderer
            .brush_preview_layer(&spec, &draw)
            .expect("the previous layer stays after the exact frame publish");
        assert_eq!((kept.size(), kept_rect), (image.size(), rect));

        let job = renderer
            .request_frame_backdrop(&draw_of((0, 0, SIDE, SIDE), 4))
            .expect("frame backdrop job");
        let samples = publish_pattern(&mut renderer, &job, 6);
        assert!(
            renderer.brush_preview_layer(&spec, &draw).is_some(),
            "a layer from the new source"
        );
        let grids = renderer.brush_preview_grids(&spec).expect("answers");
        assert_eq!(grids.tier, PreviewTier::Backdrop);
        assert_eq!(
            grids.source.samples, samples,
            "the new backdrop is the source"
        );

        // The kept layer never outlives a changed brush or draw. Each check
        // starts from its own gap, since an answer replaces the memo.
        let mut gap = stepped_to_exact_published_gap(shared, &spec, &draw);
        let moved = brush(25, 24, 10.0, BrushMode::Lighten);
        assert!(
            gap.brush_preview_layer(&moved, &draw).is_none(),
            "a moved brush in the gap"
        );
        let mut gap = stepped_to_exact_published_gap(shared, &spec, &draw);
        let panned = draw_of((8, 0, SIDE - 8, SIDE), 8);
        assert!(
            gap.brush_preview_layer(&spec, &panned).is_none(),
            "a panned draw in the gap"
        );
    }

    #[test]
    fn brush_preview_draws_the_ring_alone_without_retained_samples() {
        let draw = draw_of((200, 200, 64, 64), 1);
        let spec = brush(232, 232, 10.0, BrushMode::Lighten);
        let mut bare = CanvasRenderer::new();
        assert!(
            bare.brush_preview_layer(&spec, &draw).is_none(),
            "no device"
        );

        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        assert!(
            renderer.brush_preview_layer(&spec, &draw).is_none(),
            "before any publish"
        );

        publish_exact(&mut renderer, &draw);
        renderer.clear_frame();
        assert!(
            renderer.brush_preview_layer(&spec, &draw).is_none(),
            "after clear_frame, nothing built yet"
        );
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        publish_exact(&mut renderer, &draw);
        assert!(renderer.brush_preview_layer(&spec, &draw).is_some());
        renderer.clear_planes();
        assert!(
            renderer.brush_preview_layer(&spec, &draw).is_none(),
            "after clear_planes the layer goes, the frame still holds samples"
        );
        renderer.clear_frame();
        assert!(
            renderer.brush_preview_layer(&spec, &draw).is_none(),
            "nothing left to keep"
        );
        let mut detached = renderer_with(shared, &fixture_512_frame());
        publish_exact(&mut detached, &draw);
        assert!(detached.brush_preview_layer(&spec, &draw).is_some());
        detached.detach_device();
        assert!(
            detached.brush_preview_layer(&spec, &draw).is_none(),
            "after the device detaches"
        );

        // A disc near the image's lower-right corner ends at the image edge.
        let corner = draw_of((448, 448, 64, 64), 1);
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        publish_exact(&mut renderer, &corner);
        let near = brush(505, 505, 10.0, BrushMode::Lighten);
        let (_, rect) = renderer
            .brush_preview_layer(&near, &corner)
            .expect("the corner brush draws");
        let edge = corner.place((0, 0, SIDE, SIDE));
        assert_eq!(
            (rect.0 + rect.2, rect.1 + rect.3),
            (edge.0 + edge.2, edge.1 + edge.3),
            "the layer ends at the image's placed edge"
        );

        // A disc outside the exact panes but inside both backdrops.
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        publish_all(&mut renderer);
        let outside = brush(24, 24, 10.0, BrushMode::Lighten);
        let backdrop_draw = draw_of((0, 0, SIDE, SIDE), 8);
        assert!(
            renderer
                .brush_preview_layer(&outside, &backdrop_draw)
                .is_some(),
            "built from the backdrops"
        );
    }

    #[test]
    fn retained_query_falls_back_to_the_backdrops_then_to_nothing() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        let published = publish_all(&mut renderer);
        let tier = |renderer: &CanvasRenderer, spec: &BrushPreviewSpec| {
            renderer.brush_preview_grids(spec).map(|grids| grids.tier)
        };

        let inside = brush(232, 232, 10.0, BrushMode::Lighten);
        let grids = renderer.brush_preview_grids(&inside).expect("answers");
        assert_eq!(grids.tier, PreviewTier::Exact);
        assert_eq!(grids.result.samples, published.composite);
        assert_eq!(grids.source.samples, published.frame);

        // 14 px from the exact `src` edge: Lighten fits, Detail's reach does not.
        let near_edge = |mode| brush(150, 232, 10.0, mode);
        assert_eq!(
            tier(&renderer, &near_edge(BrushMode::Lighten)),
            Some(PreviewTier::Exact)
        );
        let detail = near_edge(BrushMode::Detail);
        let grids = renderer.brush_preview_grids(&detail).expect("a backdrop");
        assert_eq!(grids.tier, PreviewTier::Backdrop);

        let outside = brush(20, 20, 5.0, BrushMode::Lighten);
        let grids = renderer.brush_preview_grids(&outside).expect("a backdrop");
        assert_eq!(grids.tier, PreviewTier::Backdrop);
        assert_eq!(grids.result.samples, published.composite_backdrop);
        assert_eq!(grids.source.samples, published.frame_backdrop);
        assert_eq!(
            (grids.result.step.get(), grids.source.step.get()),
            (8, 4),
            "each half keeps its own step"
        );
        assert_eq!(tuple(grids.result.rect), (0, 0, SIDE, SIDE));
        assert_eq!(tuple(grids.source.rect), (0, 0, SIDE, SIDE));
        assert_ne!(published.frame, published.frame_backdrop);

        // No backdrops: a brush outside the exact panes finds nothing, and so
        // does one whose backdrop pair is incomplete.
        let mut exact_only = renderer_with(shared, &fixture_512_frame());
        let visible = draw_of((200, 200, 64, 64), 1);
        let job = exact_only.request_frame(&visible).expect("frame job");
        publish_pattern(&mut exact_only, &job, 1);
        let job = exact_only
            .request_planes(&visible, None, None)
            .expect("job");
        publish_pattern(&mut exact_only, &job, 2);
        assert_eq!(tier(&exact_only, &inside), Some(PreviewTier::Exact));
        assert_eq!(tier(&exact_only, &outside), None);
        let job = exact_only
            .request_plane_backdrop(&draw_of((0, 0, SIDE, SIDE), 8), None, None)
            .expect("composite backdrop job");
        publish_pattern(&mut exact_only, &job, 4);
        assert_eq!(tier(&exact_only, &outside), None, "no frame backdrop");
    }

    #[test]
    fn a_frame_change_keeps_the_previous_image_until_the_new_one_publishes() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        let draw = draw_of((200, 200, 64, 64), 2);
        let backdrop_draw = draw_of((0, 0, SIDE, SIDE), 4);
        let job = renderer.request_frame(&draw).expect("frame job");
        publish_pattern(&mut renderer, &job, 1);
        let job = renderer
            .request_frame_backdrop(&backdrop_draw)
            .expect("frame backdrop job");
        publish_pattern(&mut renderer, &job, 2);
        let rects = |renderer: &CanvasRenderer| {
            [
                renderer.placement(Pane::Frame, &draw),
                renderer.backdrop_placement(Pane::Frame, &backdrop_draw),
            ]
            .map(|placed| placed.map(|(_, rect)| rect))
        };
        let before = rects(&renderer);
        assert!(before.iter().all(Option::is_some), "both panes hold images");
        let in_flight = renderer
            .request_frame(&draw_of((300, 300, 64, 64), 1))
            .expect("a job for another rect");

        renderer
            .set_frame(&other_512_frame(), None, crate::job::host_budget())
            .expect("the other frame opens");

        assert_eq!(
            rects(&renderer),
            before,
            "the previous images stay where they were"
        );
        assert!(
            renderer
                .publish_edited(&in_flight, &mut Vec::new(), &[], &[], None)
                .is_none(),
            "a job issued before the change is refused"
        );
        assert!(
            renderer
                .brush_preview_grids(&brush(232, 232, 10.0, BrushMode::Lighten))
                .is_none(),
            "stale samples are no brush source"
        );
        let job = renderer
            .request_frame(&draw)
            .expect("the stale pane is requested again");
        let backdrop_job = renderer
            .request_frame_backdrop(&backdrop_draw)
            .expect("the stale backdrop is requested again");
        let samples = publish_pattern(&mut renderer, &job, 3);
        publish_pattern(&mut renderer, &backdrop_job, 4);
        assert_eq!(renderer.frame_pane.retained, samples, "the new pixels");
        assert!(
            renderer.request_frame(&draw).is_none(),
            "the published pane covers the draw again"
        );
        assert!(
            renderer.request_frame_backdrop(&backdrop_draw).is_none(),
            "and so does the backdrop"
        );
    }

    #[test]
    fn a_failed_or_resized_frame_change_empties_the_frame_pane() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let draw = draw_of((200, 200, 64, 64), 1);
        let backdrop_draw = draw_of((0, 0, SIDE, SIDE), 4);
        let missing = PathBuf::from("no-such-frame.tif");
        let resized = fixture_frame();
        let attempts: [(&str, &Path, bool); 2] =
            [("missing", &missing, false), ("resized", &resized, true)];
        for (name, path, opens) in attempts {
            let mut renderer = renderer_with(shared, &fixture_512_frame());
            let job = renderer.request_frame(&draw).expect("frame job");
            publish_pattern(&mut renderer, &job, 1);
            let job = renderer
                .request_frame_backdrop(&backdrop_draw)
                .expect("frame backdrop job");
            publish_pattern(&mut renderer, &job, 2);

            let opened = renderer.set_frame(path, None, crate::job::host_budget());

            assert_eq!(opened.is_ok(), opens, "{name}");
            assert!(renderer.placement(Pane::Frame, &draw).is_none(), "{name}");
            assert!(
                renderer
                    .backdrop_placement(Pane::Frame, &backdrop_draw)
                    .is_none(),
                "{name}"
            );
        }
    }

    #[test]
    fn a_reset_or_stale_job_leaves_no_retained_samples() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let spec = brush(232, 232, 10.0, BrushMode::Lighten);
        let other_frame = other_512_frame();
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let other_planes = scratch.path().join("composite.tif");
        std::fs::copy(composite_file(), &other_planes).expect("the composite copies");

        type Reset<'a> = Box<dyn Fn(&mut CanvasRenderer) + 'a>;
        let resets: [(&str, Reset, [bool; 4]); 5] = [
            (
                "set_frame",
                Box::new(|r| {
                    r.set_frame(&other_frame, None, crate::job::host_budget())
                        .expect("frame opens");
                }),
                [false, true, false, true],
            ),
            (
                "clear_frame",
                Box::new(|r| r.clear_frame()),
                [false, true, false, true],
            ),
            (
                "set_planes",
                Box::new(|r| r.set_planes(&other_planes, None).expect("composite opens")),
                [true, false, true, false],
            ),
            (
                "clear_planes",
                Box::new(|r| r.clear_planes()),
                [true, false, true, false],
            ),
            ("detach_device", Box::new(|r| r.detach_device()), [false; 4]),
        ];
        for (name, reset, kept) in resets {
            let mut renderer = renderer_with(shared, &fixture_512_frame());
            publish_all(&mut renderer);
            assert!(retained_lengths(&renderer).iter().all(|&len| len > 0));
            assert!(renderer.brush_preview_grids(&spec).is_some(), "{name}");
            reset(&mut renderer);
            let lengths = retained_lengths(&renderer);
            for (i, (len, keep)) in lengths.iter().zip(kept).enumerate() {
                assert_eq!(
                    *len > 0,
                    keep,
                    "{name}: texture {i} (frame, composite, backdrops)"
                );
            }
            assert!(renderer.brush_preview_grids(&spec).is_none(), "{name}");
        }

        // A job issued before the reset and published after it keeps nothing.
        let visible = draw_of((200, 200, 64, 64), 1);
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        let frame_job = renderer.request_frame(&visible).expect("frame job");
        let frame_backdrop_job = renderer
            .request_frame_backdrop(&draw_of((0, 0, SIDE, SIDE), 4))
            .expect("frame backdrop job");
        let composite_job = renderer.request_planes(&visible, None, None).expect("job");
        renderer
            .set_frame(&other_frame, None, crate::job::host_budget())
            .expect("frame opens");
        renderer.clear_planes();
        for job in [&frame_job, &frame_backdrop_job, &composite_job] {
            let (width, height) = job.draw.extent();
            let samples = pattern(width as usize * height as usize * 3, 5);
            assert!(
                renderer
                    .publish_edited(job, &mut samples.to_vec(), &[], &[], None)
                    .is_none(),
                "{:?}",
                job.pane
            );
        }
        assert_eq!(retained_lengths(&renderer), [0; 4]);

        // A job a newer one superseded is refused too.
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        let old = renderer.request_frame(&visible).expect("frame job");
        let newer = renderer
            .request_frame(&draw_of((300, 300, 64, 64), 1))
            .expect("frame job");
        let kept = publish_pattern(&mut renderer, &newer, 6);
        let stale = pattern(
            old.draw.extent().0 as usize * old.draw.extent().1 as usize * 3,
            7,
        );
        assert!(
            renderer
                .publish_edited(&old, &mut stale.to_vec(), &[], &[], None)
                .is_none()
        );
        assert_eq!(renderer.frame_pane.retained, kept);
    }

    #[test]
    fn retained_query_clips_at_the_image_edge_and_needs_a_publish() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        // Exact panes at the top-left and the bottom-right corner.
        for (corner, spec_at) in [(0, 3), (448, 508)] {
            let mut renderer = renderer_with(shared, &fixture_512_frame());
            let visible = draw_of((corner, corner, 64, 64), 1);
            let job = renderer.request_frame(&visible).expect("frame job");
            publish_pattern(&mut renderer, &job, 1);
            let job = renderer.request_planes(&visible, None, None).expect("job");
            publish_pattern(&mut renderer, &job, 2);
            for mode in [BrushMode::Lighten, BrushMode::Detail] {
                let spec = brush(spec_at, spec_at, 12.0, mode);
                let grids = renderer.brush_preview_grids(&spec).unwrap_or_else(|| {
                    panic!("{mode:?} at {spec_at}: clipped to the image, still answered")
                });
                assert_eq!(grids.tier, PreviewTier::Exact);
            }
        }

        // No device: nothing to publish, nothing to answer.
        let mut no_device = CanvasRenderer::new();
        no_device
            .set_frame(&fixture_512_frame(), None, crate::job::host_budget())
            .expect("frame opens");
        no_device
            .set_planes(&composite_file(), None)
            .expect("composite opens");
        let spec = brush(232, 232, 10.0, BrushMode::Lighten);
        assert!(no_device.brush_preview_grids(&spec).is_none());
        assert!(
            no_device
                .request_frame(&draw_of((200, 200, 64, 64), 1))
                .is_none()
        );

        // A publish that returns `None` retains nothing.
        let mut with_device = renderer_with(shared, &fixture_512_frame());
        let job = with_device
            .request_frame(&draw_of((200, 200, 64, 64), 1))
            .expect("frame job");
        let samples = pattern(192 * 192 * 3, 8);
        assert!(
            no_device
                .publish_edited(&job, &mut samples.to_vec(), &[], &[], None)
                .is_none()
        );
        assert_eq!(retained_lengths(&no_device), [0; 4]);
        assert!(
            with_device.brush_preview_grids(&spec).is_none(),
            "no publish yet"
        );
    }

    #[test]
    fn retained_composite_ignores_the_overlay_and_follows_the_generation() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        let overlay = crate::canvas::OverlayDraw::for_opacity(8, 0.5);
        let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
        let visible = draw_of((200, 200, 64, 64), 1);
        let mut publish = |tiles: &crate::canvas::ResidentTiles, seed: u32| {
            let job = renderer
                .request_planes(&visible, Some(tiles.generation()), Some(&overlay))
                .expect("composite job");
            assert!(job.state.overlay.is_some());
            let (width, height) = job.draw.extent();
            let texels = width as usize * height as usize;
            let sealed = pattern(texels * 3, seed);
            let colors = vec![[255u8, 0, 0]; texels];
            let view = EditedView { tiles };
            assert!(
                renderer
                    .publish_edited(&job, &mut sealed.clone(), &colors, &[], Some(&view))
                    .is_some()
            );
            let (x, y, w, h) = job.draw.src;
            let mut merged = sealed.clone();
            crate::canvas::overlay_edited(
                &mut merged,
                Rect::new(x, y, w, h),
                job.draw.step,
                3,
                tiles,
                None,
            );
            (sealed, merged, renderer.composite_pane.retained.clone())
        };

        tiles.install(Rect::new(224, 224, 8, 8), &vec![65_000u16; 8 * 8 * 3]);
        let (sealed, merged, retained) = publish(&tiles, 1);
        assert_ne!(merged, sealed);
        assert_eq!(retained, merged, "the merged samples, not overlay colours");

        tiles.install(Rect::new(240, 240, 8, 8), &vec![1_000u16; 8 * 8 * 3]);
        let (_, newer, retained) = publish(&tiles, 1);
        assert_ne!(newer, merged);
        assert_eq!(retained, newer, "a newer generation replaces the copy");
    }

    /// Publishes the sealed `pattern` over `tiles` as the composite pane's
    /// exact view of `draw`, under `overlay`, and returns the sealed samples.
    fn publish_over(
        renderer: &mut CanvasRenderer,
        draw: &PaneDraw,
        tiles: &crate::canvas::ResidentTiles,
        overlay: Option<&crate::canvas::OverlayDraw>,
    ) -> Vec<u16> {
        let job = renderer
            .request_planes(draw, Some(tiles.generation()), overlay)
            .expect("composite job");
        let (width, height) = job.draw.extent();
        let texels = width as usize * height as usize;
        let sealed = pattern(texels * 3, 5);
        let colors = if overlay.is_some() {
            vec![[255u8, 0, 0]; texels]
        } else {
            Vec::new()
        };
        let view = EditedView { tiles };
        assert!(
            renderer
                .publish_edited(&job, &mut sealed.clone(), &colors, &[], Some(&view))
                .is_some(),
            "the job publishes"
        );
        sealed
    }

    fn install_pattern(
        tiles: &mut crate::canvas::ResidentTiles,
        (x, y, width, height): (u32, u32, u32, u32),
        seed: u32,
    ) {
        tiles.install(
            Rect::new(x, y, width, height),
            &pattern((width * height * 3) as usize, seed),
        );
    }

    /// Drains `tiles`' install log into the renderer's in-place publish.
    fn publish_logged(
        renderer: &mut CanvasRenderer,
        tiles: &mut crate::canvas::ResidentTiles,
        overlay: Option<&OverlayDraw>,
    ) -> Option<u64> {
        let regions = tiles.take_rendered_regions();
        let view = EditedView { tiles };
        match renderer.publish_installed(&regions, tiles.generation(), overlay, &view)? {
            InstallResult::Shown(generation) => Some(generation),
            InstallResult::Patch(_) => panic!("a patch read where the installs show at once"),
        }
    }

    fn composite_bytes(shared: Shared, renderer: &CanvasRenderer) -> Option<Vec<u8>> {
        let texture = renderer.composite_pane.display_texture.as_ref()?;
        Some(
            focusforge_gpu::display::read_display_texture(shared.device(), shared.queue(), texture)
                .expect("the display texture reads back"),
        )
    }

    /// The draw whose guarded view reaches the image's right and bottom edge.
    fn corner_draw(step: u32) -> PaneDraw {
        let side = 40 * step;
        draw_of((SIDE - side, SIDE - side, side, side), step)
    }

    #[test]
    fn changed_area_publish_matches_the_full_publish() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        for step in [1u32, 3] {
            let draw = corner_draw(step);
            let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
            let mut in_place = renderer_with(shared, &fixture_512_frame());
            let sealed = publish_over(&mut in_place, &draw, &tiles, None);
            let (x, y, ..) = in_place
                .composite_pane
                .coverage
                .as_ref()
                .expect("covered")
                .0;
            let installs = [
                ("off the lattice", (x + 7, y + 10, 10, 9)),
                (
                    "across the view's edge",
                    (x.saturating_sub(6), y + 30, 20, 8),
                ),
                ("at the image's corner", (SIDE - 9, SIDE - 7, 9, 7)),
            ];
            for (at, (label, region)) in installs.into_iter().enumerate() {
                install_pattern(&mut tiles, region, 10 + at as u32);
                assert_eq!(
                    publish_logged(&mut in_place, &mut tiles, None),
                    Some(tiles.generation()),
                    "step {step}, {label}: the generation it advanced to"
                );
            }

            let mut full = renderer_with(shared, &fixture_512_frame());
            assert_eq!(publish_over(&mut full, &draw, &tiles, None), sealed);
            assert_ne!(full.composite_pane.retained, sealed, "the installs show");
            assert_eq!(
                in_place.composite_pane.retained, full.composite_pane.retained,
                "step {step}: the retained samples"
            );
            assert!(
                composite_bytes(shared, &in_place) == composite_bytes(shared, &full),
                "step {step}: the texture bytes"
            );
            assert_eq!(
                in_place.composite_pane.coverage, full.composite_pane.coverage,
                "step {step}: the coverage"
            );
        }
        overlay_on_matches_the_full_publish(shared);
        normal_ticks_match_the_full_publish(shared);
    }

    #[test]
    fn an_install_inside_the_view_reads_nothing_new() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let draw = corner_draw(1);
        let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        publish_over(&mut renderer, &draw, &tiles, None);

        install_pattern(&mut tiles, (470, 470, 12, 12), 3);
        let generation = tiles.generation();
        assert!(
            renderer
                .request_planes(&draw, Some(generation), None)
                .is_some(),
            "without the in-place publish the install asks for a whole-view read"
        );
        assert_eq!(
            publish_logged(&mut renderer, &mut tiles, None),
            Some(generation)
        );
        assert!(
            renderer
                .request_planes(&draw, Some(generation), None)
                .is_none(),
            "after it the pane covers the draw"
        );
    }

    #[test]
    fn changed_area_publish_falls_back_when_the_pane_cannot_take_it() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let draw = corner_draw(1);
        let overlay = crate::canvas::OverlayDraw::for_opacity(8, 0.5);
        let covered = |overlay: Option<&crate::canvas::OverlayDraw>| {
            let tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
            let mut renderer = renderer_with(shared, &fixture_512_frame());
            publish_over(&mut renderer, &draw, &tiles, overlay);
            (renderer, tiles)
        };
        let region = (470, 470, 12, 12);
        let check = |label: &str,
                     renderer: &mut CanvasRenderer,
                     tiles: &mut crate::canvas::ResidentTiles,
                     overlay_on: Option<&crate::canvas::OverlayDraw>,
                     regions: Option<Vec<Rect>>| {
            let before = (
                renderer.composite_pane.coverage.clone(),
                composite_bytes(shared, renderer),
                renderer.composite_pane.retained.clone(),
            );
            let regions = regions.unwrap_or_else(|| tiles.take_rendered_regions());
            let view = EditedView { tiles };
            assert!(
                renderer
                    .publish_installed(&regions, tiles.generation(), overlay_on, &view)
                    .is_none(),
                "{label}"
            );
            let after = (
                renderer.composite_pane.coverage.clone(),
                composite_bytes(shared, renderer),
                renderer.composite_pane.retained.clone(),
            );
            assert!(before == after, "{label}: the pane is left as it was");
            if renderer.composite_pane.coverage.is_some() && !renderer.composite_pane.stale {
                let generation = tiles.generation();
                let job = renderer
                    .request_planes(&draw, Some(generation), None)
                    .or_else(|| renderer.request_planes(&draw, Some(generation), Some(&overlay)));
                assert!(job.is_some(), "{label}: the whole-view read follows");
            }
        };

        let mut renderer = renderer_with(shared, &fixture_512_frame());
        let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
        install_pattern(&mut tiles, region, 1);
        check("no coverage yet", &mut renderer, &mut tiles, None, None);

        let (mut renderer, mut tiles) = covered(None);
        install_pattern(&mut tiles, region, 1);
        check(
            "the overlay is on",
            &mut renderer,
            &mut tiles,
            Some(&overlay),
            None,
        );

        let (mut renderer, mut tiles) = covered(Some(&overlay));
        install_pattern(&mut tiles, region, 1);
        check(
            "the coverage holds an overlay",
            &mut renderer,
            &mut tiles,
            None,
            None,
        );

        let (mut renderer, mut tiles) = covered(None);
        install_pattern(&mut tiles, region, 1);
        install_pattern(&mut tiles, (480, 480, 8, 8), 2);
        let mut regions = tiles.take_rendered_regions();
        regions.remove(0);
        check(
            "a generation gap",
            &mut renderer,
            &mut tiles,
            None,
            Some(regions),
        );
        publish_over(&mut renderer, &draw, &tiles, None);
        assert!(
            renderer.pending_installs.is_empty(),
            "the full publish settles the offered installs"
        );

        let (mut renderer, _) = covered(None);
        let mut newer = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
        install_pattern(&mut newer, region, 1);
        check(
            "tiles of a newer edit session",
            &mut renderer,
            &mut newer,
            None,
            None,
        );

        let (mut renderer, mut tiles) = covered(None);
        let stamp = renderer.next_stamp();
        renderer.composite_pane.retire(stamp);
        install_pattern(&mut tiles, region, 1);
        check("a stale pane", &mut renderer, &mut tiles, None, None);

        let (mut renderer, mut tiles) = covered(None);
        install_pattern(&mut tiles, (0, 0, 8, 8), 1);
        let before = composite_bytes(shared, &renderer);
        let generation = tiles.generation();
        assert_eq!(
            publish_logged(&mut renderer, &mut tiles, None),
            Some(generation),
            "a region outside the covered view"
        );
        assert!(
            before == composite_bytes(shared, &renderer),
            "it changes no texel"
        );
        assert_eq!(
            renderer
                .composite_pane
                .coverage
                .as_ref()
                .map(|(.., state)| state.generation),
            Some(Some(generation)),
            "it advances the coverage"
        );
        let moved = draw_of((0, 0, 64, 64), 1);
        assert!(
            renderer
                .request_planes(&moved, Some(generation), None)
                .is_some(),
            "a draw outside the coverage still reads"
        );
        let coarser = corner_draw(2);
        assert!(
            renderer
                .request_planes(&coarser, Some(generation), None)
                .is_some(),
            "a draw at another step still reads"
        );
        overlay_patch_falls_back(shared);
    }

    fn lighten_origin() -> crate::canvas::SharedOrigin {
        crate::canvas::SharedOrigin(Arc::new(
            crate::job::OriginReaders::open(
                &composite_file(),
                crate::job::FrameSource::Open {
                    frames: vec![fixture_512_frame(), other_512_frame()],
                    budget: crate::job::host_budget(),
                    precision: Default::default(),
                },
                crate::job::Registration::default(),
            )
            .expect("the origin readers open"),
        ))
    }

    /// A renderer with the golden Z-Map open besides [`renderer_with`]'s
    /// composite, and the colour table length its indices need.
    fn renderer_with_zmap(shared: Shared) -> (CanvasRenderer, u32) {
        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        let (composite, zmap) = golden_plane_files(&fixtures);
        let mut renderer = renderer_with(shared, &fixture_512_frame());
        renderer
            .set_planes(&composite, Some(&zmap))
            .expect("the planes open");
        let sources = renderer.zmap.as_ref().expect("Z-Map").info().frame_count();
        (renderer, sources)
    }

    /// The overlay of a Normal and a Darken stroke and, from `len` on, a
    /// dragged Lighten stroke over the first `len` points of `path`.
    fn stroke_overlay(
        origin: &crate::canvas::SharedOrigin,
        sources: u32,
        radius: f32,
        path: &[Point],
        len: Option<usize>,
    ) -> OverlayDraw {
        let mut ops = vec![Op::frame_stroke(
            0,
            vec![Point { x: 300, y: 300 }, Point { x: 480, y: 470 }],
            5.0,
            0.3,
        )];
        ops.push(Op::BrushStroke {
            source: crate::job::StrokeSource::Frame(1),
            path: [(466, 484), (490, 490), (470, 506), (508, 508)]
                .map(|(x, y)| Point { x, y })
                .to_vec(),
            radius: 8.0,
            softness: 0.3,
            mode: BrushMode::Darken,
            opacity: 1.0,
        });
        if let Some(len) = len {
            ops.push(Op::BrushStroke {
                source: crate::job::StrokeSource::Frame(1),
                path: path[..len].to_vec(),
                radius,
                softness: 0.3,
                mode: BrushMode::Lighten,
                opacity: 1.0,
            });
        }
        let mut draw = OverlayDraw::for_opacity(sources, 0.5);
        draw.ops = ops.into();
        draw.origin = Some(origin.clone());
        draw.ops_key = crate::canvas::OpsKey {
            base: 41,
            live: len.map(|len| (7, len)),
            landed: None,
        };
        draw
    }

    /// The colour of the checkpoint [`with_live_mode`] paints from.
    const AMBER: [u8; 3] = [250, 190, 10];

    /// `overlay` with its last op painting `mode` from `source`; a checkpoint
    /// source also gets its colour.
    fn with_live_mode(
        overlay: &OverlayDraw,
        mode: BrushMode,
        source: crate::job::StrokeSource,
    ) -> OverlayDraw {
        let mut draw = overlay.clone();
        let mut ops = overlay.ops.to_vec();
        let Some(Op::BrushStroke {
            source: live_source,
            mode: live_mode,
            ..
        }) = ops.last_mut()
        else {
            panic!("an overlay with a dragged stroke");
        };
        if let crate::job::StrokeSource::Checkpoint(id) = &source {
            let mut colors = (*overlay.checkpoint_colors).clone();
            colors.insert(id.clone(), AMBER);
            draw.checkpoint_colors = Arc::new(colors);
        }
        *live_source = source;
        *live_mode = mode;
        draw.ops = ops.into();
        draw
    }

    /// [`publish_view`] under `overlay`.
    fn publish_whole(
        renderer: &mut CanvasRenderer,
        draw: &PaneDraw,
        tiles: &crate::canvas::ResidentTiles,
        overlay: &OverlayDraw,
    ) {
        publish_view(renderer, draw, tiles, Some(overlay));
    }

    /// The patch read issued for the installs logged in `tiles` under
    /// `overlay`.
    fn patch_job(
        renderer: &mut CanvasRenderer,
        tiles: &mut crate::canvas::ResidentTiles,
        overlay: &OverlayDraw,
    ) -> Option<PaneJob> {
        let regions = tiles.take_rendered_regions();
        let view = EditedView { tiles };
        let Some(InstallResult::Patch(job)) =
            renderer.publish_installed(&regions, tiles.generation(), Some(overlay), &view)
        else {
            return None;
        };
        Some(*job)
    }

    /// The patch read for the installs logged in `tiles` under `overlay`,
    /// and its result.
    fn patch_read(
        renderer: &mut CanvasRenderer,
        tiles: &mut crate::canvas::ResidentTiles,
        overlay: &OverlayDraw,
    ) -> Option<crate::canvas::Prepared> {
        crate::canvas::read_job(
            patch_job(renderer, tiles, overlay)?,
            Vec::new(),
            Vec::new(),
            &|| true,
        )
        .ok()
    }

    /// One tick of a dragged stroke: a label, the region installed and how
    /// many of the stroke's points are drawn.
    type Tick = (&'static str, Region, usize);

    /// A rect as `(x, y, width, height)`.
    type Region = (u32, u32, u32, u32);

    /// The dragged stroke's points and its ticks, for a view whose source
    /// origin is `(x, y)`.
    fn live_stroke_ticks((x, y): (u32, u32)) -> ([Point; 7], [Tick; 3]) {
        let point = |x: u32, y: u32| Point {
            x: x as i32,
            y: y as i32,
        };
        let path = [
            point(x + 8, y + 12),
            point(x + 14, y + 14),
            point(x + 3, y + 34),
            point(x.saturating_sub(2), y + 34),
            point(SIDE - 6, SIDE - 5),
            point(SIDE - 3, SIDE - 4),
            point(SIDE - 2, SIDE - 3),
        ];
        let ticks = [
            ("off the lattice", (x + 7, y + 10, 10, 9), 2),
            (
                "across the view's edge",
                (x.saturating_sub(6), y + 30, 20, 8),
                4,
            ),
            ("at the image's corner", (SIDE - 9, SIDE - 7, 9, 7), 6),
        ];
        (path, ticks)
    }

    fn overlay_on_matches_the_full_publish(shared: Shared) {
        for step in [1u32, 3] {
            let draw = corner_draw(step);
            let origin = lighten_origin();
            let (mut in_place, sources) = renderer_with_zmap(shared);
            let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
            let bare = stroke_overlay(&origin, sources, 6.0, &[], None);
            publish_whole(&mut in_place, &draw, &tiles, &bare);
            let (x, y, ..) = in_place
                .composite_pane
                .coverage
                .as_ref()
                .expect("covered")
                .0;
            let (path, ticks) = live_stroke_ticks((x, y));
            let mut overlay = bare;
            for (at, (label, region, len)) in ticks.into_iter().enumerate() {
                install_pattern(&mut tiles, region, 10 + at as u32);
                overlay = stroke_overlay(&origin, sources, 6.0, &path, Some(len));
                let generation = tiles.generation();
                let regions = tiles.take_rendered_regions();
                let view = EditedView { tiles: &tiles };
                let Some(InstallResult::Patch(job)) =
                    in_place.publish_installed(&regions, generation, Some(&overlay), &view)
                else {
                    panic!("step {step}, {label}: the installs ask for a patch read");
                };
                assert!(
                    in_place
                        .request_planes(&draw, Some(generation), Some(&overlay))
                        .is_none(),
                    "step {step}, {label}: no whole-view read while the patch is in flight"
                );
                let mut prepared = crate::canvas::read_job(*job, Vec::new(), Vec::new(), &|| true)
                    .expect("the patch reads");
                assert_eq!(
                    in_place.publish_for_generation(
                        &prepared.job,
                        &mut prepared.samples,
                        &prepared.colors,
                        &prepared.weights,
                        Some(&view)
                    ),
                    Some(generation),
                    "step {step}, {label}: the generation the patch shows"
                );
                let longer = stroke_overlay(&origin, sources, 6.0, &path, Some(len + 1));
                for (when, shown) in [("landed", &overlay), ("a grown path", &longer)] {
                    assert!(
                        in_place
                            .request_planes(&draw, Some(generation), Some(shown))
                            .is_none(),
                        "step {step}, {label}: no whole-view read, patch {when}"
                    );
                }
            }

            let (mut full, _) = renderer_with_zmap(shared);
            publish_whole(&mut full, &draw, &tiles, &overlay);
            assert_eq!(
                in_place.composite_pane.retained, full.composite_pane.retained,
                "step {step}: the retained samples"
            );
            assert!(
                composite_bytes(shared, &in_place) == composite_bytes(shared, &full),
                "step {step}: the texture bytes"
            );
            assert_eq!(
                in_place.composite_pane.coverage, full.composite_pane.coverage,
                "step {step}: the coverage"
            );

            let mut without_darken = overlay.clone();
            without_darken.ops = overlay
                .ops
                .iter()
                .filter(|op| {
                    !matches!(
                        op,
                        Op::BrushStroke {
                            mode: BrushMode::Darken,
                            ..
                        }
                    )
                })
                .cloned()
                .collect::<Vec<_>>()
                .into();
            assert_ne!(without_darken.ops.len(), overlay.ops.len());
            let (mut plain, _) = renderer_with_zmap(shared);
            publish_whole(&mut plain, &draw, &tiles, &without_darken);
            assert!(
                composite_bytes(shared, &plain) != composite_bytes(shared, &full),
                "step {step}: the Darken stroke shows"
            );
        }
    }

    /// A focus peaking overlay over a map whose weight differs between
    /// neighbouring texels on both axes, so a misplaced weight shows.
    fn peaking_overlay(dir: &Path) -> OverlayDraw {
        let scratch =
            focusforge_core::tile::ScratchDir::create_in(dir).expect("a scratch directory");
        let path = scratch.path().join("weights.tif");
        let mut writer = TiffWriter::create(
            &path,
            TiffSpec {
                width: SIDE,
                height: SIDE,
                samples_per_pixel: 1,
                description: None,
            },
        )
        .expect("the map is created");
        let weights: Vec<u16> = (0..SIDE * SIDE)
            .map(|i| ((i % SIDE * 7 + i / SIDE * 13) % 256) as u16)
            .collect();
        writer
            .write_tile(Rect::new(0, 0, SIDE, SIDE), &weights)
            .expect("the map is written");
        writer.finish().expect("the map is finished");
        let weights = focusforge_core::io::TiffStack::open_files(std::slice::from_ref(&path))
            .expect("the map opens");
        let mut draw = OverlayDraw::for_opacity(2, 0.8);
        draw.peaking = Some(crate::canvas::SharedPeaking {
            map: Arc::new(crate::canvas::PeakingFile {
                weights,
                _scratch: scratch,
            }),
            tint: AMBER,
        });
        draw
    }

    #[test]
    fn peaking_partial_publishes_match_a_cold_publish() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let dir = tempfile::tempdir().expect("a directory");
        let overlay = peaking_overlay(dir.path());
        let renderer = || renderer_with(shared, &fixture_512_frame());
        let matches = |shown: &CanvasRenderer,
                       draw: &PaneDraw,
                       tiles: &crate::canvas::ResidentTiles,
                       what: &str| {
            assert_matches_cold(
                renderer(),
                shown,
                Pane::Composite,
                draw,
                Some(tiles),
                Some(&overlay),
                what,
            );
        };

        for step in [1u32, 3] {
            let draw = corner_draw(step);
            let mut shown = renderer();
            let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
            publish_view(&mut shown, &draw, &tiles, Some(&overlay));
            let weights = &shown.composite_pane.retained_weights;
            assert!(weights.windows(2).any(|pair| pair[0] != pair[1]));
            let (x, y, ..) = shown.composite_pane.coverage.as_ref().expect("covered").0;
            let region = (x + 7, y + 10, 21, 17);
            let rect = Rect::new(region.0, region.1, region.2, region.3);

            install_pattern(&mut tiles, region, 9);
            let generation = tiles.generation();
            let regions = tiles.take_rendered_regions();
            let view = EditedView { tiles: &tiles };
            assert!(
                matches!(
                    shown.publish_installed(&regions, generation, Some(&overlay), &view),
                    Some(InstallResult::Shown(_))
                ),
                "step {step}: an install recolours in place"
            );
            matches(&shown, &draw, &tiles, &format!("step {step}, in place"));

            for (label, restored) in [
                ("a patch in the view", rect),
                ("a patch outside the view", Rect::new(0, 0, 8, 8)),
            ] {
                let what = format!("step {step}, {label}");
                let mut before = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
                before.capture(&tiles, restored);
                tiles.restore(&before, restored);
                publish_pending(&mut shown, &draw, &mut tiles, Some(&overlay), &what);
                matches(&shown, &draw, &tiles, &what);
            }

            install_pattern(&mut tiles, region, 11);
            let what = format!("step {step}, in place after the patches");
            publish_pending(&mut shown, &draw, &mut tiles, Some(&overlay), &what);
            matches(&shown, &draw, &tiles, &what);
        }

        // Two exposed bands per pan; a step-3 view of a 512 px image reads whole.
        let tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
        let at = |x: u32, y: u32| draw_of((x, y, 64, 64), 1);
        for (label, draw) in [
            ("diagonal down right", at(270, 330)),
            ("diagonal up left", at(120, 100)),
        ] {
            let mut shown = renderer();
            publish_view(&mut shown, &at(200, 200), &tiles, Some(&overlay));
            let job = ask(
                &mut shown,
                Pane::Composite,
                &draw,
                Some(&tiles),
                Some(&overlay),
            )
            .expect("the pan reads");
            assert!(job.patch.is_some(), "{label}: only the exposed bands read");
            assert!(land(&mut shown, job, Some(&tiles)), "{label}: publishes");
            matches(&shown, &draw, &tiles, label);
        }
    }

    /// A back-and-forth path in the view whose source origin is `(x, y)`: it
    /// revisits its own area, crosses the view's edge and reaches the image's
    /// corner. Each segment comes with the region its tick installs.
    fn back_and_forth_ticks((x, y): (u32, u32)) -> (Vec<Point>, Vec<Region>) {
        let point = |x: u32, y: u32| Point {
            x: x as i32,
            y: y as i32,
        };
        let path = vec![
            point(x + 8, y + 12),
            point(x + 30, y + 14),
            point(x + 10, y + 16),
            point(x + 32, y + 18),
            point(x + 4, y + 18),
            point(x.saturating_sub(2), y + 30),
            point(SIDE - 6, SIDE - 5),
            point(SIDE - 2, SIDE - 3),
            point(x + 12, y + 20),
        ];
        let regions = path
            .windows(2)
            .map(|pair| {
                let low = |a: i32, b: i32| (a.min(b) - 8).max(0) as u32;
                let high = |a: i32, b: i32| ((a.max(b) + 8) as u32).min(SIDE);
                let (x0, y0) = (low(pair[0].x, pair[1].x), low(pair[0].y, pair[1].y));
                let (x1, y1) = (high(pair[0].x, pair[1].x), high(pair[0].y, pair[1].y));
                (x0, y0, x1 - x0, y1 - y0)
            })
            .collect();
        (path, regions)
    }

    /// Normal and Detail ticks of a dragged stroke, from a frame and from a
    /// checkpoint, show in place and equal a whole-view publish after each.
    fn normal_ticks_match_the_full_publish(shared: Shared) {
        use crate::job::StrokeSource::{Checkpoint, Frame};
        for step in [1u32, 3] {
            for (label, mode, source) in [
                ("Normal from a frame", BrushMode::Normal, Frame(2)),
                ("Detail from a frame", BrushMode::Detail, Frame(2)),
                (
                    "Normal from a checkpoint",
                    BrushMode::Normal,
                    Checkpoint("amber".to_string()),
                ),
            ] {
                let draw = corner_draw(step);
                let origin = lighten_origin();
                let (mut in_place, sources) = renderer_with_zmap(shared);
                assert!(sources > 2, "the Z-Map has a frame 2 to paint from");
                let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
                let bare = stroke_overlay(&origin, sources, 6.0, &[], None);
                publish_whole(&mut in_place, &draw, &tiles, &bare);
                let (x, y, ..) = in_place
                    .composite_pane
                    .coverage
                    .as_ref()
                    .expect("covered")
                    .0;
                let (path, regions) = back_and_forth_ticks((x, y));
                let mut overlay = bare.clone();
                for (at, region) in regions.into_iter().enumerate() {
                    let tick = format!("step {step}, {label}, tick {at}");
                    install_pattern(&mut tiles, region, 10 + at as u32);
                    overlay = with_live_mode(
                        &stroke_overlay(&origin, sources, 6.0, &path, Some(at + 2)),
                        mode,
                        source.clone(),
                    );
                    assert_eq!(
                        publish_logged(&mut in_place, &mut tiles, Some(&overlay)),
                        Some(tiles.generation()),
                        "{tick}: shown in place"
                    );
                    let (mut full, _) = renderer_with_zmap(shared);
                    publish_whole(&mut full, &draw, &tiles, &overlay);
                    assert_eq!(
                        in_place.composite_pane.retained, full.composite_pane.retained,
                        "{tick}: the retained samples"
                    );
                    assert!(
                        in_place.composite_pane.retained_colors
                            == full.composite_pane.retained_colors,
                        "{tick}: the retained colours"
                    );
                    assert!(
                        composite_bytes(shared, &in_place) == composite_bytes(shared, &full),
                        "{tick}: the texture bytes"
                    );
                    assert_eq!(
                        in_place.composite_pane.coverage, full.composite_pane.coverage,
                        "{tick}: the coverage"
                    );
                }
                let (mut without, _) = renderer_with_zmap(shared);
                publish_whole(&mut without, &draw, &tiles, &bare);
                let (mut full, _) = renderer_with_zmap(shared);
                publish_whole(&mut full, &draw, &tiles, &overlay);
                assert!(
                    composite_bytes(shared, &without) != composite_bytes(shared, &full),
                    "step {step}, {label}: the stroke shows"
                );
            }
        }
    }

    /// Each tick's patch is issued before the previous one lands, as the event
    /// loop delivers them: every patch still publishes, in order.
    #[test]
    fn overlapping_patches_publish_in_order() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        for step in [1u32, 3] {
            let draw = corner_draw(step);
            let origin = lighten_origin();
            let (mut in_place, sources) = renderer_with_zmap(shared);
            let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
            let bare = stroke_overlay(&origin, sources, 6.0, &[], None);
            publish_whole(&mut in_place, &draw, &tiles, &bare);
            let (x, y, ..) = in_place
                .composite_pane
                .coverage
                .as_ref()
                .expect("covered")
                .0;
            let (path, ticks) = live_stroke_ticks((x, y));
            let issue = |renderer: &mut CanvasRenderer,
                         tiles: &mut crate::canvas::ResidentTiles,
                         tick: usize| {
                let (_, region, len) = ticks[tick];
                install_pattern(tiles, region, 10 + tick as u32);
                let overlay = stroke_overlay(&origin, sources, 6.0, &path, Some(len));
                let generation = tiles.generation();
                let job = patch_job(renderer, tiles, &overlay).expect("a patch read");
                (generation, job, overlay)
            };
            let land = |renderer: &mut CanvasRenderer,
                        tiles: &crate::canvas::ResidentTiles,
                        job: PaneJob| {
                let mut prepared = crate::canvas::read_job(job, Vec::new(), Vec::new(), &|| true)
                    .expect("the patch reads");
                let view = EditedView { tiles };
                renderer.publish_for_generation(
                    &prepared.job,
                    &mut prepared.samples,
                    &prepared.colors,
                    &prepared.weights,
                    Some(&view),
                )
            };

            let (first, p1, _) = issue(&mut in_place, &mut tiles, 0);
            let (second, p2, _) = issue(&mut in_place, &mut tiles, 1);
            assert_eq!(
                land(&mut in_place, &tiles, p1),
                Some(first),
                "the first patch, landing after the second was issued"
            );
            let (third, p3, overlay) = issue(&mut in_place, &mut tiles, 2);
            assert_eq!(
                land(&mut in_place, &tiles, p2),
                Some(second),
                "the second patch, landing after the third was issued"
            );
            assert_eq!(
                land(&mut in_place, &tiles, p3),
                Some(third),
                "the third patch"
            );

            let (mut full, _) = renderer_with_zmap(shared);
            publish_whole(&mut full, &draw, &tiles, &overlay);
            assert_eq!(
                in_place.composite_pane.retained, full.composite_pane.retained,
                "the retained samples"
            );
            assert!(
                composite_bytes(shared, &in_place) == composite_bytes(shared, &full),
                "the texture bytes"
            );
            assert_eq!(
                in_place.composite_pane.coverage, full.composite_pane.coverage,
                "the coverage"
            );
            assert!(
                in_place.composite_pane.retained_colors == full.composite_pane.retained_colors,
                "the retained colours"
            );
            assert!(in_place.patch_tail.is_none(), "no patch left in flight");

            // The first patch never lands, so the second one's base is missing and
            // it is refused: the pane must ask for the whole view, not wait for a
            // patch that will not come.
            let (mut stalled, _) = renderer_with_zmap(shared);
            let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
            publish_whole(&mut stalled, &draw, &tiles, &bare);
            let _never_lands = issue(&mut stalled, &mut tiles, 0);
            let (_, p2, overlay) = issue(&mut stalled, &mut tiles, 1);
            assert_eq!(
                land(&mut stalled, &tiles, p2),
                None,
                "a patch whose predecessor never landed"
            );
            assert!(
                stalled
                    .request_planes(&draw, Some(tiles.generation()), Some(&overlay))
                    .is_some(),
                "step {step}: a refused patch is followed by a whole-view read"
            );

            // Three patches issued before any lands and read as one leave the pane
            // where a full publish puts it.
            let (mut folded, _) = renderer_with_zmap(shared);
            let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
            publish_whole(&mut folded, &draw, &tiles, &bare);
            let mut queue = std::collections::VecDeque::new();
            let mut last = None;
            for tick in 0..3 {
                let (generation, job, overlay) = issue(&mut folded, &mut tiles, tick);
                queue.push_back(job);
                last = Some((generation, overlay));
            }
            let (generation, overlay) = last.expect("three ticks");
            let first = queue.pop_front().expect("a first patch");
            let job = crate::canvas::fold_patches(first, &mut queue);
            assert!(
                queue.is_empty(),
                "step {step}: the three patches fold into one"
            );
            assert_eq!(
                land(&mut folded, &tiles, job),
                Some(generation),
                "step {step}: the folded patch"
            );
            let (mut full, _) = renderer_with_zmap(shared);
            publish_whole(&mut full, &draw, &tiles, &overlay);
            assert_eq!(
                folded.composite_pane.retained, full.composite_pane.retained,
                "step {step}: the folded patch's retained samples"
            );
            assert!(
                composite_bytes(shared, &folded) == composite_bytes(shared, &full),
                "step {step}: the folded patch's texture bytes"
            );
            assert_eq!(
                folded.composite_pane.coverage, full.composite_pane.coverage,
                "step {step}: the folded patch's coverage"
            );
            assert!(
                folded.patch_tail.is_none(),
                "step {step}: no patch left in flight after the folded one"
            );
        }
    }

    /// `drawn` with the dragged stroke landed on `len` points of `path`: a
    /// rebuilt list under a new base.
    fn landed_overlay(
        origin: &crate::canvas::SharedOrigin,
        sources: u32,
        path: &[Point],
        len: usize,
    ) -> OverlayDraw {
        let mut landed = stroke_overlay(origin, sources, 6.0, path, Some(len));
        landed.ops_key = crate::canvas::OpsKey {
            base: 42,
            live: None,
            landed: Some(crate::canvas::LandedStroke {
                from: 41,
                id: 7,
                len,
            }),
        };
        landed
    }

    /// A renderer whose Composite shows `ticks` of the dragged stroke, each
    /// patched in turn, and the tiles, view and path behind it.
    fn dragged_stroke(
        shared: Shared,
        origin: &crate::canvas::SharedOrigin,
    ) -> (
        CanvasRenderer,
        crate::canvas::ResidentTiles,
        PaneDraw,
        [Point; 7],
        u32,
    ) {
        let draw = corner_draw(1);
        let (mut renderer, sources) = renderer_with_zmap(shared);
        let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
        publish_whole(
            &mut renderer,
            &draw,
            &tiles,
            &stroke_overlay(origin, sources, 6.0, &[], None),
        );
        let (x, y, ..) = renderer
            .composite_pane
            .coverage
            .as_ref()
            .expect("covered")
            .0;
        let (path, ticks) = live_stroke_ticks((x, y));
        for (at, (_, region, len)) in ticks.into_iter().enumerate() {
            install_pattern(&mut tiles, region, 10 + at as u32);
            let overlay = stroke_overlay(origin, sources, 6.0, &path, Some(len));
            let mut prepared =
                patch_read(&mut renderer, &mut tiles, &overlay).expect("a patch read");
            let view = EditedView { tiles: &tiles };
            assert!(
                renderer
                    .publish_for_generation(
                        &prepared.job,
                        &mut prepared.samples,
                        &prepared.colors,
                        &prepared.weights,
                        Some(&view)
                    )
                    .is_some(),
                "tick {at} lands"
            );
        }
        (renderer, tiles, draw, path, sources)
    }

    /// The release of a dragged stroke rebuilds the op list under a new base;
    /// the pane takes it as the stroke's path grown, not as a new list, and an
    /// undo right after still reads the whole view.
    #[test]
    fn a_landed_stroke_settles_as_a_patch() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let origin = lighten_origin();

        // The path grew by a point after the last tick, and its install is
        // still to come.
        let (mut renderer, mut tiles, draw, path, sources) = dragged_stroke(shared, &origin);
        let landed = landed_overlay(&origin, sources, &path, 7);
        install_pattern(&mut tiles, (SIDE - 4, SIDE - 4, 4, 4), 20);
        let mut prepared = patch_read(&mut renderer, &mut tiles, &landed)
            .expect("the landing is patched, not read whole");
        let generation = tiles.generation();
        let view = EditedView { tiles: &tiles };
        assert_eq!(
            renderer.publish_for_generation(
                &prepared.job,
                &mut prepared.samples,
                &prepared.colors,
                &prepared.weights,
                Some(&view)
            ),
            Some(generation),
            "the landing patch"
        );
        assert!(
            renderer
                .request_planes(&draw, Some(generation), Some(&landed))
                .is_none(),
            "no whole-view read after the landing patch"
        );
        let (mut full, _) = renderer_with_zmap(shared);
        publish_whole(&mut full, &draw, &tiles, &landed);
        assert_eq!(
            renderer.composite_pane.retained, full.composite_pane.retained,
            "the retained samples"
        );
        assert!(
            composite_bytes(shared, &renderer) == composite_bytes(shared, &full),
            "the texture bytes"
        );
        assert_eq!(
            renderer.composite_pane.coverage, full.composite_pane.coverage,
            "the coverage"
        );
        let mut undone = stroke_overlay(&origin, sources, 6.0, &path, None);
        undone.ops_key.base = 43;
        let regions = tiles.take_rendered_regions();
        assert!(
            renderer
                .publish_installed(
                    &regions,
                    tiles.generation(),
                    Some(&undone),
                    &EditedView { tiles: &tiles }
                )
                .is_none(),
            "an undo after the landing is not patched"
        );
        assert!(
            renderer
                .request_planes(&draw, Some(tiles.generation()), Some(&undone))
                .is_some(),
            "an undo after the landing reads the whole view"
        );

        // The landing draws the path as the last tick did, with no install
        // left: nothing is read, and the next stroke still patches.
        let (mut renderer, mut tiles, draw, path, sources) = dragged_stroke(shared, &origin);
        let landed = landed_overlay(&origin, sources, &path, 6);
        let generation = tiles.generation();
        assert!(
            renderer
                .request_planes(&draw, Some(generation), Some(&landed))
                .is_none(),
            "an exact landing reads nothing"
        );
        let (x, y, ..) = renderer
            .composite_pane
            .coverage
            .as_ref()
            .expect("covered")
            .0;
        let mut next = landed.clone();
        next.ops = next
            .ops
            .iter()
            .cloned()
            .chain([Op::frame_stroke(
                0,
                vec![Point {
                    x: (x + 20) as i32,
                    y: (y + 20) as i32,
                }],
                5.0,
                0.3,
            )])
            .collect::<Vec<_>>()
            .into();
        next.ops_key = crate::canvas::OpsKey {
            base: 42,
            live: Some((8, 1)),
            landed: None,
        };
        install_pattern(&mut tiles, (x + 18, y + 18, 6, 6), 21);
        assert_eq!(
            publish_logged(&mut renderer, &mut tiles, Some(&next)),
            Some(tiles.generation()),
            "the next Normal stroke after an exact landing is shown in place"
        );
    }

    fn overlay_patch_falls_back(shared: Shared) {
        let draw = corner_draw(1);
        let origin = lighten_origin();
        let path = [
            Point { x: 480, y: 480 },
            Point { x: 490, y: 482 },
            Point { x: 500, y: 490 },
        ];
        let region = (470, 470, 12, 12);
        let covered = |overlay: &OverlayDraw| {
            let (mut renderer, _) = renderer_with_zmap(shared);
            let tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
            publish_whole(&mut renderer, &draw, &tiles, overlay);
            (renderer, tiles)
        };
        let (_, sources) = renderer_with_zmap(shared);
        let shown = stroke_overlay(&origin, sources, 6.0, &path, Some(2));
        let grown = stroke_overlay(&origin, sources, 6.0, &path, Some(3));

        let mut alpha = grown.clone();
        alpha.alpha = 200;
        let mut table = grown.clone();
        table.table[0] = [1, 2, 3];
        for (label, changed) in [("the alpha", alpha), ("the table", table)] {
            let (mut renderer, mut tiles) = covered(&shown);
            install_pattern(&mut tiles, region, 1);
            let before = (
                renderer.composite_pane.coverage.clone(),
                composite_bytes(shared, &renderer),
                renderer.composite_pane.retained.clone(),
            );
            let regions = tiles.take_rendered_regions();
            let view = EditedView { tiles: &tiles };
            assert!(
                renderer
                    .publish_installed(&regions, tiles.generation(), Some(&changed), &view)
                    .is_none(),
                "{label} changed beyond the live path"
            );
            let after = (
                renderer.composite_pane.coverage.clone(),
                composite_bytes(shared, &renderer),
                renderer.composite_pane.retained.clone(),
            );
            assert!(before == after, "{label}: the pane is left as it was");
            assert!(
                renderer
                    .request_planes(&draw, Some(tiles.generation()), Some(&changed))
                    .is_some(),
                "{label}: the whole-view read follows"
            );
        }

        // A pan lands whole while the patch read is in flight.
        let (mut renderer, mut tiles) = covered(&shown);
        install_pattern(&mut tiles, region, 1);
        let mut late = patch_read(&mut renderer, &mut tiles, &grown).expect("a patch read");
        let moved = draw_of((0, 0, 64, 64), 1);
        publish_whole(&mut renderer, &moved, &tiles, &grown);
        let before = (
            renderer.composite_pane.coverage.clone(),
            composite_bytes(shared, &renderer),
            renderer.composite_pane.retained.clone(),
        );
        let view = EditedView { tiles: &tiles };
        let late_read = late.samples.clone();
        assert_eq!(
            renderer.publish_for_generation(
                &late.job,
                &mut late.samples,
                &late.colors,
                &late.weights,
                Some(&view)
            ),
            None,
            "a patch issued before the pan"
        );
        assert!(
            late.samples == late_read,
            "a patch issued before the pan: the read is kept"
        );
        assert!(
            before
                == (
                    renderer.composite_pane.coverage.clone(),
                    composite_bytes(shared, &renderer),
                    renderer.composite_pane.retained.clone(),
                ),
            "the pan's view is left as it was"
        );
        assert!(
            renderer
                .request_planes(&draw, Some(tiles.generation()), Some(&grown))
                .is_some(),
            "the whole-view read follows the pan"
        );

        // The coverage moved though the patch is the newest read: its base no
        // longer matches.
        let (mut renderer, mut tiles) = covered(&shown);
        install_pattern(&mut tiles, region, 1);
        let mut late = patch_read(&mut renderer, &mut tiles, &grown).expect("a patch read");
        let state = EditState {
            generation: Some(0),
            overlay: None,
        };
        renderer
            .composite_pane
            .mark_covered(moved.src, moved.step, state);
        late.job.stamp = u64::MAX;
        let before = renderer.composite_pane.coverage.clone();
        let view = EditedView { tiles: &tiles };
        let late_read = late.samples.clone();
        assert_eq!(
            renderer.publish_for_generation(
                &late.job,
                &mut late.samples,
                &late.colors,
                &late.weights,
                Some(&view)
            ),
            None,
            "a patch whose base coverage moved"
        );
        assert!(
            late.samples == late_read,
            "a patch whose base coverage moved: the read is kept"
        );
        assert!(
            before == renderer.composite_pane.coverage && renderer.patch_tail.is_none(),
            "nothing applied and no patch left in flight"
        );

        // The read comes back short of a colour: the pane must not claim an
        // overlay it did not draw.
        let (mut renderer, mut tiles) = covered(&shown);
        install_pattern(&mut tiles, region, 1);
        let mut short = patch_read(&mut renderer, &mut tiles, &grown).expect("a patch read");
        short.colors.pop();
        let before = (
            renderer.composite_pane.coverage.clone(),
            composite_bytes(shared, &renderer),
            renderer.composite_pane.retained.clone(),
        );
        let view = EditedView { tiles: &tiles };
        let short_read = short.samples.clone();
        assert_eq!(
            renderer.publish_for_generation(
                &short.job,
                &mut short.samples,
                &short.colors,
                &short.weights,
                Some(&view)
            ),
            None,
            "a patch read short of a colour"
        );
        assert!(
            short.samples == short_read,
            "a patch read short of a colour: the read is kept"
        );
        assert!(
            before
                == (
                    renderer.composite_pane.coverage.clone(),
                    composite_bytes(shared, &renderer),
                    renderer.composite_pane.retained.clone(),
                ),
            "the pane claims no overlay it does not show"
        );
        assert!(renderer.patch_tail.is_none(), "no patch left in flight");
        assert!(
            renderer
                .request_planes(&draw, Some(tiles.generation()), Some(&grown))
                .is_some(),
            "the whole-view read follows"
        );

        // A Normal tick reads its colours when the pane cannot recolour in place.
        let long = [(480, 480), (490, 482), (500, 490), (505, 500)].map(|(x, y)| Point { x, y });
        let normal = |len| {
            with_live_mode(
                &stroke_overlay(&origin, sources, 6.0, &long, Some(len)),
                BrushMode::Normal,
                crate::job::StrokeSource::Frame(2),
            )
        };
        let lighten = stroke_overlay(&origin, sources, 6.0, &long, Some(3));
        let on_normal = || {
            let (renderer, mut tiles) = covered(&normal(2));
            install_pattern(&mut tiles, region, 1);
            (renderer, tiles)
        };
        let (mut renderer, mut tiles) = on_normal();
        assert!(
            patch_job(&mut renderer, &mut tiles, &lighten).is_some(),
            "a Lighten tick reads its colours"
        );
        install_pattern(&mut tiles, region, 2);
        assert!(
            patch_job(&mut renderer, &mut tiles, &normal(4)).is_some(),
            "a Normal tick behind a patch read in flight reads its colours"
        );
        let (mut renderer, mut tiles) = on_normal();
        renderer.composite_pane.retained_colors.clear();
        assert!(
            patch_job(&mut renderer, &mut tiles, &normal(3)).is_some(),
            "a Normal tick with no retained colours reads its colours"
        );
        let (mut renderer, mut tiles) = on_normal();
        renderer.composite_pane.retained_colors.pop();
        assert!(
            patch_job(&mut renderer, &mut tiles, &normal(3)).is_some(),
            "a Normal tick with retained colours of another size reads its colours"
        );
    }

    fn overlay_patch_uploads_the_rect_and_its_colours(shared: Shared) {
        let region = (250u32, 250u32, 20u32, 10u32);
        for (label, draw) in [
            ("128 px view", draw_of((192, 192, 128, 128), 1)),
            ("512 px view", draw_of((0, 0, SIDE, SIDE), 1)),
            ("128 px view at step 3", draw_of((64, 64, 384, 384), 3)),
        ] {
            let origin = lighten_origin();
            let (mut renderer, sources) = renderer_with_zmap(shared);
            let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
            let path = [Point { x: 256, y: 255 }, Point { x: 263, y: 255 }];
            publish_whole(
                &mut renderer,
                &draw,
                &tiles,
                &stroke_overlay(&origin, sources, 2.0, &path, None),
            );
            let (sx, sy, ..) = renderer
                .composite_pane
                .coverage
                .as_ref()
                .expect("covered")
                .0;
            let step = draw.step.get();
            let lattice = |origin: u32, from: u32, len: u32| {
                (0..SIDE)
                    .filter(|t| (origin + t * step >= from) && (origin + t * step < from + len))
                    .count() as u64
            };
            let texels = lattice(sx, region.0, region.2) * lattice(sy, region.1, region.3);

            install_pattern(&mut tiles, region, 4);
            let overlay = stroke_overlay(&origin, sources, 2.0, &path, Some(2));
            let mut read = patch_read(&mut renderer, &mut tiles, &overlay).expect("a patch read");
            let view = EditedView { tiles: &tiles };
            let before = accounting_snapshot();
            assert!(
                renderer
                    .publish_for_generation(
                        &read.job,
                        &mut read.samples,
                        &read.colors,
                        &read.weights,
                        Some(&view)
                    )
                    .is_some()
            );
            let after = accounting_snapshot();
            assert_eq!(
                after.upload_bytes - before.upload_bytes,
                packed_rect_bytes(texels) + 4 * texels,
                "{label}: the rect's packed samples plus 4 bytes of colour a texel"
            );
        }
    }

    /// The bytes a `texels`-texel, three-sample rect packs to on upload.
    fn packed_rect_bytes(texels: u64) -> u64 {
        (texels * 3).div_ceil(2) * 4
    }

    fn a_changed_area_publish_uploads_only_the_changed_rect(shared: Shared) {
        let region = (250u32, 250u32, 20u32, 10u32);
        for (label, draw) in [
            ("128 px view", draw_of((192, 192, 128, 128), 1)),
            ("512 px view", draw_of((0, 0, SIDE, SIDE), 1)),
            ("128 px view at step 3", draw_of((64, 64, 384, 384), 3)),
        ] {
            let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
            let mut renderer = renderer_with(shared, &fixture_512_frame());
            publish_over(&mut renderer, &draw, &tiles, None);
            let (sx, sy, ..) = renderer
                .composite_pane
                .coverage
                .as_ref()
                .expect("covered")
                .0;
            let step = draw.step.get();
            let lattice = |origin: u32, from: u32, len: u32| {
                (0..SIDE)
                    .filter(|t| (origin + t * step >= from) && (origin + t * step < from + len))
                    .count() as u64
            };
            let texels = lattice(sx, region.0, region.2) * lattice(sy, region.1, region.3);
            assert!(texels > 0);

            install_pattern(&mut tiles, region, 4);
            let before = accounting_snapshot();
            assert!(publish_logged(&mut renderer, &mut tiles, None).is_some());
            let after = accounting_snapshot();
            assert_eq!(
                after.upload_bytes - before.upload_bytes,
                packed_rect_bytes(texels),
                "{label}: the upload is the step-snapped rect's packed size"
            );
        }
        overlay_patch_uploads_the_rect_and_its_colours(shared);
    }

    fn pane_of(renderer: &CanvasRenderer, pane: Pane) -> &PaneTexture {
        match pane {
            Pane::Composite => &renderer.composite_pane,
            Pane::Frame => &renderer.frame_pane,
        }
    }

    fn pane_bytes(renderer: &CanvasRenderer, pane: Pane) -> Vec<u8> {
        let texture = pane_of(renderer, pane)
            .display_texture
            .as_ref()
            .expect("the pane has a texture");
        focusforge_gpu::display::read_display_texture(
            renderer.device.as_ref().expect("a device"),
            renderer.queue.as_ref().expect("a queue"),
            texture,
        )
        .expect("the display texture reads back")
    }

    /// The read the bridge asks for `pane` at `draw`.
    fn ask(
        renderer: &mut CanvasRenderer,
        pane: Pane,
        draw: &PaneDraw,
        tiles: Option<&crate::canvas::ResidentTiles>,
        overlay: Option<&OverlayDraw>,
    ) -> Option<PaneJob> {
        match pane {
            Pane::Frame => renderer.request_frame(draw),
            Pane::Composite => {
                renderer.request_planes(draw, tiles.map(|tiles| tiles.generation()), overlay)
            }
        }
    }

    fn read(job: PaneJob) -> crate::canvas::Prepared {
        crate::canvas::read_job(job, Vec::new(), Vec::new(), &|| true).expect("the view reads")
    }

    /// Reads `job` as the preparer does and publishes it.
    fn land(
        renderer: &mut CanvasRenderer,
        job: PaneJob,
        tiles: Option<&crate::canvas::ResidentTiles>,
    ) -> bool {
        let mut prepared = read(job);
        let view = tiles.map(|tiles| EditedView { tiles });
        renderer
            .publish_edited(
                &prepared.job,
                &mut prepared.samples,
                &prepared.colors,
                &prepared.weights,
                view.as_ref(),
            )
            .is_some()
    }

    /// The whole-view publish of the same view by `cold`, a fresh renderer
    /// over the panned one's images: what a pan to `draw` has to equal.
    fn assert_matches_cold(
        mut cold: CanvasRenderer,
        panned: &CanvasRenderer,
        pane: Pane,
        draw: &PaneDraw,
        tiles: Option<&crate::canvas::ResidentTiles>,
        overlay: Option<&OverlayDraw>,
        what: &str,
    ) {
        let job = ask(&mut cold, pane, draw, tiles, overlay).expect("a cold read");
        assert!(job.patch.is_none(), "{what}: a cold read is whole");
        assert!(
            land(&mut cold, job, tiles),
            "{what}: the cold view publishes"
        );
        let (got, want) = (pane_of(panned, pane), pane_of(&cold, pane));
        assert!(
            got.retained == want.retained,
            "{what}: the retained samples"
        );
        assert!(got.coverage == want.coverage, "{what}: the coverage");
        assert!(
            got.retained_colors == want.retained_colors,
            "{what}: the retained colours"
        );
        assert!(
            got.retained_weights == want.retained_weights,
            "{what}: the retained weights"
        );
        assert!(
            pane_bytes(panned, pane) == pane_bytes(&cold, pane),
            "{what}: the texture bytes"
        );
    }

    /// The visible side of a pan test's views.
    fn pan_side(step: u32) -> u32 {
        if step == 1 { 64 } else { 60 }
    }

    #[test]
    fn panned_view_matches_a_cold_publish() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let origin = lighten_origin();
        let sources = renderer_with_zmap(shared).1;
        for step in [1u32, 3] {
            let side = pan_side(step);
            let at = |x: u32, y: u32| draw_of((x, y, side, side), step);
            // A pan reads only once the visible view leaves the first view's
            // guarded rect, which spans 64 texels around it where the image
            // allows, so guarded views start 68 or more texels apart. A view
            // the image edge clamps at the right or bottom is shorter than the
            // others and reads whole, as does every view at step 3 of a 512 px
            // image.
            let pans = if step == 1 {
                vec![
                    ("one step past the guard, right", at(268, 200)),
                    ("one step past the guard, left", at(135, 200)),
                    ("one step past the guard, down", at(200, 268)),
                    ("one step past the guard, up", at(200, 135)),
                    ("one step on the other axis", at(268, 201)),
                    ("several steps", at(300, 200)),
                    ("diagonal down right", at(270, 330)),
                    ("diagonal up left", at(120, 100)),
                    ("clamped at the left edge", at(2, 200)),
                    ("clamped at the right edge", at(446, 200)),
                    ("clamped at the top edge", at(200, 2)),
                    ("clamped at the bottom edge", at(200, 446)),
                ]
            } else {
                vec![
                    ("past the guard, right", at(397, 200)),
                    ("past the guard, down", at(200, 397)),
                    ("diagonal down right", at(397, 397)),
                ]
            };
            // The Lighten stroke crosses the first view's right edge.
            let edge = if step == 1 { 328 } else { 453 };
            let point = |x: u32, y: u32| Point {
                x: x as i32,
                y: y as i32,
            };
            let path = [
                point(edge - 18, 232),
                point(edge + 22, 240),
                point(edge + 12, 280),
            ];
            let overlay = stroke_overlay(&origin, sources, 6.0, &path, Some(3));
            let mut tiles = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
            for (n, region) in [(150, 205, 50, 40), (330, 215, 40, 30), (210, 330, 60, 30)]
                .into_iter()
                .enumerate()
            {
                install_pattern(&mut tiles, region, 20 + n as u32);
            }
            let variants = [
                ("composite", Pane::Composite, None, None),
                ("composite over tiles", Pane::Composite, Some(&tiles), None),
                (
                    "composite with the overlay",
                    Pane::Composite,
                    None,
                    Some(&overlay),
                ),
                (
                    "composite over tiles with the overlay",
                    Pane::Composite,
                    Some(&tiles),
                    Some(&overlay),
                ),
                ("frame", Pane::Frame, None, None),
            ];
            for (variant, pane, tiles, overlay) in variants {
                for (label, draw) in &pans {
                    let what = format!("step {step}, {variant}, {label}");
                    let mut panned = renderer_with_zmap(shared).0;
                    let first = ask(&mut panned, pane, &at(200, 200), tiles, overlay)
                        .expect("the first view reads");
                    assert!(land(&mut panned, first, tiles), "{what}: the first view");
                    let job = ask(&mut panned, pane, draw, tiles, overlay)
                        .unwrap_or_else(|| panic!("{what}: the pan reads"));
                    let strips = step == 1
                        && !label.contains("right edge")
                        && !label.contains("bottom edge");
                    assert_eq!(
                        job.patch.is_some(),
                        strips,
                        "{what}: only the exposed strips read"
                    );
                    assert!(land(&mut panned, job, tiles), "{what}: the strips publish");
                    let cold = renderer_with_zmap(shared).0;
                    assert_matches_cold(cold, &panned, pane, draw, tiles, overlay, &what);
                }
            }
        }

        // A 1024 px image leaves room for a step-3 guarded view to keep its
        // extent while it moves, so these pans take the strip path.
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let wide = wide_frame(scratch.path());
        let wide_renderer = || {
            let mut renderer = renderer_with(shared, &wide);
            renderer.set_planes(&wide, None).expect("the planes open");
            renderer
        };
        let at = |x: u32, y: u32| draw_of((x, y, 60, 60), 3);
        let mut tiles = crate::canvas::ResidentTiles::new(16, 1024, 1024, 3);
        for (n, region) in [(260, 230, 90, 40), (420, 400, 100, 70), (480, 560, 60, 50)]
            .into_iter()
            .enumerate()
        {
            install_pattern(&mut tiles, region, 30 + n as u32);
        }
        let pans = [
            ("past the guard, right", at(398, 200)),
            ("past the guard, down", at(200, 398)),
            ("diagonal down right", at(500, 500)),
        ];
        let variants = [
            ("wide frame", Pane::Frame, None),
            ("wide composite", Pane::Composite, None),
            ("wide composite over tiles", Pane::Composite, Some(&tiles)),
        ];
        for (variant, pane, tiles) in variants {
            for (label, draw) in &pans {
                let what = format!("step 3, {variant}, {label}");
                let mut panned = wide_renderer();
                let first = ask(&mut panned, pane, &at(200, 200), tiles, None)
                    .expect("the first view reads");
                assert!(land(&mut panned, first, tiles), "{what}: the first view");
                let job = ask(&mut panned, pane, draw, tiles, None)
                    .unwrap_or_else(|| panic!("{what}: the pan reads"));
                assert!(job.patch.is_some(), "{what}: only the exposed strips read");
                assert!(land(&mut panned, job, tiles), "{what}: the strips publish");
                assert_matches_cold(wide_renderer(), &panned, pane, draw, tiles, None, &what);
            }
        }
    }

    /// Lands `first` on `renderer`'s composite pane, pans to `draw`, and checks
    /// that the job's rects hold every texel `first` lacks exactly once and no
    /// other, and that its `Prepared` holds only those texels.
    fn assert_exposed_bands(
        what: &str,
        renderer: &mut CanvasRenderer,
        overlay: Option<&OverlayDraw>,
        first: &PaneDraw,
        draw: &PaneDraw,
    ) {
        let step = draw.step.get();
        let job =
            ask(renderer, Pane::Composite, first, None, overlay).expect("the first view reads");
        assert!(land(renderer, job, None), "{what}: the first view");
        let (shown, ..) = renderer
            .composite_pane
            .coverage
            .clone()
            .expect("the first view is shown");
        let job = ask(renderer, Pane::Composite, draw, None, overlay)
            .unwrap_or_else(|| panic!("{what}: the pan reads"));
        let patch = job
            .patch
            .clone()
            .unwrap_or_else(|| panic!("{what}: a strip read"));
        assert!(patch.rects.len() <= 4, "{what}: up to four bands");
        let (width, height) = job.draw.extent();
        let (dx, dy) = (
            (i64::from(job.draw.src.0) - i64::from(shown.0)) / i64::from(step),
            (i64::from(job.draw.src.1) - i64::from(shown.1)) / i64::from(step),
        );
        let mut marked = vec![0u8; (width * height) as usize];
        for rect in &patch.rects {
            for ty in 0..rect.height.div_ceil(step) {
                for tx in 0..rect.width.div_ceil(step) {
                    let i = (rect.x - job.draw.src.0) / step + tx;
                    let j = (rect.y - job.draw.src.1) / step + ty;
                    marked[(j * width + i) as usize] += 1;
                }
            }
        }
        for j in 0..height {
            for i in 0..width {
                let held = (0..i64::from(width)).contains(&(i64::from(i) + dx))
                    && (0..i64::from(height)).contains(&(i64::from(j) + dy));
                assert_eq!(
                    marked[(j * width + i) as usize],
                    u8::from(!held),
                    "{what}: texel {i},{j}"
                );
            }
        }
        let texels = marked.iter().filter(|&&count| count == 1).count();
        assert!(texels < (width * height) as usize, "{what}: a strip");
        let prepared = read(job);
        let overlaid = usize::from(overlay.is_some());
        assert_eq!(prepared.samples.len(), texels * 3, "{what}: samples");
        assert_eq!(prepared.indices.len(), texels * overlaid, "{what}: indices");
        assert_eq!(prepared.colors.len(), texels * overlaid, "{what}: colours");
    }

    #[test]
    fn live_planes_keep_the_picture_only_within_one_preview() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        let (composite, zmap) = golden_plane_files(&fixtures);
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let pair = |folder: &str, n: u32| {
            let folder = scratch.path().join(folder);
            std::fs::create_dir_all(&folder).expect("the folder is made");
            let to = (
                folder.join(format!("composite-{n}.tif")),
                folder.join(format!("zmap-{n}.tif")),
            );
            std::fs::copy(&composite, &to.0).expect("the composite copies");
            std::fs::copy(&zmap, &to.1).expect("the Z-Map copies");
            to
        };
        let draw = draw_of((0, 0, 64, 64), 1);
        let mut renderer = CanvasRenderer::new();
        renderer.attach_device(shared.device().clone(), shared.queue().clone());
        let draws = |renderer: &mut CanvasRenderer| {
            assert!(renderer.redraw_planes(&draw, None, None).is_some());
        };
        let shown = |renderer: &CanvasRenderer| renderer.composite_pane.image.is_some();
        let live = |renderer: &mut CanvasRenderer, (composite, zmap): &(PathBuf, PathBuf)| {
            renderer
                .set_live_planes(composite, zmap)
                .expect("the pair opens");
        };
        let project = pair("project", 1);

        live(&mut renderer, &pair("run", 1));
        draws(&mut renderer);
        live(&mut renderer, &pair("run", 2));
        assert!(shown(&renderer), "the next write of one preview");
        assert!(renderer.composite_pane.stale);
        draws(&mut renderer);
        assert!(!renderer.composite_pane.stale, "the new pair is drawn");

        live(&mut renderer, &pair("next-run", 1));
        assert!(!shown(&renderer), "another run's preview");
        draws(&mut renderer);
        renderer
            .set_planes(&project.0, Some(&project.1))
            .expect("the project's planes open");
        assert!(!shown(&renderer), "a project after a preview");
        draws(&mut renderer);
        live(&mut renderer, &pair("next-run", 2));
        assert!(!shown(&renderer), "a preview after a project");

        draws(&mut renderer);
        let other = pair("other-project", 1);
        renderer
            .set_planes(&project.0, Some(&project.1))
            .expect("the project's planes open");
        draws(&mut renderer);
        renderer
            .set_planes(&other.0, Some(&other.1))
            .expect("the other project's planes open");
        assert!(!shown(&renderer), "one project after another");

        draws(&mut renderer);
        let gone = scratch.path().join("gone/composite-1.tif");
        assert!(renderer.set_live_planes(&gone, &gone).is_err());
        assert!(!shown(&renderer), "a preview whose pair does not open");
        live(&mut renderer, &pair("run", 3));
        draws(&mut renderer);
        let missing = scratch.path().join("run/composite-4.tif");
        assert!(renderer.set_live_planes(&missing, &missing).is_err());
        assert!(shown(&renderer), "the same preview keeps its picture");
    }

    #[test]
    fn pan_reads_only_the_exposed_strip() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let origin = lighten_origin();
        let at = |x: u32, y: u32| draw_of((x, y, pan_side(1), pan_side(1)), 1);
        for (label, draw) in [
            ("horizontal", at(268, 200)),
            ("vertical", at(200, 135)),
            ("diagonal", at(270, 330)),
        ] {
            let (mut renderer, sources) = renderer_with_zmap(shared);
            let overlay = stroke_overlay(&origin, sources, 6.0, &[], None);
            let what = format!("step 1, overlay, {label}");
            assert_exposed_bands(&what, &mut renderer, Some(&overlay), &at(200, 200), &draw);
        }

        // A 1024 px composite lets a step-3 guarded view keep its extent while
        // it moves. The Z-Map fixture is 512 px, so this one has no overlay.
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let wide = wide_frame(scratch.path());
        let at = |x: u32, y: u32| draw_of((x, y, pan_side(3), pan_side(3)), 3);
        for (label, draw) in [
            ("horizontal", at(398, 200)),
            ("vertical", at(200, 398)),
            ("diagonal", at(500, 500)),
        ] {
            let mut renderer = renderer_with(shared, &wide);
            renderer.set_planes(&wide, None).expect("the planes open");
            let what = format!("step 3, {label}");
            assert_exposed_bands(&what, &mut renderer, None, &at(200, 200), &draw);
        }
    }

    #[test]
    fn panned_view_falls_back_to_a_full_read() {
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let origin = lighten_origin();
        let sources = renderer_with_zmap(shared).1;
        let overlay = stroke_overlay(&origin, sources, 6.0, &[], None);
        let mut fainter = overlay.clone();
        fainter.alpha /= 2;
        let mut before = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
        install_pattern(&mut before, (150, 205, 50, 40), 20);
        let mut after = crate::canvas::ResidentTiles::new(16, SIDE, SIDE, 3);
        install_pattern(&mut after, (150, 205, 50, 40), 20);
        install_pattern(&mut after, (330, 215, 40, 30), 21);
        let (none, some, other) = (None, Some(&overlay), Some(&fainter));
        let (a, b) = (Some(&before), Some(&after));
        let first = draw_of((200, 200, 64, 64), 1);
        let cases = [
            // Both guarded views are 195 texels wide, 84..279 and 284..479, so
            // only the 200-texel shift rules out a strip.
            (
                "a shift larger than the view",
                (draw_of((150, 150, 64, 64), 1), none, some),
                (draw_of((350, 150, 64, 64), 1), none, some),
            ),
            (
                "a step change",
                (first, none, some),
                (draw_of((201, 201, 63, 63), 3), none, some),
            ),
            (
                "a texture extent change",
                (first, none, some),
                (draw_of((150, 150, 200, 200), 1), none, some),
            ),
            (
                "an overlay change in the same frame",
                (first, none, some),
                (draw_of((268, 200, 64, 64), 1), none, other),
            ),
            (
                "an edit generation change in the same frame",
                (first, a, some),
                (draw_of((268, 200, 64, 64), 1), b, some),
            ),
            (
                "a view flush with the image edge at step 3: the guarded extent shrinks",
                (draw_of((200, 200, 60, 60), 3), none, some),
                (draw_of((SIDE - 60, 200, 60, 60), 3), none, some),
            ),
        ];
        for (label, (from, from_tiles, from_overlay), (to, to_tiles, to_overlay)) in cases {
            let mut renderer = renderer_with_zmap(shared).0;
            let job = ask(
                &mut renderer,
                Pane::Composite,
                &from,
                from_tiles,
                from_overlay,
            )
            .expect("the first view reads");
            assert!(land(&mut renderer, job, from_tiles));
            let job = ask(&mut renderer, Pane::Composite, &to, to_tiles, to_overlay)
                .unwrap_or_else(|| panic!("{label}: a read"));
            assert!(job.patch.is_none(), "{label}: the whole view reads");
            assert!(land(&mut renderer, job, to_tiles), "{label}: it publishes");
            assert_matches_cold(
                renderer_with_zmap(shared).0,
                &renderer,
                Pane::Composite,
                &to,
                to_tiles,
                to_overlay,
                label,
            );
        }

        // A strip read whose base moved before it landed publishes nothing.
        let mut renderer = renderer_with_zmap(shared).0;
        let job = ask(&mut renderer, Pane::Composite, &first, None, some).expect("a read");
        assert!(land(&mut renderer, job, None));
        let job = ask(
            &mut renderer,
            Pane::Composite,
            &draw_of((268, 200, 64, 64), 1),
            None,
            some,
        )
        .expect("the pan reads");
        assert!(job.patch.is_some());
        let mut prepared = read(job);
        let ((x, y, width, height), step, state) =
            renderer.composite_pane.coverage.clone().expect("covered");
        renderer.composite_pane.coverage = Some(((x + 1, y, width, height), step, state));
        let (retained, coverage) = (
            renderer.composite_pane.retained.clone(),
            renderer.composite_pane.coverage.clone(),
        );
        assert!(
            renderer
                .publish_edited(
                    &prepared.job,
                    &mut prepared.samples,
                    &prepared.colors,
                    &prepared.weights,
                    None
                )
                .is_none(),
            "a strip whose base moved publishes nothing"
        );
        assert!(
            renderer.composite_pane.retained == retained,
            "retained is kept"
        );
        assert!(
            renderer.composite_pane.coverage == coverage,
            "coverage is kept"
        );

        // A whole read that lacks its overlay colours is not shown as covered.
        let mut renderer = renderer_with_zmap(shared).0;
        let job = ask(&mut renderer, Pane::Composite, &first, None, some).expect("a read");
        let mut prepared = read(job);
        prepared.colors.pop();
        assert!(
            renderer
                .publish_edited(
                    &prepared.job,
                    &mut prepared.samples,
                    &prepared.colors,
                    &prepared.weights,
                    None
                )
                .is_none(),
            "a read short of a colour publishes nothing"
        );
        assert!(renderer.composite_pane.coverage.is_none());
    }

    /// A 1024 px, three-sample frame of distinct samples.
    fn wide_frame(dir: &Path) -> PathBuf {
        let path = dir.join("wide.tif");
        let mut writer = TiffWriter::create(
            &path,
            TiffSpec {
                width: 1024,
                height: 1024,
                samples_per_pixel: 3,
                description: None,
            },
        )
        .expect("the frame file is created");
        let rect = Rect::new(0, 0, 1024, 1024);
        writer
            .write_tile(rect, &pattern(1024 * 1024 * 3, 11))
            .expect("the frame tile is written");
        writer.finish().expect("the frame file is finished");
        path
    }

    fn a_pan_publish_uploads_only_the_strip(shared: Shared) {
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let wide = wide_frame(scratch.path());
        let texels_of = |rects: &[Rect]| -> u64 {
            rects
                .iter()
                .map(|rect| u64::from(rect.width) * u64::from(rect.height))
                .sum()
        };
        for (label, visible) in [("small view", 16u32), ("large view", 384)] {
            let mut renderer = renderer_with(shared, &wide);
            let first = ask(
                &mut renderer,
                Pane::Frame,
                &draw_of((300, 300, visible, visible), 1),
                None,
                None,
            )
            .expect("the first view reads");
            assert!(land(&mut renderer, first, None));
            let job = ask(
                &mut renderer,
                Pane::Frame,
                &draw_of((368, 309, visible, visible), 1),
                None,
                None,
            )
            .expect("the pan reads");
            let rects = job.patch.clone().expect("a strip read").rects;
            let mut prepared = read(job);
            let before = accounting_snapshot();
            assert!(
                renderer
                    .publish_edited(&prepared.job, &mut prepared.samples, &[], &[], None)
                    .is_some()
            );
            let after = accounting_snapshot();
            let packed: u64 = rects
                .iter()
                .map(|rect| packed_rect_bytes(u64::from(rect.width) * u64::from(rect.height)))
                .sum();
            assert_eq!(
                after.upload_bytes - before.upload_bytes,
                packed,
                "{label}: the strips' packed samples"
            );
            let view = u64::from(prepared.job.draw.extent().0).pow(2);
            assert!(texels_of(&rects) < view, "{label}: less than the view");
        }

        let origin = lighten_origin();
        let (mut renderer, sources) = renderer_with_zmap(shared);
        let overlay = stroke_overlay(&origin, sources, 6.0, &[], None);
        let draw = |x, y| draw_of((x, y, 16, 16), 1);
        let first = ask(
            &mut renderer,
            Pane::Composite,
            &draw(300, 300),
            None,
            Some(&overlay),
        )
        .expect("the first view reads");
        assert!(land(&mut renderer, first, None));
        let job = ask(
            &mut renderer,
            Pane::Composite,
            &draw(368, 309),
            None,
            Some(&overlay),
        )
        .expect("the pan reads");
        let rects = job.patch.clone().expect("a strip read").rects;
        let mut prepared = read(job);
        let before = accounting_snapshot();
        assert!(
            renderer
                .publish_edited(
                    &prepared.job,
                    &mut prepared.samples,
                    &prepared.colors,
                    &prepared.weights,
                    None
                )
                .is_some()
        );
        let texels = texels_of(&rects);
        assert_eq!(
            accounting_snapshot().upload_bytes - before.upload_bytes,
            rects
                .iter()
                .map(|rect| packed_rect_bytes(u64::from(rect.width) * u64::from(rect.height)))
                .sum::<u64>()
                + 4 * texels,
            "the strips' packed samples plus 4 bytes of colour a texel"
        );
    }

    /// Runs `body`, re-raising a failure with `name` in front of its message.
    fn block(name: &str, body: impl FnOnce()) {
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
            let message = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(ToString::to_string))
                .unwrap_or_default();
            panic!("{name}: {message}");
        }
    }

    /// One child, one device: timing accounting and device loss are
    /// process-global, so the blocks share the child and the device-loss block
    /// runs last.
    #[test]
    fn canvas_device_blocks_run_in_one_isolated_child() {
        if !in_isolated_child("canvas_device_blocks_run_in_one_isolated_child") {
            return;
        }
        focusforge_core::timing::enable_trace_accounting();
        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        block("import failure", || {
            import_failure_keeps_the_previous_image_and_records_the_spec(shared)
        });
        block("lifecycle", || {
            lifecycle_keeps_readers_and_rebuilds_gpu_draws(shared)
        });
        block("guarded resize", || {
            a_guarded_resize_or_source_replacement_releases_the_superseded_texture(shared)
        });
        block("attach accounting", || {
            each_attach_builds_one_display_renderer_whose_source_buffer_follows_guarded_draws(
                shared,
            )
        });
        block("changed-area upload", || {
            a_changed_area_publish_uploads_only_the_changed_rect(shared)
        });
        block("pan strip upload", || {
            a_pan_publish_uploads_only_the_strip(shared)
        });
        block("lost device", || {
            a_lost_device_creates_no_texture_buffer_or_render(shared)
        });
    }
}

/// What can go wrong opening the composite a [`CanvasRenderer`] holds open
/// for the life of the loaded project.
#[derive(Debug, thiserror::Error)]
pub enum CanvasRendererError {
    #[error("failed to open composite {}: {source}", path.display())]
    Composite {
        path: PathBuf,
        // Boxed: `TiffError` is larger on Windows, where an `OsString` is 32 bytes.
        #[source]
        source: Box<TiffError>,
    },
}

/// An open plane file as [`CanvasRenderer::set_planes`] tells two apart: its
/// path, size and last write time.
#[derive(Clone, PartialEq)]
struct PlaneFile {
    path: PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

impl PlaneFile {
    fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            path: path.to_path_buf(),
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

/// What a [`CanvasRenderer::brush_preview_layer`] answer was built from.
struct PreviewMemo {
    spec: BrushPreviewSpec,
    draw: PaneDraw,
    inputs: u64,
    layer: Option<(slint::Image, (f32, f32, f32, f32))>,
}

/// The composite pane's GPU-owned state, the frame pane's own, the one
/// [`DisplayRenderer`] every pane renders through, and the CPU scratch the
/// synchronous redraws read into. A pane's read is a [`PaneJob`] (none when
/// its [`PaneTexture`] already covers the draw) that [`Self::publish_edited`] renders
/// once its samples exist; the `redraw_*` methods do both in place. The
/// sealed composite and Z-Map are optional: a tab with nothing sealed still
/// gets a frame pane. The Z-Map is the index source for the overlay and the
/// pipette and is never drawn as a pane of its own.
pub struct CanvasRenderer {
    device: Option<wgpu::Device>,
    queue: Option<wgpu::Queue>,
    display_renderer: Option<DisplayRenderer>,
    brush_preview: Option<BrushPreviewRenderer>,
    /// The texture [`Self::brush_preview_layer`] draws into.
    brush_preview_pane: PaneTexture,
    /// Counts every change to the retained samples the preview reads.
    preview_inputs: u64,
    /// The last [`Self::brush_preview_layer`] answer and what it was built from.
    brush_preview_last: Option<PreviewMemo>,
    sample_scratch: Vec<u16>,
    color_scratch: Vec<[u8; 3]>,
    composite: Option<Arc<TiffStack>>,
    zmap: Option<Arc<ZMapReader>>,
    /// The files [`Self::set_planes`] last opened.
    planes: Option<(PlaneFile, Option<PlaneFile>)>,
    /// The folder of the open planes when [`Self::set_live_planes`] opened
    /// them.
    live_folder: Option<PathBuf>,
    /// What [`Self::set_clip_source`] last built `clip` from.
    clip_source: Option<(PathBuf, Vec<u32>)>,
    /// The highlight clip the open composite narrows with, for a RAW document.
    clip: Option<HighlightClip>,
    composite_pane: PaneTexture,
    frame: crate::canvas::FrameSource,
    frame_pane: PaneTexture,
    /// The low-detail whole-image textures drawn beneath each pane's exact
    /// one.
    frame_backdrop: PaneTexture,
    composite_backdrop: PaneTexture,
    /// The last stamp issued: every job takes the next one, and a reset
    /// refuses everything up to the current value.
    stamp: u64,
    /// Each region installed into the tiles that the composite pane has not
    /// shown, with the generation that install moved the tiles to.
    pending_installs: Vec<(u64, Rect)>,
    /// The state the Composite shows once every patch read issued for it has
    /// landed; `None` with none in flight.
    patch_tail: Option<EditState>,
}

impl Default for CanvasRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl CanvasRenderer {
    /// A renderer with nothing open yet.
    pub fn new() -> Self {
        Self {
            device: None,
            queue: None,
            display_renderer: None,
            brush_preview: None,
            brush_preview_pane: PaneTexture::default(),
            preview_inputs: 0,
            brush_preview_last: None,
            sample_scratch: Vec::new(),
            color_scratch: Vec::new(),
            composite: None,
            zmap: None,
            planes: None,
            live_folder: None,
            clip_source: None,
            clip: None,
            composite_pane: PaneTexture::default(),
            frame: crate::canvas::FrameSource::default(),
            frame_pane: PaneTexture::default(),
            frame_backdrop: PaneTexture::default(),
            composite_backdrop: PaneTexture::default(),
            stamp: 0,
            pending_installs: Vec::new(),
            patch_tail: None,
        }
    }

    fn next_stamp(&mut self) -> u64 {
        self.stamp += 1;
        self.stamp
    }

    /// Empties the composite pane and its backdrop and refuses every job
    /// issued so far for them.
    fn reset_planes(&mut self) {
        self.preview_inputs += 1;
        self.pending_installs.clear();
        self.patch_tail = None;
        let stamp = self.next_stamp();
        self.composite_pane = PaneTexture::fresh(stamp);
        self.composite_backdrop = PaneTexture::fresh(stamp);
    }

    /// Keeps the composite pane and its backdrop on screen as stale and
    /// refuses every job issued so far for them.
    fn retire_planes(&mut self) {
        self.preview_inputs += 1;
        self.pending_installs.clear();
        self.patch_tail = None;
        let stamp = self.next_stamp();
        self.composite_pane.retire(stamp);
        self.composite_backdrop.retire(stamp);
    }

    /// Empties the frame pane and refuses every job issued so far for it.
    fn reset_frame(&mut self) {
        self.preview_inputs += 1;
        let stamp = self.next_stamp();
        self.frame_pane = PaneTexture::fresh(stamp);
        self.frame_backdrop = PaneTexture::fresh(stamp);
    }

    /// Keeps the frame pane and its backdrop on screen as stale and refuses
    /// every job issued so far for them.
    fn retire_frame(&mut self) {
        self.preview_inputs += 1;
        let stamp = self.next_stamp();
        self.frame_pane.retire(stamp);
        self.frame_backdrop.retire(stamp);
    }

    fn texture_mut(&mut self, pane: Pane, backdrop: bool) -> &mut PaneTexture {
        match (pane, backdrop) {
            (Pane::Frame, true) => &mut self.frame_backdrop,
            (Pane::Composite, true) => &mut self.composite_backdrop,
            (pane, false) => self.pane_mut(pane),
        }
    }

    fn pane_mut(&mut self, pane: Pane) -> &mut PaneTexture {
        match pane {
            Pane::Frame => &mut self.frame_pane,
            Pane::Composite => &mut self.composite_pane,
        }
    }

    fn pane_ref(&self, pane: Pane) -> &PaneTexture {
        match pane {
            Pane::Frame => &self.frame_pane,
            Pane::Composite => &self.composite_pane,
        }
    }

    fn source_size(&self, pane: Pane) -> Option<(u32, u32)> {
        match pane {
            Pane::Frame => self.frame.dimensions(),
            Pane::Composite => {
                let header = self.composite.as_ref()?.header(0);
                Some((header.width, header.height))
            }
        }
    }

    /// Uses Slint's surface-compatible device for future canvas draws,
    /// building the one shared [`DisplayRenderer`] every pane renders
    /// through.
    pub fn attach_device(&mut self, device: wgpu::Device, queue: wgpu::Queue) {
        self.detach_device();
        self.display_renderer = Some(DisplayRenderer::new(&device));
        self.brush_preview = Some(BrushPreviewRenderer::new(&device));
        self.device = Some(device);
        self.queue = Some(queue);
    }

    /// Releases resources bound to Slint's device while keeping source readers.
    pub fn detach_device(&mut self) {
        self.reset_planes();
        self.reset_frame();
        self.display_renderer = None;
        self.brush_preview = None;
        self.brush_preview_pane = PaneTexture::default();
        self.brush_preview_last = None;
        self.device = None;
        self.queue = None;
    }

    fn device_queue(&self) -> Option<(wgpu::Device, wgpu::Queue)> {
        Some((self.device.as_ref()?.clone(), self.queue.as_ref()?.clone()))
    }

    /// [`Self::set_planes`] for a pair a live preview wrote into its own
    /// folder: a composite of the size of the one open from that folder leaves
    /// the pane's picture up until the new one is drawn. Planes from anywhere
    /// else are dropped first.
    pub(crate) fn set_live_planes(
        &mut self,
        composite: &Path,
        zmap: &Path,
    ) -> Result<(), CanvasRendererError> {
        let folder = composite.parent().map(Path::to_path_buf);
        if self.live_folder != folder {
            self.clear_planes();
        }
        let before = self.source_size(Pane::Composite);
        let opened = self.open_planes(composite, Some(zmap))?;
        self.live_folder = folder;
        if !opened {
            return Ok(());
        }
        if self.source_size(Pane::Composite) == before {
            self.retire_planes();
        } else {
            self.reset_planes();
        }
        Ok(())
    }

    /// Opens `composite`, and `zmap` when given, as this renderer's planes,
    /// replacing whichever were open before. Files already open (same paths,
    /// sizes and write times) stay as they are, with the reads in flight for
    /// them still valid. A composite that fails to open is an error naming
    /// it, leaving the previous planes untouched. A Z-Map that fails to open
    /// is logged and left closed: the composite draws without it, and only
    /// the overlay is lost.
    pub fn set_planes(
        &mut self,
        composite_path: &Path,
        zmap_path: Option<&Path>,
    ) -> Result<(), CanvasRendererError> {
        if self.open_planes(composite_path, zmap_path)? {
            self.reset_planes();
        }
        Ok(())
    }

    /// Opens the plane files; false when they are the ones already open. The
    /// caller then empties or retires the composite pane.
    fn open_planes(
        &mut self,
        composite_path: &Path,
        zmap_path: Option<&Path>,
    ) -> Result<bool, CanvasRendererError> {
        let files = PlaneFile::of(composite_path)
            .map(|composite| (composite, zmap_path.and_then(PlaneFile::of)));
        if files.is_some() && files == self.planes {
            return Ok(false);
        }
        let composite = TiffStack::open_staged(composite_path).map_err(|source| {
            CanvasRendererError::Composite {
                path: composite_path.to_path_buf(),
                source: Box::new(source),
            }
        })?;
        self.zmap = zmap_path.and_then(|path| match ZMapReader::open(path) {
            Ok(zmap) => Some(Arc::new(zmap)),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "the Z-Map could not be opened");
                None
            }
        });
        self.composite = Some(Arc::new(composite));
        self.planes = files;
        self.live_folder = None;
        self.forget_clip();
        Ok(true)
    }

    /// Sets the first source frame and equalization gains the open
    /// composite's highlight clip is built from, `None` for a document with
    /// none. A float, three-sample composite of a RAW source then reads
    /// through the clip, as the 16-bit export narrows it. Setting the source
    /// already set changes nothing; [`Self::set_planes`] reopening the
    /// composite forgets it.
    pub fn set_clip_source(&mut self, source: Option<(&Path, &[u32])>) {
        let source = source.map(|(first, gains)| (first.to_path_buf(), gains.to_vec()));
        if source == self.clip_source {
            return;
        }
        let clip = self.composite.as_ref().and_then(|composite| {
            let (first, gains) = source.as_ref()?;
            let header = composite.header(0);
            document_clip(
                Some(first),
                gains,
                composite.sample_format(),
                header.samples_per_pixel,
            )
        });
        self.clip_source = source;
        if clip != self.clip {
            self.clip = clip;
            self.reset_planes();
            self.reset_frame();
        }
    }

    /// Drops the open planes, leaving the frame half untouched unless it was
    /// read through their clip.
    pub fn clear_planes(&mut self) {
        self.composite = None;
        self.zmap = None;
        self.planes = None;
        self.live_folder = None;
        self.forget_clip();
        self.reset_planes();
    }

    /// Drops the clip and its source; a frame pane read through the clip is
    /// emptied.
    fn forget_clip(&mut self) {
        self.clip_source = None;
        if self.clip.take().is_some() {
            self.reset_frame();
        }
    }

    /// The frame pane's currently open path, if any.
    pub fn frame_path(&self) -> Option<&Path> {
        self.frame.path()
    }

    /// The frame pane's currently recorded view, if any.
    pub fn frame_view(&self) -> Option<FrameView> {
        self.frame.view()
    }

    /// Opens `path` as the frame pane's source under `budget`, dropping
    /// whatever was open first, and records `view` for the frame pane's
    /// reads to warp through. `Err` leaves nothing open.
    pub fn set_frame(
        &mut self,
        path: &Path,
        view: Option<FrameView>,
        budget: HostBudget,
    ) -> Result<(), FrameError> {
        let before = self.frame.dimensions();
        let result = {
            let _scope = measurement_scope("gui_frame_open");
            self.frame.set(path, view, budget)
        };
        if result.is_ok() && self.frame.dimensions() == before {
            self.retire_frame();
        } else {
            self.reset_frame();
        }
        result
    }

    /// Records the frame list a JPEG frame is read through
    /// ([`crate::canvas::FrameSource::set_stack`]); takes effect with the
    /// next [`Self::set_frame`].
    pub fn set_frame_stack(&mut self, paths: &[PathBuf]) {
        self.frame.set_stack(paths);
    }

    /// Records the reader of the whole frame list a listed RAW frame is read
    /// through ([`crate::canvas::FrameSource::set_shared_frames`]); takes
    /// effect with the next [`Self::set_frame`].
    pub fn set_frame_shared(&mut self, shared: Option<crate::canvas::SharedFrames>) {
        self.frame.set_shared_frames(shared);
    }

    /// Answers an exact frame-pane read that failed: when the read belongs to
    /// the frame still open, drops that frame and empties the pane and its
    /// backdrop, and returns its path. `None` for a read of a frame since
    /// replaced.
    pub fn frame_read_failed(&mut self, stamp: u64) -> Option<PathBuf> {
        if !self.frame_pane.floor.accept(stamp) {
            return None;
        }
        let path = self.frame.path()?.to_path_buf();
        self.clear_frame();
        Some(path)
    }

    /// Sets the develop precision the frame pane reads a RAW frame at. A
    /// change empties the pane and drops the open frame
    /// ([`crate::canvas::FrameSource::set_raw_precision`]).
    pub fn set_frame_precision(&mut self, precision: crate::job::RawPrecision) {
        if self.frame.set_raw_precision(precision) {
            self.reset_frame();
        }
    }

    /// Starts decoding the open JPEG frame's neighbours in the background;
    /// `true` when it started a decode
    /// ([`crate::canvas::FrameSource::warm_neighbours`]).
    pub fn warm_frame_neighbours(&mut self) -> bool {
        self.frame.warm_neighbours()
    }

    /// Advises the reader of the frames beside the open one for the view
    /// `draw` rests on ([`crate::canvas::FrameSource::advise_neighbours`]).
    pub fn advise_frame_neighbours(&mut self, draw: &PaneDraw) -> bool {
        let (x, y, width, height) = draw.src;
        self.frame.advise_neighbours(Rect::new(x, y, width, height))
    }

    /// Drops the open frame, if any.
    pub fn clear_frame(&mut self) {
        self.frame.clear();
        self.reset_frame();
    }

    /// The job that brings the composite pane to `draw`, `None` when
    /// that pane already covers `draw.src`/`draw.step` under the same edit
    /// generation and overlay (whatever `dst` and `pixelated` now are; work
    /// still in flight for it is retired), with no planes or device, or an
    /// out-of-bounds `draw.src`. Only a three-sample overlay over an open
    /// Z-Map also reads its indices; the composite draws without it.
    pub fn request_planes(
        &mut self,
        draw: &PaneDraw,
        generation: Option<u64>,
        overlay: Option<&OverlayDraw>,
    ) -> Option<PaneJob> {
        self.plane_job(draw, generation, overlay, false)
    }

    /// The job that brings the composite pane's backdrop to `draw`, the
    /// whole image at a coarse step. `None` when the backdrop covers that
    /// content or a job for it was already issued -- a pan or zoom never
    /// asks again -- and otherwise as [`Self::request_planes`].
    pub fn request_plane_backdrop(
        &mut self,
        draw: &PaneDraw,
        generation: Option<u64>,
        overlay: Option<&OverlayDraw>,
    ) -> Option<PaneJob> {
        self.plane_job(draw, generation, overlay, true)
    }

    fn plane_job(
        &mut self,
        draw: &PaneDraw,
        generation: Option<u64>,
        overlay: Option<&OverlayDraw>,
        backdrop: bool,
    ) -> Option<PaneJob> {
        self.device.as_ref()?;
        let composite = self.composite.as_ref()?.clone();
        let header = composite.header(0);
        let size = (header.width, header.height);
        let overlay = overlay.filter(|_| header.samples_per_pixel == 3);
        let indices = overlay.and(self.zmap.clone());
        let state = EditState {
            generation,
            overlay: overlay.cloned(),
        };
        let reader = self.composite_reader()?;
        self.request(
            Pane::Composite,
            backdrop,
            draw,
            size,
            reader,
            indices,
            state,
        )
    }

    /// The composite as the pane reads it.
    fn composite_reader(&self) -> Option<Arc<dyn PaneReader>> {
        let composite = self.composite.as_ref()?.clone();
        let reader: Arc<dyn PaneReader> = match &self.clip {
            Some(clip) => Arc::new(ClippedComposite::new(composite, clip.clone())),
            None => composite,
        };
        Some(reader)
    }

    /// Forgets the patch reads in flight, for when the preparer holds none:
    /// the next request reads the whole view if the pane does not show it.
    pub fn drop_queued_patches(&mut self) {
        self.patch_tail = None;
        self.composite_pane.pending_pan = None;
        self.frame_pane.pending_pan = None;
    }

    /// The job that brings the frame pane to `draw`; `None` as
    /// [`Self::request_planes`], with no frame open in place of no planes.
    pub fn request_frame(&mut self, draw: &PaneDraw) -> Option<PaneJob> {
        self.frame_job(draw, false)
    }

    /// The frame pane's backdrop job; `None` as
    /// [`Self::request_plane_backdrop`].
    pub fn request_frame_backdrop(&mut self, draw: &PaneDraw) -> Option<PaneJob> {
        self.frame_job(draw, true)
    }

    fn frame_job(&mut self, draw: &PaneDraw, backdrop: bool) -> Option<PaneJob> {
        self.device.as_ref()?;
        let frame_size = self.frame.dimensions()?;
        let reader = self.frame.reader(self.clip.as_ref())?;
        self.request(
            Pane::Frame,
            backdrop,
            draw,
            frame_size,
            reader,
            None,
            EditState::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn request(
        &mut self,
        pane: Pane,
        backdrop: bool,
        draw: &PaneDraw,
        source_size: (u32, u32),
        reader: Arc<dyn PaneReader>,
        indices: Option<Arc<ZMapReader>>,
        state: EditState,
    ) -> Option<PaneJob> {
        let max_texture_dimension = self.device.as_ref()?.limits().max_texture_dimension_2d;
        if !visible_draw_fits(source_size, draw) {
            return None;
        }
        let texture = self.texture_mut(pane, backdrop);
        if backdrop
            && (texture.covers(draw.src, draw.step, &state)
                || texture.requested(draw.src, draw.step, &state))
        {
            return None;
        }
        if pane == Pane::Composite && !backdrop && self.patch_tail.is_none() {
            self.composite_pane.adopt_landing(&state);
        }
        if pane == Pane::Composite
            && !backdrop
            && self.composite_pane.covers_live(
                draw.src,
                draw.step,
                &state,
                self.patch_tail.as_ref(),
            )
        {
            return None;
        }
        if !backdrop && self.pane_ref(pane).pan_pending(draw.src, draw.step, &state) {
            return None;
        }
        let tail_free = pane != Pane::Composite || self.patch_tail.is_none();
        let stamp = self.next_stamp();
        let texture = self.texture_mut(pane, backdrop);
        if texture.covers(draw.src, draw.step, &state) {
            texture.floor.reset(stamp);
            return None;
        }
        let guarded = draw.guarded(
            ImageSize {
                width: source_size.0,
                height: source_size.1,
            },
            max_texture_dimension,
        )?;
        if !visible_draw_fits(source_size, &guarded) {
            return None;
        }
        if backdrop {
            texture.requested = Some((draw.src, draw.step, state.clone()));
        }
        let patch = (!backdrop && tail_free)
            .then(|| texture.pan_patch(&guarded, &state))
            .flatten();
        if patch.is_some() {
            texture.pending_pan = Some((guarded.src, guarded.step, state.clone()));
        }
        Some(PaneJob {
            pane,
            draw: guarded,
            stamp,
            reader,
            indices,
            state,
            backdrop,
            patch,
        })
    }

    /// Applies a landed pan read: the texels the pane shows move to where the
    /// new view holds them, and the bands read for the rest are merged,
    /// retained and drawn. `None`, with the pane untouched, when the pane no
    /// longer shows the view the read moves from, the read is short, or the
    /// device is gone.
    fn publish_pan(
        &mut self,
        job: &PaneJob,
        samples: &[u16],
        colors: &[[u8; 3]],
        weights: &[u8],
        edited: Option<&EditedView>,
    ) -> Option<slint::Image> {
        let patch = job.patch.as_ref()?;
        let (device, queue) = self.device_queue()?;
        let step_nz = job.draw.step;
        let step = step_nz.get();
        let (width, height) = job.draw.extent();
        let spp = job.reader.samples_per_pixel() as usize;
        let texels: usize = patch
            .rects
            .iter()
            .map(|rect| rect.width.div_ceil(step) as usize * rect.height.div_ceil(step) as usize)
            .sum();
        let wants_colors = job.overlaid();
        let pane = match job.pane {
            Pane::Composite => &mut self.composite_pane,
            Pane::Frame => &mut self.frame_pane,
        };
        let intact = !pane.stale
            && !focusforge_gpu::errors::device_lost()
            && pane.coverage.as_ref() == Some(&patch.base)
            && patch.base.1 == step_nz
            && pane
                .display_texture
                .as_ref()
                .is_some_and(|texture| (texture.width(), texture.height()) == (width, height))
            && pane.retained_spp as usize == spp
            && pane.retained.len() == width as usize * height as usize * spp
            && samples.len() == texels * spp
            && colors.len() == if wants_colors { texels } else { 0 }
            && (weights.is_empty() || weights.len() == colors.len());
        let (true, Some(renderer), Some(texture)) = (
            intact,
            self.display_renderer.as_mut(),
            pane.display_texture.as_ref(),
        ) else {
            return None;
        };
        let moved = |new: u32, old: u32| (i64::from(old) - i64::from(new)) / i64::from(step);
        let shift = (
            moved(job.draw.src.0, patch.base.0.0),
            moved(job.draw.src.1, patch.base.0.1),
        );
        renderer.shift(&device, &queue, texture, (shift.0 as i32, shift.1 as i32));
        shift_texels(
            &mut pane.retained,
            (width as usize, height as usize),
            spp,
            shift,
        );
        let keeps_colors =
            wants_colors && pane.retained_colors.len() == width as usize * height as usize;
        if keeps_colors {
            shift_texels(
                &mut pane.retained_colors,
                (width as usize, height as usize),
                1,
                shift,
            );
        } else {
            pane.retained_colors.clear();
        }
        let keeps_weights = keeps_colors
            && !weights.is_empty()
            && pane.retained_weights.len() == width as usize * height as usize;
        if keeps_weights {
            shift_texels(
                &mut pane.retained_weights,
                (width as usize, height as usize),
                1,
                shift,
            );
        } else {
            pane.retained_weights.clear();
        }
        let edited =
            edited.filter(|_| job.pane == Pane::Composite && job.state.generation.is_some());
        let alpha = job.state.overlay.as_ref().map(|overlay| overlay.alpha);
        let mut at = 0;
        for &rect in &patch.rects {
            let (rect_w, rect_h) = (rect.width.div_ceil(step), rect.height.div_ceil(step));
            let count = rect_w as usize * rect_h as usize;
            let (tx0, ty0) = (
                (rect.x - job.draw.src.0) / step,
                (rect.y - job.draw.src.1) / step,
            );
            let merged = &mut self.sample_scratch;
            merged.clear();
            merged.extend_from_slice(&samples[at * spp..(at + count) * spp]);
            if let Some(view) = edited {
                let _lookup = measurement_scope("gui_publish_overlay_lookup");
                crate::canvas::overlay_edited(
                    merged,
                    rect,
                    step_nz,
                    pane.retained_spp,
                    view.tiles,
                    self.clip.as_ref(),
                );
            }
            let target = Rect::new(tx0, ty0, rect_w, rect_h);
            blit_texels(&mut pane.retained, width, target, spp, merged);
            if keeps_colors {
                blit_texels(
                    &mut pane.retained_colors,
                    width,
                    target,
                    1,
                    &colors[at..at + count],
                );
            }
            if keeps_weights {
                blit_texels(
                    &mut pane.retained_weights,
                    width,
                    target,
                    1,
                    &weights[at..at + count],
                );
            }
            let _upload = measurement_scope("gui_publish_upload");
            let drawn = match alpha.filter(|_| wants_colors) {
                Some(alpha) => renderer.render_overlay_rect(
                    &device,
                    &queue,
                    texture,
                    target,
                    merged,
                    &colors[at..at + count],
                    weights.get(at..at + count).unwrap_or_default(),
                    alpha,
                ),
                None => {
                    renderer.render_rect(&device, &queue, texture, target, merged, spp as u32, 0)
                }
            };
            if let Err(err) = drawn {
                tracing::warn!(%err, "the pane draw was refused; the pane keeps its image");
                pane.refused();
                return None;
            }
            at += count;
        }
        pane.mark_covered(job.draw.src, step_nz, job.state.clone());
        let image = pane.image();
        if let (Pane::Composite, Some(shown)) = (job.pane, job.state.generation) {
            self.pending_installs.retain(|&(at, _)| at > shown);
        }
        self.preview_inputs += 1;
        Some(image)
    }

    /// Renders `samples` (read for `job`) into the job's pane and returns
    /// the pane's image. `colors` is the overlay's colour per texel (empty
    /// when the job has no overlay). `edited`, present on a job
    /// issued under an edit generation, overlays the composite with the
    /// resident tiles' pixel wherever one is held; the job's
    /// own overlay blends the rainbow over a three-sample composite. `None`,
    /// with nothing rendered or uploaded, when the job is stale -- issued
    /// before a source, plane or device change or before a newer job for the
    /// pane published -- or when there is no device. A whole view the pane
    /// takes is kept by swapping `samples` with the pane's retained samples,
    /// the edit session's tiles merged in place first.
    pub fn publish_edited(
        &mut self,
        job: &PaneJob,
        samples: &mut Vec<u16>,
        colors: &[[u8; 3]],
        weights: &[u8],
        edited: Option<&EditedView>,
    ) -> Option<slint::Image> {
        let (device, queue) = self.device_queue()?;
        if !self
            .texture_mut(job.pane, job.backdrop)
            .floor
            .accept(job.stamp)
        {
            return None;
        }
        if job.patch.is_some() {
            return self.publish_pan(job, samples, colors, weights, edited);
        }
        let (width, height) = job.draw.extent();
        // A whole read of an overlay's colours that came back short would draw
        // without it and still claim the overlay.
        if job.pane == Pane::Composite
            && !job.backdrop
            && job.overlaid()
            && colors.len() != width as usize * height as usize
        {
            return None;
        }
        let renderer = self.display_renderer.as_mut()?;
        let texture = match (job.pane, job.backdrop) {
            (Pane::Frame, false) => &mut self.frame_pane,
            (Pane::Composite, false) => &mut self.composite_pane,
            (Pane::Frame, true) => &mut self.frame_backdrop,
            (Pane::Composite, true) => &mut self.composite_backdrop,
        };
        if texture.covers(job.draw.src, job.draw.step, &job.state) {
            return Some(texture.image());
        }
        let samples_per_pixel = job.reader.samples_per_pixel();
        let (x, y, src_width, src_height) = job.draw.src;
        let rect = Rect::new(x, y, src_width, src_height);
        let step = job.draw.step;
        let edited = edited.filter(|_| job.state.generation.is_some());
        let drawn = match job.pane {
            Pane::Composite => {
                if let Some(view) = edited {
                    let _lookup = measurement_scope("gui_publish_overlay_lookup");
                    crate::canvas::overlay_edited(
                        samples,
                        rect,
                        step,
                        samples_per_pixel,
                        view.tiles,
                        self.clip.as_ref(),
                    );
                }
                let composite = &samples[..];
                let _upload = measurement_scope("gui_publish_upload");
                match &job.state.overlay {
                    Some(overlay) if !colors.is_empty() => texture.ensure_and_render_overlay(
                        renderer,
                        &device,
                        &queue,
                        width,
                        height,
                        composite,
                        colors,
                        weights,
                        overlay.alpha,
                    ),
                    _ => texture.ensure_and_render(
                        renderer,
                        &device,
                        &queue,
                        width,
                        height,
                        composite,
                        samples_per_pixel,
                    ),
                }
            }
            _ => {
                let _upload = measurement_scope("gui_publish_upload");
                texture.ensure_and_render(
                    renderer,
                    &device,
                    &queue,
                    width,
                    height,
                    samples,
                    samples_per_pixel,
                )
            }
        };
        if let Err(err) = drawn {
            tracing::warn!(%err, "the pane draw was refused; the pane keeps its image");
            texture.refused();
            return None;
        }
        let (drawn_colors, drawn_weights): (&[[u8; 3]], &[u8]) =
            if job.pane == Pane::Composite && !job.backdrop && job.state.overlay.is_some() {
                (colors, weights)
            } else {
                (&[], &[])
            };
        texture.retain(samples, samples_per_pixel, drawn_colors, drawn_weights);
        self.preview_inputs += 1;
        texture.mark_covered(job.draw.src, job.draw.step, job.state.clone());
        let image = texture.image();
        if let (Pane::Composite, false) = (job.pane, job.backdrop) {
            self.patch_tail = None;
            if let Some(shown) = job.state.generation {
                self.pending_installs.retain(|&(at, _)| at > shown);
            }
        }
        Some(image)
    }

    /// Brings the exact Composite up to the installs in `regions` (the
    /// install log at `generation`) by uploading the changed texels at once.
    /// With an overlay whose dragged stroke only grew they are recoloured from
    /// the retained colours, the appended segments painted over them; that
    /// needs no patch read in flight and no origin reads, else a patch read is
    /// returned and [`Self::publish_for_generation`] applies it. A region a
    /// restore logged can unfill texels the pane shows edited, so it is always
    /// patched from a read of the sealed composite. `None`: no coverage,
    /// stale, another overlay change, a lost device or an install gap.
    pub fn publish_installed(
        &mut self,
        regions: &[Rect],
        generation: u64,
        overlay: Option<&OverlayDraw>,
        edited: &EditedView,
    ) -> Option<InstallResult> {
        let first = (generation + 1).saturating_sub(regions.len() as u64);
        self.pending_installs
            .extend((first..).zip(regions).map(|(at, &region)| (at, region)));
        let (device, queue) = self.device_queue()?;
        if focusforge_gpu::errors::device_lost() {
            return None;
        }
        let overlay = overlay.filter(|_| {
            self.composite
                .as_ref()
                .is_some_and(|composite| composite.header(0).samples_per_pixel == 3)
        });
        let pane = &self.composite_pane;
        let ((src_x, src_y, src_w, src_h), step_nz, covered) = pane.coverage.as_ref()?;
        let (src_x, src_y, src_w, src_h) = (*src_x, *src_y, *src_w, *src_h);
        let step_nz = *step_nz;
        let step = step_nz.get();
        let state = self.patch_tail.clone().unwrap_or_else(|| covered.clone());
        let EditState {
            generation: Some(shown),
            overlay: was,
        } = &state
        else {
            return None;
        };
        let shown = *shown;
        let (width, height) = (src_w.div_ceil(step), src_h.div_ceil(step));
        let spp = pane.retained_spp as usize;
        let texture = pane.display_texture.as_ref()?;
        if pane.stale
            || (texture.width(), texture.height()) != (width, height)
            || pane.retained.len() != width as usize * height as usize * spp
        {
            return None;
        }
        let patching = match (was, overlay) {
            (None, None) => false,
            (Some(was), Some(now)) if now == was || now.extends(was) => true,
            _ => return None,
        };
        self.pending_installs.retain(|&(at, _)| at > shown);
        let unbroken = (shown + 1..)
            .zip(&self.pending_installs)
            .all(|(want, &(at, _))| at == want);
        if !unbroken || self.pending_installs.last().map(|&(at, _)| at) != Some(generation) {
            return None;
        }

        let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
        for (_, region) in &self.pending_installs {
            x0 = x0.min(region.x);
            y0 = y0.min(region.y);
            x1 = x1.max(region.x + region.width);
            y1 = y1.max(region.y + region.height);
        }
        let mut appended = None;
        if let (Some(was), Some(now)) = (was, overlay)
            && now != was
        {
            let info = self.zmap.as_ref()?.info();
            let Some(Op::BrushStroke {
                source,
                path,
                radius,
                softness,
                mode,
                opacity,
            }) = now.ops.last()
            else {
                return None;
            };
            let drawn = was.ops_key.live.map_or(0, |(_, len)| len);
            let appended = appended.insert(Op::BrushStroke {
                source: source.clone(),
                path: path.get(drawn.saturating_sub(1)..)?.to_vec(),
                radius: *radius,
                softness: *softness,
                mode: *mode,
                opacity: *opacity,
            });
            let Ok(grown) = footprint(appended, info) else {
                return None;
            };
            if let Some(grown) = grown {
                x0 = x0.min(grown.x);
                y0 = y0.min(grown.y);
                x1 = x1.max(grown.x + grown.width);
                y1 = y1.max(grown.y + grown.height);
            }
        }
        // The texels whose source position lies in `lo..hi` along one axis.
        let lattice = |origin: u32, lo: u32, hi: u32, count: u32| {
            let first = lo.saturating_sub(origin).div_ceil(step);
            (first, hi.saturating_sub(origin).div_ceil(step).min(count))
        };
        let (tx0, tx1) = lattice(src_x, x0, x1, width);
        let (ty0, ty1) = lattice(src_y, y0, y1, height);
        let changed = tx0 < tx1 && ty0 < ty1;
        let patch_rect = Rect::new(
            src_x + tx0 * step,
            src_y + ty0 * step,
            tx1.saturating_sub(tx0).saturating_sub(1) * step + 1,
            ty1.saturating_sub(ty0).saturating_sub(1) * step + 1,
        );
        // The colours need no reads when the pane holds the colours it shows
        // and the appended segments are a Normal or Detail stroke's.
        let recolour_here = patching
            && self.patch_tail.is_none()
            && pane.retained_colors.len() == width as usize * height as usize
            && appended.as_ref().is_none_or(|op| {
                self.zmap.as_ref().is_some_and(|zmap| {
                    !needs_mode_conditions(std::slice::from_ref(op), zmap.info(), patch_rect)
                })
            });
        let patch_read = edited.tiles.restored_after(shown)
            || self.patch_tail.is_some()
            || (patching && !recolour_here);
        let _publish = (!patch_read).then(|| {
            measurement_scope_with_edit(
                "gui_canvas_publish",
                EditSpanFields {
                    generation,
                    ..EditSpanFields::default()
                },
            )
        });
        if patch_read {
            let rects = changed.then_some(patch_rect).into_iter().collect();
            let src = (src_x, src_y, src_w, src_h);
            let new_state = EditState {
                generation: Some(generation),
                overlay: overlay.cloned(),
            };
            let reader = self.composite_reader()?;
            let indices = match overlay {
                Some(overlay) if overlay.peaking.is_none() => Some(self.zmap.clone()?),
                _ => None,
            };
            let before = self.stamp;
            let stamp = self.next_stamp();
            // Whole-view reads issued before this one would put older content
            // on the pane; earlier patches stay valid, ordered by their base.
            self.composite_pane.floor.reset(before);
            self.patch_tail = Some(new_state.clone());
            self.pending_installs.clear();
            return Some(InstallResult::Patch(Box::new(PaneJob {
                pane: Pane::Composite,
                draw: PaneDraw {
                    src,
                    dst: (0.0, 0.0, width as f32, height as f32),
                    crop: (0.0, 0.0, width as f32, height as f32),
                    pixelated: false,
                    step: step_nz,
                },
                stamp,
                reader,
                indices,
                state: new_state,
                backdrop: false,
                patch: Some(Patch {
                    rects,
                    base: (src, step_nz, state),
                }),
            })));
        }

        let renderer = self.display_renderer.as_mut()?;
        let pane = &mut self.composite_pane;
        let texture = pane.display_texture.as_ref()?;
        if changed {
            let (rect_w, rect_h) = (tx1 - tx0, ty1 - ty0);
            let row = rect_w as usize * spp;
            let texels = || (ty0..ty1).map(|ty| (ty * width + tx0) as usize);
            let rect = &mut self.sample_scratch;
            {
                let _copy = measurement_scope("gui_publish_copy");
                rect.clear();
                for at in texels() {
                    rect.extend_from_slice(&pane.retained[at * spp..at * spp + row]);
                }
            }
            {
                let _lookup = measurement_scope("gui_publish_overlay_lookup");
                crate::canvas::overlay_edited(
                    rect,
                    patch_rect,
                    step_nz,
                    pane.retained_spp,
                    edited.tiles,
                    self.clip.as_ref(),
                );
                for (at, patched) in texels().zip(rect.chunks_exact(row)) {
                    pane.retained[at * spp..at * spp + row].copy_from_slice(patched);
                }
            }
            let target = Rect::new(tx0, ty0, rect_w, rect_h);
            let drawn = match overlay.filter(|_| recolour_here) {
                Some(now) => {
                    let colors = &mut self.color_scratch;
                    colors.clear();
                    for at in texels() {
                        colors.extend_from_slice(&pane.retained_colors[at..at + rect_w as usize]);
                    }
                    if let Some(op) = &appended {
                        let _colors = measurement_scope("gui_patch_overlay_colors");
                        overlay_stroke_colors(
                            op,
                            now.ops.len() - 1,
                            self.zmap.as_ref()?.info(),
                            patch_rect,
                            step_nz,
                            &ModeConditions::default(),
                            &now.table,
                            &|id| now.checkpoint_colors.get(id).copied(),
                            colors,
                        );
                    }
                    for (at, painted) in texels().zip(colors.chunks_exact(rect_w as usize)) {
                        pane.retained_colors[at..at + painted.len()].copy_from_slice(painted);
                    }
                    let _upload = measurement_scope("gui_publish_upload");
                    let weights: Vec<u8> = texels()
                        .filter_map(|at| pane.retained_weights.get(at..at + rect_w as usize))
                        .flatten()
                        .copied()
                        .collect();
                    renderer.render_overlay_rect(
                        &device, &queue, texture, target, rect, colors, &weights, now.alpha,
                    )
                }
                None => {
                    let _upload = measurement_scope("gui_publish_upload");
                    renderer.render_rect(
                        &device,
                        &queue,
                        texture,
                        target,
                        rect,
                        pane.retained_spp,
                        0,
                    )
                }
            };
            if let Err(err) = drawn {
                tracing::warn!(%err, "the pane draw was refused; the pane keeps its image");
                pane.refused();
                return None;
            }
        }
        if let Some((.., state)) = pane.coverage.as_mut() {
            state.generation = Some(generation);
            if recolour_here {
                state.overlay = overlay.cloned();
            }
        }
        self.pending_installs.clear();
        let stamp = self.next_stamp();
        self.composite_pane.floor.reset(stamp);
        self.preview_inputs += 1;
        Some(InstallResult::Shown(generation))
    }

    /// Applies a landed patch read to the Composite: the rects' samples are
    /// merged with `edited`, retained and drawn, under an overlay with the
    /// read colours, and the pane then shows the job's state. Returns the
    /// edit generation it shows; `None`, with the pane untouched, when the
    /// pane no longer shows
    /// the coverage the job patches or there is no device. The stamp floor
    /// does not order patches: each patch is issued over its predecessor's
    /// state and lands after the next one was issued, so the base coverage
    /// alone decides whether it still applies.
    fn publish_patch(
        &mut self,
        job: &PaneJob,
        samples: &[u16],
        colors: &[[u8; 3]],
        weights: &[u8],
        edited: Option<&EditedView>,
    ) -> Option<u64> {
        let patch = job.patch.as_ref()?;
        let (device, queue) = self.device_queue()?;
        let (src, step_nz, _) = &patch.base;
        let step = step_nz.get();
        let (width, height) = (src.2.div_ceil(step), src.3.div_ceil(step));
        let texels: usize = patch
            .rects
            .iter()
            .map(|rect| rect.width.div_ceil(step) as usize * rect.height.div_ceil(step) as usize)
            .sum();
        let wants_colors = job.overlaid();
        let pane = &mut self.composite_pane;
        let spp = pane.retained_spp as usize;
        let intact = !pane.stale
            && !focusforge_gpu::errors::device_lost()
            && pane.coverage.as_ref() == Some(&patch.base)
            && pane
                .display_texture
                .as_ref()
                .is_some_and(|texture| (texture.width(), texture.height()) == (width, height))
            && pane.retained.len() == width as usize * height as usize * spp
            && samples.len() == texels * spp
            && colors.len() == if wants_colors { texels } else { 0 }
            && (weights.is_empty() || weights.len() == colors.len());
        let alpha = job.state.overlay.as_ref().map(|overlay| overlay.alpha);
        let (true, Some(renderer), Some(texture)) = (
            intact,
            self.display_renderer.as_mut(),
            pane.display_texture.as_ref(),
        ) else {
            return None;
        };
        let keeps_colors =
            wants_colors && pane.retained_colors.len() == width as usize * height as usize;
        if !keeps_colors {
            pane.retained_colors.clear();
        }
        // A patch with no rects reads no weights and leaves the retained ones.
        let keeps_weights = keeps_colors
            && weights.len() == colors.len()
            && pane.retained_weights.len() == width as usize * height as usize;
        if !keeps_weights {
            pane.retained_weights.clear();
        }
        let mut at = 0;
        for &rect in &patch.rects {
            let (rect_w, rect_h) = (rect.width.div_ceil(step), rect.height.div_ceil(step));
            let count = rect_w as usize * rect_h as usize;
            let (tx0, ty0) = ((rect.x - src.0) / step, (rect.y - src.1) / step);
            let merged = &mut self.sample_scratch;
            merged.clear();
            merged.extend_from_slice(&samples[at * spp..(at + count) * spp]);
            if let Some(view) = edited {
                let _lookup = measurement_scope("gui_publish_overlay_lookup");
                crate::canvas::overlay_edited(
                    merged,
                    rect,
                    *step_nz,
                    pane.retained_spp,
                    view.tiles,
                    self.clip.as_ref(),
                );
            }
            let target = Rect::new(tx0, ty0, rect_w, rect_h);
            blit_texels(&mut pane.retained, width, target, spp, merged);
            if keeps_colors {
                blit_texels(
                    &mut pane.retained_colors,
                    width,
                    target,
                    1,
                    &colors[at..at + count],
                );
            }
            if keeps_weights {
                blit_texels(
                    &mut pane.retained_weights,
                    width,
                    target,
                    1,
                    &weights[at..at + count],
                );
            }
            let _upload = measurement_scope("gui_publish_upload");
            let drawn = match alpha.filter(|_| wants_colors) {
                Some(alpha) => renderer.render_overlay_rect(
                    &device,
                    &queue,
                    texture,
                    target,
                    merged,
                    &colors[at..at + count],
                    weights.get(at..at + count).unwrap_or_default(),
                    alpha,
                ),
                None => {
                    renderer.render_rect(&device, &queue, texture, target, merged, spp as u32, 0)
                }
            };
            if let Err(err) = drawn {
                tracing::warn!(%err, "the pane draw was refused; the pane keeps its image");
                pane.refused();
                return None;
            }
            at += count;
        }
        pane.coverage = Some((*src, *step_nz, job.state.clone()));
        if self.patch_tail.as_ref() == Some(&job.state) {
            self.patch_tail = None;
        }
        self.preview_inputs += 1;
        job.state.generation
    }

    /// [`Self::publish_edited`] for a job that reports what it put on the
    /// Composite: the job's edit generation when it was an exact Composite
    /// job issued under one and the pane took it, `None` for every other job
    /// and for one the pane refused. A refused patch also forgets the patches
    /// in flight, so the next request reads the whole view.
    pub fn publish_for_generation(
        &mut self,
        job: &PaneJob,
        samples: &mut Vec<u16>,
        colors: &[[u8; 3]],
        weights: &[u8],
        edited: Option<&EditedView>,
    ) -> Option<u64> {
        if job
            .patch
            .as_ref()
            .is_some_and(|patch| patch.base.0 == job.draw.src)
        {
            let shown = self.publish_patch(job, samples, colors, weights, edited);
            if shown.is_none() {
                self.patch_tail = None;
            }
            return shown;
        }
        let exact_composite = job.pane == Pane::Composite && !job.backdrop;
        let taken = self
            .publish_edited(job, samples, colors, weights, edited)
            .is_some();
        job.state.generation.filter(|_| exact_composite && taken)
    }

    #[cfg(feature = "test-hooks")]
    /// The result and source samples behind a brush preview at `spec`: the
    /// pixels the panes last published, read on the calling thread with no new
    /// file read and no allocation. The exact panes answer when both retained
    /// grids cover [`brush_preview_bounds`] at the composite's step, else the
    /// two backdrops do, else `None`. Each half keeps its own source rect,
    /// step and samples per pixel; the image is the composite's.
    pub fn brush_preview_grids(&self, spec: &BrushPreviewSpec) -> Option<PreviewGrids<'_>> {
        Self::preview_grids(
            self.source_size(Pane::Composite)?,
            [
                &self.composite_pane,
                &self.frame_pane,
                &self.composite_backdrop,
                &self.frame_backdrop,
            ],
            spec,
        )
    }

    /// The brush-preview grids over the four panes: the composite and frame
    /// panes, then their backdrops.
    fn preview_grids<'a>(
        image_size: (u32, u32),
        [composite, frame, composite_backdrop, frame_backdrop]: [&'a PaneTexture; 4],
        spec: &BrushPreviewSpec,
    ) -> Option<PreviewGrids<'a>> {
        [
            (PreviewTier::Exact, composite, frame),
            (PreviewTier::Backdrop, composite_backdrop, frame_backdrop),
        ]
        .into_iter()
        .find_map(|(tier, result, source)| {
            let (result, source) = (result.retained_grid()?, source.retained_grid()?);
            let bounds = brush_preview_bounds(image_size, spec, result.step)?;
            let bounds = (bounds.x, bounds.y, bounds.width, bounds.height);
            let covers = |grid: &BrushPreviewGrid| {
                let rect = grid.rect;
                rect_contains((rect.x, rect.y, rect.width, rect.height), bounds)
            };
            (covers(&result) && covers(&source)).then_some(PreviewGrids {
                tier,
                image_size,
                result,
                source,
            })
        })
    }

    /// The brush-preview layer of `spec` over the panes' last published
    /// pixels, drawn on the calling thread into a texture reused while the
    /// texel size holds, with its place under `draw`. It submits and returns:
    /// no readback, no wait. `None`, the previous image untouched, when the
    /// panes lack the brush's pixels, the kernel has no layer or refuses the
    /// brush, or the device is missing or lost.
    ///
    /// The same `spec`, `draw` and retained samples return the last answer
    /// without a dispatch. While the frame backdrop has not published since
    /// the source changed, the composite still holds samples and `spec` and
    /// `draw` are unchanged, the last layer stays.
    pub fn brush_preview_layer(
        &mut self,
        spec: &BrushPreviewSpec,
        draw: &PaneDraw,
    ) -> Option<(slint::Image, (f32, f32, f32, f32))> {
        let last = self.brush_preview_last.as_ref();
        let same_brush = last.is_some_and(|m| m.spec == *spec && m.draw == *draw);
        let kept = last.and_then(|m| m.layer.clone());
        if same_brush && last.is_some_and(|m| m.inputs == self.preview_inputs) {
            return kept;
        }
        let backdrop_pending = self.frame_backdrop.retained_grid().is_none();
        let result_held = self.composite_pane.retained_grid().is_some()
            || self.composite_backdrop.retained_grid().is_some();
        let layer = match self.build_brush_preview_layer(spec, draw) {
            None if same_brush && backdrop_pending && result_held => kept,
            built => built,
        };
        self.brush_preview_last = Some(PreviewMemo {
            spec: *spec,
            draw: *draw,
            inputs: self.preview_inputs,
            layer: layer.clone(),
        });
        layer
    }

    fn build_brush_preview_layer(
        &mut self,
        spec: &BrushPreviewSpec,
        draw: &PaneDraw,
    ) -> Option<(slint::Image, (f32, f32, f32, f32))> {
        let _scope = measurement_scope("gui_brush_preview_layer");
        let (device, queue) = self.device_queue()?;
        let image_size = self.source_size(Pane::Composite)?;
        let Self {
            composite_pane,
            frame_pane,
            composite_backdrop,
            frame_backdrop,
            brush_preview,
            brush_preview_pane,
            ..
        } = self;
        let renderer = brush_preview.as_mut()?;
        let grids = Self::preview_grids(
            image_size,
            [
                composite_pane,
                frame_pane,
                composite_backdrop,
                frame_backdrop,
            ],
            spec,
        )?;
        let max_binding = device.limits().max_storage_buffer_binding_size;
        let planned = match plan_brush_preview(
            grids.image_size,
            &grids.result,
            &grids.source,
            spec,
            BRUSH_PREVIEW_STRENGTH_Q16,
            max_binding,
        ) {
            Ok(planned) => planned?,
            Err(refusal) => {
                tracing::debug!(%refusal, "no brush preview layer");
                return None;
            }
        };
        let layout = planned.layout;
        let texture = brush_preview_pane.ensure_texture(&device, layout.width, layout.height)?;
        if let Err(err) = renderer.render(
            &device,
            &queue,
            texture,
            &planned,
            &grids.result,
            &grids.source,
        ) {
            tracing::warn!(%err, "the brush preview was refused; no preview layer");
            brush_preview_pane.refused();
            return None;
        }

        let (rect, step) = (grids.result.rect, grids.result.step.get());
        let (x, y) = (rect.x + layout.column * step, rect.y + layout.row * step);
        let clipped = |from: u32, cells: u32, end: u32| (cells * step).min(end - from);
        let pixels = (
            x,
            y,
            clipped(x, layout.width, rect.x + rect.width),
            clipped(y, layout.height, rect.y + rect.height),
        );
        Some((brush_preview_pane.image(), draw.place(pixels)))
    }

    /// The image `pane` currently holds and where it lands under `draw`:
    /// the texture drawn at its own last `src`, scaled and offset to the new
    /// view. `None` while the pane holds nothing.
    pub fn placement(
        &self,
        pane: Pane,
        draw: &PaneDraw,
    ) -> Option<(slint::Image, (f32, f32, f32, f32))> {
        if !visible_draw_fits(self.source_size(pane)?, draw) {
            return None;
        }
        Self::placed(self.pane_ref(pane), draw)
    }

    /// [`Self::placement`] for `pane`'s backdrop: the whole-image texture at
    /// the rect `draw`'s view gives the whole image.
    pub fn backdrop_placement(
        &self,
        pane: Pane,
        draw: &PaneDraw,
    ) -> Option<(slint::Image, (f32, f32, f32, f32))> {
        let backdrop = match pane {
            Pane::Frame => &self.frame_backdrop,
            Pane::Composite => &self.composite_backdrop,
        };
        Self::placed(backdrop, draw)
    }

    fn placed(
        texture: &PaneTexture,
        draw: &PaneDraw,
    ) -> Option<(slint::Image, (f32, f32, f32, f32))> {
        let (src, ..) = texture.coverage.as_ref()?;
        texture.image.as_ref()?;
        Some((texture.image(), draw.place(*src)))
    }

    /// Reads a job's samples into the shared scratch and publishes them.
    #[cfg(feature = "test-hooks")]
    fn read_and_publish(
        &mut self,
        job: PaneJob,
        edited: Option<&EditedView>,
    ) -> Option<slint::Image> {
        let mut scratch = std::mem::take(&mut self.sample_scratch);
        let mut indices = Vec::new();
        let image = job
            .read_into(&mut scratch, &|| true)
            .and_then(|()| job.read_sealed_indices(&mut indices, &|| true))
            .ok()
            .and_then(|()| {
                let (colors, weights) = job.overlay_colors(&indices);
                self.publish_edited(&job, &mut scratch, &colors, &weights, edited)
            });
        self.sample_scratch = scratch;
        image
    }

    #[cfg(feature = "test-hooks")]
    /// Re-reads and re-uploads `draw.src` for the composite pane, returning
    /// its `slint::Image`. A no-op when that pane already covers
    /// `draw.src`/`draw.step` under the same edit generation and overlay,
    /// whatever `dst`/`pixelated` now are. `edited`, present, overlays the
    /// composite with the resident tiles' pixel wherever one is
    /// held; `overlay`, present on a three-sample composite, blends the
    /// rainbow overlay in place of the plain render. `None` with no planes
    /// open, an out-of-bounds `draw.src`, or a failed read (coverage stays
    /// untouched on that path).
    pub fn redraw_planes(
        &mut self,
        draw: &PaneDraw,
        edited: Option<EditedView>,
        overlay: Option<&OverlayDraw>,
    ) -> Option<slint::Image> {
        let _scope = measurement_scope("gui_plane_redraw");
        if !visible_draw_fits(self.source_size(Pane::Composite)?, draw) {
            return None;
        }
        let generation = edited.as_ref().map(|view| view.tiles.generation());
        match self.request_planes(draw, generation, overlay) {
            Some(job) => self.read_and_publish(job, edited.as_ref()),
            None => self.covered_image(Pane::Composite, draw),
        }
    }

    #[cfg(feature = "test-hooks")]
    /// Re-reads and re-uploads `draw.src` for the frame pane, decimated as in
    /// [`Self::redraw_planes`], returning the
    /// `slint::Image` to bind to `FFPane::source`. `None` with no frame
    /// open, when `draw.src` falls outside it, or the read fails; the frame
    /// pane's coverage stays untouched on that path so a later, valid rect
    /// still renders. A no-op when the frame pane already covers
    /// `draw.src`/`draw.step`. The same display path [`Self::redraw_planes`]
    /// uses, at an index scale of 0 -- a source frame carries no Z-Map
    /// indices.
    pub fn redraw_frame(&mut self, draw: &PaneDraw) -> Option<slint::Image> {
        let _scope = measurement_scope("gui_frame_redraw");
        if !visible_draw_fits(self.source_size(Pane::Frame)?, draw) {
            return None;
        }
        match self.request_frame(draw) {
            Some(job) => self.read_and_publish(job, None),
            None => self.covered_image(Pane::Frame, draw),
        }
    }

    /// The pane's image when it already covers `draw`, `None` otherwise.
    #[cfg(feature = "test-hooks")]
    fn covered_image(&self, pane: Pane, draw: &PaneDraw) -> Option<slint::Image> {
        let texture = self.pane_ref(pane);
        texture
            .coverage
            .as_ref()
            .is_some_and(|(src, step, _)| {
                !texture.stale && rect_contains(*src, draw.src) && *step == draw.step
            })
            .then(|| texture.image())
    }
}
