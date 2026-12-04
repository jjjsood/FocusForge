// SPDX-License-Identifier: GPL-3.0-or-later

//! The Slint side of the seam, and the only file in this crate that names
//! `winit`. Owns the `AppController`, installs its observer sink, wires
//! every `AppWindow` callback as a one-line forward, and performs each
//! `ShellEvent` against the window.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use slint::ComponentHandle;
use slint::Model as _;
use slint::winit_030::{CustomApplicationHandler, EventResult, WinitWindowAccessor, winit};
use winit::event_loop::ActiveEventLoop;
use winit::window::WindowId;

use crate::analytics::{AnalyticsView, RowValue};
use crate::appearance_settings::SourcePresentation;
use crate::brush::BrushPreviewSpec;
use crate::canvas::{
    CanvasFeed, EditedView, OverlayDraw, Pane, PaneJob, PaneSource, Preparer, RepaintGate,
    truncate_pane_label, truncate_tail,
};
use crate::comparison::{self, ComparisonWindow};
use crate::controller::{
    AppController, ChromeKey, DockTab, FramePane, GroupingQuestion, GuardSecondary, JobView,
    LabelMark, LocateTarget, OpenAs, OpenOutcome, RefusalAction, SaveAsk, SettingsSection,
    ShellEvent, ShellMode, StoragePath, WindowChromeIntent, WindowTarget,
};
use crate::diagnostics::{
    DiagnosticsStatus, DiagnosticsView, InputBatch, InputSurface, finish_input_batches,
    input_trace_incomplete, record_coalesced_input, record_destroyed_window, record_input,
    record_shared_input, take_published_input,
};
use crate::diagnostics::{
    EditSpanFields, TimingCounter, measurement_scope, measurement_scope_with_edit,
    measurement_scope_with_fields, record_timing,
};
use crate::gpu_canvas::{CanvasRenderer, InstallResult};
use crate::images::ROW_HEIGHT;
use crate::input_map::{Button, Modifiers, PointerKind};
use crate::job;
use crate::live_stack::{self, CardRow, RangeField, SearchField};
use crate::notifications::Kind;
use crate::overlay::{Thumbnail, grouping_body};
use crate::picker::{self, DialogAnswer, DialogRequest};
use crate::rig::{Column, Control, RigEditor};
use crate::settings_panel::{HeadingState, PanelModel, RowKind};
use crate::viewport::{PaneDraw, PaneRect};
use focusforge_ui::{
    AboutState, AnalyticsRowView, AppWindow, CalculatorFieldView,
    CheckpointEntryView as GeneratedCheckpointEntry, CheckpointStickyView, ExportRowView,
    FFManifestRow, FlyoutRow as GeneratedFlyoutRow, FunctionChipView, GapTag,
    ImageRowView as GeneratedImageRow, JogBarView, LiveFindRange, LiveInfo, LiveRangeField,
    LiveRunCard, LiveSettings, LiveTimingRow, LiveTurntable, LiveTurntableField,
    NotificationRowView, OverlapSegmentView, PerformanceCap, PerformanceState,
    ProjectCardView as GeneratedProjectCard, ProjectTabView, RecentRowView as GeneratedRecentRow,
    RigColumnView, RigEditorView, RigFieldView, RigProfileRow, RigSettingRowView, RigTestView,
    RigView, RunSummaryGap, RunSummaryLine, RunSummaryRow, SearchGroupView, SearchRowView,
    SectionHeadView, SettingsRow as GeneratedSettingsRow, StoragePathState, StorageState,
    SummaryCell, TestStepView, Theme, UpdateControlsState,
};

/// `slint::platform::PointerEventButton` -> `input_map::Button` -- the only
/// place in the crate that names the Slint type.
fn button(b: slint::platform::PointerEventButton) -> Button {
    match b {
        slint::platform::PointerEventButton::Left => Button::Left,
        slint::platform::PointerEventButton::Middle => Button::Middle,
        slint::platform::PointerEventButton::Right => Button::Right,
        _ => Button::Other,
    }
}

fn modifiers(controller: &AppController, ctrl: bool, shift: bool, alt: bool) -> Modifiers {
    Modifiers {
        ctrl,
        shift,
        alt,
        space: controller.space_held(),
    }
}

/// The stop key as both of its routes press it: the window's key capture and
/// the winit event hook.
fn stop_from_key(
    controller: &mut AppController,
    text: &str,
    ctrl: bool,
    shift: bool,
    alt: bool,
    repeat: bool,
) -> bool {
    let mods = modifiers(controller, ctrl, shift, alt);
    let stopped = controller.stop_key(text, mods, repeat);
    if stopped {
        record_gallery_input();
    }
    stopped
}

/// `install`'s return: the controller handle so `src/main.rs` can read the
/// same state the window shows, and the GPU-owned renderer cell -- an
/// `Rc<RefCell<..>>`, not held by the `Send + Sync` sink,
/// because it holds an `Rc` and the GPU state `perform` (the sink's own
/// path) cannot touch.
pub struct Installed {
    pub controller: Arc<Mutex<AppController>>,
    /// The live run's own poll timer, recreated by every `Fuse stack`/`Retry`
    /// press (`start_job_timer`) and dropped -- which deactivates it --
    /// the moment a new one replaces it.
    pub job_timer: Rc<RefCell<Option<slint::Timer>>>,
    /// The failure toast's auto-dismiss timer, recreated every time the
    /// toast opens and dropped -- deactivating it -- the moment a new
    /// failure replaces it.
    pub toast_timer: Rc<RefCell<Option<slint::Timer>>>,
    /// Advances a captured frame drag's autoscroll every 30 ms; stopped while
    /// no drag is captured.
    pub preview_timer: Rc<slint::Timer>,
}

/// The single open renderer, and which tab's planes it holds -- `None`
/// before anything has loaded. Built once in `src/main.rs`, before any
/// window exists, and shared with the drop route as well as `install`'s own
/// callbacks, so every path that can load a project shares the one cell.
/// The renderer outlives a plane clear: an unfused tab still has one, for
/// its selected frame alone.
#[derive(Default)]
pub struct Canvas {
    renderer: Option<CanvasRenderer>,
    /// Reads the panes' samples off the event loop; set by [`install`].
    preparer: Option<Preparer>,
    tab: Option<usize>,
    /// The left `FFPane`'s refusal lines, kept until a different frame opens
    /// or the same one succeeds; empty while the frame shows.
    frame_refusal: Vec<String>,
    /// The frame that last failed to open; not retried until the selection
    /// moves off it.
    failed_frame: Option<PathBuf>,
    /// The reduced picture standing in the left pane while its full picture
    /// loads; never part of the renderer, so no sample is read from it.
    preview: Option<ShownPreview>,
}

/// A result's preview as the left pane shows it.
struct ShownPreview {
    pixels: Arc<crate::source_previews::PreviewPixels>,
    image: slint::Image,
    /// The result's full width and height the preview is stretched over.
    extent: (u32, u32),
    /// The checkpoint path opened after the preview; any other path, or a
    /// failed open, retires the preview.
    followed_by: Option<PathBuf>,
}

impl Canvas {
    /// [`CanvasRenderer::brush_preview_layer`] on this canvas's renderer;
    /// `None` without one.
    fn brush_preview_layer(
        &mut self,
        spec: &BrushPreviewSpec,
        draw: &PaneDraw,
    ) -> Option<(slint::Image, (f32, f32, f32, f32))> {
        self.renderer.as_mut()?.brush_preview_layer(spec, draw)
    }

    /// The renderer, once a device is attached or a project's planes are
    /// loaded.
    pub fn renderer(&self) -> Option<&CanvasRenderer> {
        self.renderer.as_ref()
    }

    /// Whether no exact pane read is queued, running or waiting to be taken;
    /// `true` without a preparer.
    pub fn exact_idle(&self) -> bool {
        self.preparer.as_ref().is_none_or(Preparer::exact_idle)
    }

    /// Which tab's planes the renderer currently holds.
    pub fn tab(&self) -> Option<usize> {
        self.tab
    }

    /// Why the last [`Self::set_frame`] could not open its frame, one entry
    /// per line; empty when it opened.
    pub fn frame_refusal(&self) -> &[String] {
        &self.frame_refusal
    }

    /// Drops the planes and forgets the owning tab; the frame half is left
    /// alone.
    fn clear(&mut self) {
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.clear_planes();
        }
        self.tab = None;
    }

    /// The open renderer, creating one first when this tab has never had
    /// anything to draw. Its source readers remain available before Slint
    /// finishes creating the surface-compatible device.
    fn renderer_mut(&mut self) -> &mut CanvasRenderer {
        if self.renderer.is_none() {
            self.renderer = Some(CanvasRenderer::new());
        }
        self.renderer.as_mut().expect("renderer was inserted above")
    }

    /// Attaches Slint's device and queue after rendering setup.
    pub fn attach_device(
        &mut self,
        device: slint::wgpu_30::wgpu::Device,
        queue: slint::wgpu_30::wgpu::Queue,
    ) {
        self.renderer_mut().attach_device(device, queue);
    }

    /// Releases only canvas resources owned by Slint's device.
    pub fn detach_device(&mut self) {
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.detach_device();
        }
    }

    /// Opens `composite`, and `zmap` when present, as `tab`'s own planes,
    /// logging failures rather than panicking: a plane the pipeline just
    /// wrote failing to reopen is an environment problem, not a bug worth
    /// crashing the window over. `tab` is recorded even when the open
    /// fails, so an unreadable plane file is not retried on every gesture.
    /// Reuses the renderer's own frame half, which may hold the tab's frame.
    fn load(
        &mut self,
        tab: usize,
        composite: &Path,
        zmap: Option<&Path>,
        clip_source: Option<(&Path, &[u32])>,
    ) {
        self.tab = Some(tab);
        let renderer = self.renderer_mut();
        match renderer.set_planes(composite, zmap) {
            Ok(()) => renderer.set_clip_source(clip_source),
            Err(err) => tracing::error!("failed to open the project's planes: {err}"),
        }
    }

    /// Opens the live preview's planes, which belong to no project tab.
    fn load_live(&mut self, composite: &Path, zmap: &Path) {
        self.tab = None;
        if let Err(err) = self.renderer_mut().set_live_planes(composite, zmap) {
            tracing::error!("failed to open the live preview's planes: {err}");
        }
    }

    /// Opens `path` as the left pane's source, creating the renderer first
    /// when this tab has never had planes to draw. A no-op when `path` and
    /// `view` are both already open, or `path` is the frame that last
    /// failed -- so a new fuse over the same selected path still reloads
    /// through its own, changed view. `None` drops whatever frame was open.
    /// A failed open names the frame as missing or changed
    /// ([`job::frame_refusal_lines`]).
    pub fn set_frame(&mut self, path: Option<&Path>, view: Option<crate::canvas::FrameView>) {
        if path.is_some() && self.failed_frame.as_deref() == path {
            return;
        }
        let renderer = self.renderer_mut();
        let Some(path) = path else {
            renderer.clear_frame();
            self.frame_refusal.clear();
            self.failed_frame = None;
            return;
        };
        if renderer.frame_path() == Some(path) && renderer.frame_view() == view {
            return;
        }
        match renderer.set_frame(path, view, job::host_budget()) {
            Ok(()) => {
                self.frame_refusal.clear();
                self.failed_frame = None;
            }
            Err(err) => {
                eprintln!("failed to open the frame: {err}");
                self.frame_refusal = job::frame_refusal_lines(path);
                self.failed_frame = Some(path.to_path_buf());
            }
        }
    }

    /// Records the frame list a JPEG or RAW frame of the next
    /// [`Self::set_frame`] is read through; empty for a frame that is neither.
    pub fn set_frame_stack(&mut self, paths: &[PathBuf]) {
        self.renderer_mut().set_frame_stack(paths);
    }

    /// Records the tab's whole-stack reader the next [`Self::set_frame`] of a
    /// listed RAW frame reads through; `None` without an editor session.
    pub fn set_frame_shared(&mut self, shared: Option<crate::canvas::SharedFrames>) {
        self.renderer_mut().set_frame_shared(shared);
    }

    /// Starts the worker that reads the panes' samples; `wake` runs on it each
    /// time a result is ready.
    pub fn attach_preparer(&mut self, wake: impl Fn() + Send + Sync + 'static) {
        self.preparer = Some(Preparer::new(wake));
    }

    /// Sets the develop precision of the next [`Self::set_frame`]'s RAW
    /// frame; a change drops the open frame, so the same-path shortcut of
    /// [`Self::set_frame`] cannot keep a handle of the other width.
    pub fn set_frame_precision(&mut self, precision: job::RawPrecision) {
        self.renderer_mut().set_frame_precision(precision);
    }

    /// Shows what the controller says the left pane holds: a frame or the
    /// checkpoint's render, the refusal lines of an unrenderable checkpoint,
    /// a result's preview while its render loads, or nothing while it renders
    /// without one. A checkpoint render that fails to open is refused as the
    /// checkpoint `label` names.
    pub fn show_frame_pane(&mut self, pane: Option<FramePane>, label: &str) {
        match pane {
            Some(FramePane::Preview { pixels, extent }) => {
                self.set_frame(None, None);
                self.show_preview(pixels, extent);
            }
            Some(FramePane::Checkpoint(path)) => {
                if let Some(preview) = self.preview.as_mut() {
                    match &preview.followed_by {
                        None => preview.followed_by = Some(path.clone()),
                        Some(first) if *first == path => {}
                        Some(_) => self.preview = None,
                    }
                }
                self.set_frame(Some(&path), None);
                if self.failed_frame.as_deref() == Some(path.as_path()) {
                    self.frame_refusal = job::checkpoint_refusal_lines(label);
                    self.preview = None;
                }
            }
            other => {
                self.preview = None;
                match other {
                    Some(FramePane::Frame(path, view)) => self.set_frame(Some(&path), view),
                    Some(FramePane::Refused(lines)) => self.refuse_frame(lines),
                    _ => self.set_frame(None, None),
                }
            }
        }
    }

    /// Keeps `pixels` as the left pane's stand-in picture over `extent`; the
    /// same pixels shown again change nothing.
    fn show_preview(
        &mut self,
        pixels: Arc<crate::source_previews::PreviewPixels>,
        extent: (u32, u32),
    ) {
        if let Some(shown) = self.preview.as_mut()
            && Arc::ptr_eq(&shown.pixels, &pixels)
        {
            shown.extent = extent;
            return;
        }
        let _publish =
            measurement_scope_with_edit("gui_frame_pane_publish", EditSpanFields::default());
        let _preview = measurement_scope("gui_publish_preview");
        let _upload = measurement_scope("gui_publish_upload");
        let image = source_preview_image(Some(&pixels));
        self.preview = Some(ShownPreview {
            pixels,
            image,
            extent,
            followed_by: None,
        });
    }

    /// The left pane's backdrop: the renderer's own once it holds one, else
    /// the preview stretched over its result's full extent under `draw`.
    pub fn frame_backdrop_placement(
        &self,
        draw: &PaneDraw,
    ) -> Option<(slint::Image, (f32, f32, f32, f32))> {
        self.renderer
            .as_ref()
            .and_then(|renderer| renderer.backdrop_placement(Pane::Frame, draw))
            .or_else(|| {
                let shown = self.preview.as_ref()?;
                Some((
                    shown.image.clone(),
                    draw.place((0, 0, shown.extent.0, shown.extent.1)),
                ))
            })
    }

    /// Drops whatever frame was open and shows `lines` in its place.
    pub fn refuse_frame(&mut self, lines: Vec<String>) {
        self.set_frame(None, None);
        self.frame_refusal = lines;
    }

    /// Hands the worker one request for every pane whose texture does not
    /// yet show its draw; a request still pending is replaced by it. Each
    /// pane's backdrop read is queued behind it, once per content change;
    /// `None` for a backdrop draw skips that pane's.
    pub fn request_reads(
        &mut self,
        frame: Option<&PaneDraw>,
        plane: Option<&PaneDraw>,
        backdrops: (Option<&PaneDraw>, Option<&PaneDraw>),
        generation: Option<u64>,
        overlay: Option<&OverlayDraw>,
    ) {
        let (Some(renderer), Some(preparer)) = (self.renderer.as_mut(), self.preparer.as_ref())
        else {
            return;
        };
        if preparer.patches_idle() {
            renderer.drop_queued_patches();
        }
        let frame_job = frame.and_then(|draw| renderer.request_frame(draw));
        let frame_rests = frame.is_some() && frame_job.is_none();
        let (strips, jobs): (Vec<PaneJob>, Vec<PaneJob>) = frame_job
            .into_iter()
            .chain(plane.and_then(|draw| renderer.request_planes(draw, generation, overlay)))
            .partition(|job| job.patch.is_some());
        for strip in strips {
            preparer.submit_patch(strip);
        }
        if !jobs.is_empty() {
            preparer.submit(jobs);
        }
        let (frame_backdrop, plane_backdrop) = backdrops;
        let backdrop_jobs: Vec<PaneJob> = frame_backdrop
            .and_then(|draw| renderer.request_frame_backdrop(draw))
            .into_iter()
            .chain(
                plane_backdrop
                    .and_then(|draw| renderer.request_plane_backdrop(draw, generation, overlay)),
            )
            .collect();
        if !backdrop_jobs.is_empty() {
            preparer.submit_backdrop(backdrop_jobs);
        }
        if let Some(draw) = frame.filter(|_| frame_rests && preparer.exact_idle()) {
            renderer.warm_frame_neighbours();
            renderer.advise_frame_neighbours(draw);
        }
    }

    /// Patches the regions installed into `controller`'s tiles since the last
    /// call into the Composite in place, and returns the edit generation it
    /// now shows; `None` when the pane cannot take them in place and a
    /// whole-view read must follow ([`CanvasRenderer::publish_installed`]).
    fn publish_installs(
        &mut self,
        controller: &mut AppController,
        overlay: Option<&OverlayDraw>,
    ) -> Option<u64> {
        let regions = controller.take_rendered_regions();
        let view = controller.edited_view()?;
        let installed = self.renderer.as_mut()?.publish_installed(
            &regions,
            view.tiles.generation(),
            overlay,
            &view,
        )?;
        match installed {
            InstallResult::Shown(generation) => Some(generation),
            InstallResult::Patch(job) => {
                if let Some(preparer) = &self.preparer {
                    preparer.submit_patch(*job);
                }
                None
            }
        }
    }

    /// Renders whatever the worker completed into the panes' textures, the
    /// live `edited` session applied over the sealed reads. A frame whose
    /// read failed is dropped and refused as a frame that cannot open is
    /// ([`job::frame_refusal_lines`]). `None` when nothing had completed;
    /// otherwise the newest edit generation an exact Composite read of this
    /// batch put on the Composite, if any.
    pub fn publish_prepared(&mut self, edited: Option<&EditedView>) -> Option<Option<u64>> {
        let failed = self
            .preparer
            .as_ref()
            .map(Preparer::take_failed_frame_reads)
            .unwrap_or_default();
        let mut refused = false;
        if let Some(renderer) = self.renderer.as_mut() {
            for stamp in failed {
                if let Some(path) = renderer.frame_read_failed(stamp) {
                    self.preview = None;
                    self.frame_refusal = job::frame_refusal_lines(&path);
                    self.failed_frame = Some(path);
                    refused = true;
                }
            }
        }
        let Some(mut done) = self.preparer.as_ref().and_then(Preparer::take) else {
            return refused.then_some(None);
        };
        let mut composite = None;
        if let Some(renderer) = self.renderer.as_mut() {
            for prepared in &mut done {
                let kind = match (prepared.job.pane, prepared.job.backdrop) {
                    (_, true) => "gui_canvas_backdrop_publish",
                    (crate::canvas::Pane::Frame, false) => "gui_frame_pane_publish",
                    (crate::canvas::Pane::Composite, false) => "gui_canvas_publish",
                };
                let _scope = measurement_scope_with_edit(
                    kind,
                    EditSpanFields {
                        generation: prepared.job.state.generation.unwrap_or(0),
                        ..EditSpanFields::default()
                    },
                );
                let shown = renderer.publish_for_generation(
                    &prepared.job,
                    &mut prepared.samples,
                    &prepared.colors,
                    edited,
                );
                if prepared.job.pane == crate::canvas::Pane::Frame
                    && renderer.frame_path().is_some()
                {
                    self.preview = None;
                }
                composite = composite.max(shown);
            }
        }
        if let Some(preparer) = self.preparer.as_ref() {
            preparer.recycle(done);
        }
        Some(composite)
    }
}

type CompletionHandler = Rc<dyn Fn(ShellEvent)>;

thread_local! {
    /// What the worker's wake runs on the event loop: publish, then show.
    static PREPARED_HANDLER: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    /// What a save worker's wake runs on the event loop: settle the save,
    /// then show its outcome.
    static SAVE_HANDLER: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    /// What a region-render worker's wake runs on the event loop: install the
    /// rendered regions, then repaint.
    static REGION_RENDER_HANDLER: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    /// What the rig poll runs once the live preview changed: repaint.
    static LIVE_PREVIEW_HANDLER: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    /// What a checkpoint-render, edit-session or origin-readers worker's wake
    /// runs on the event loop: settle that completion, then repaint.
    static COMPLETION_HANDLER: RefCell<Option<CompletionHandler>> = const { RefCell::new(None) };
    /// The one optional detached pane. The source textures stay in `Canvas`;
    /// this window only binds the matching image on the shared device.
    static COMPARISON_WINDOW: RefCell<Option<Rc<ComparisonWindow>>> = const { RefCell::new(None) };
}

/// Shows the loading indicator while a load or a save is running, or a
/// settled open still waits on its first frame or visible previews, worded
/// for a save whenever one is.
pub fn push_busy(app: &AppWindow, controller: &AppController) {
    let saving = controller.save_in_flight();
    app.set_load_caption(if saving { "Saving…" } else { "Loading…" }.into());
    app.set_load_active(controller.load_in_flight() || saving || controller.opening_pending());
}

/// Fills the Input map tab: its grouped rows, its provenance line and the
/// lines naming a refused `[input]` table.
pub fn push_input_map_view(app: &AppWindow, controller: &AppController) {
    let groups: Vec<crate::InputGroup> = controller
        .input_groups()
        .into_iter()
        .map(|g| {
            let rows: Vec<crate::InputRow> = g
                .rows
                .into_iter()
                .map(|r| crate::InputRow {
                    input: r.input.into(),
                    stacking: r.stacking.into(),
                    editor: r.editor.into(),
                })
                .collect();
            crate::InputGroup {
                heading: g.heading.into(),
                rows: Rc::new(slint::VecModel::from(rows)).into(),
            }
        })
        .collect();
    app.set_input_groups(Rc::new(slint::VecModel::from(groups)).into());
    let (source, problems) = controller.input_source();
    app.set_input_source(source.into());
    let problems: Vec<slint::SharedString> = problems.into_iter().map(Into::into).collect();
    app.set_input_problems(Rc::new(slint::VecModel::from(problems)).into());
}

/// Records that the Composite shows edit `generation` and tells the controller.
fn mark_composite_shown(controller: &mut AppController, generation: u64) {
    drop(measurement_scope_with_edit(
        "gui_composite_shown",
        EditSpanFields {
            generation,
            ..EditSpanFields::default()
        },
    ));
    controller.composite_published(generation);
}

/// Publishes the worker's completed reads and shows every pane where the
/// controller's current view puts it.
pub fn publish_completed(
    app: &AppWindow,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
) {
    let (frame_draw, plane_draw) = {
        let mut controller = controller.lock().unwrap();
        let mut canvas = canvas.borrow_mut();
        let Some(composite) = canvas.publish_prepared(controller.edited_view().as_ref()) else {
            return;
        };
        let overlay = controller.overlay_draw();
        let installed = canvas.publish_installs(&mut controller, overlay.as_ref());
        if let Some(generation) = installed.or(composite) {
            mark_composite_shown(&mut controller, generation);
        }
        controller.set_exact_read_pending(!canvas.exact_idle());
        push_busy(app, &controller);
        (controller.frame_draw(), controller.plane_draw())
    };
    if let Some(lines) = changed_lines(
        app.get_frame_message_lines(),
        canvas.borrow().frame_refusal(),
    ) {
        app.set_frame_message_lines(lines);
    }
    show_panes(app, &canvas.borrow(), frame_draw, plane_draw);
    push_stage_view_after_draw(app, controller, &canvas.borrow(), plane_draw);
    show_comparison_pane(app, controller, &canvas.borrow(), frame_draw, plane_draw);
    push_brush_preview(app, controller, canvas);
    request_redraw_all(app);
}

/// Redraws the main window and the detached comparison window, both bound to
/// textures that were rendered into in place; Slint sees no property change.
fn request_redraw_all(app: &AppWindow) {
    app.window().request_redraw();
    COMPARISON_WINDOW.with(|slot| {
        if let Some(window) = slot.borrow().as_ref() {
            window.window().request_redraw();
        }
    });
}

/// Sets each pane's source and placement from the texture it already holds,
/// scaled and offset to `frame_draw`/`plane_draw`; a pane holding nothing is
/// cleared rather than left showing the previous tab.
fn show_panes(
    app: &AppWindow,
    canvas: &Canvas,
    frame_draw: Option<PaneDraw>,
    plane_draw: Option<PaneDraw>,
) {
    let renderer = canvas.renderer.as_ref();
    let frame = frame_draw.and_then(|draw| {
        let placed = renderer?.placement(Pane::Frame, &draw)?;
        Some((draw, placed))
    });
    match frame {
        Some((draw, (image, dst))) => {
            set_image_if_changed(&app.get_frame_source(), image, |image| {
                app.set_frame_source(image)
            });
            app.set_frame_image_x(dst.0);
            app.set_frame_image_y(dst.1);
            app.set_frame_image_w(dst.2);
            app.set_frame_image_h(dst.3);
            app.set_frame_crop_x(draw.crop.0);
            app.set_frame_crop_y(draw.crop.1);
            app.set_frame_crop_w(draw.crop.2);
            app.set_frame_crop_h(draw.crop.3);
            app.set_pixelated(draw.pixelated);
        }
        None => {
            set_image_if_changed(&app.get_frame_source(), slint::Image::default(), |image| {
                app.set_frame_source(image)
            });
            app.set_frame_image_x(0.0);
            app.set_frame_image_y(0.0);
            app.set_frame_image_w(0.0);
            app.set_frame_image_h(0.0);
            app.set_frame_crop_x(0.0);
            app.set_frame_crop_y(0.0);
            app.set_frame_crop_w(0.0);
            app.set_frame_crop_h(0.0);
        }
    }

    // The backdrop shows wherever it exists, whether or not the exact
    // texture does; only a pane with neither is cleared.
    let (backdrop, rect) = frame_draw
        .and_then(|draw| canvas.frame_backdrop_placement(&draw))
        .unwrap_or_default();
    set_image_if_changed(&app.get_frame_backdrop(), backdrop, |image| {
        app.set_frame_backdrop(image)
    });
    app.set_frame_backdrop_x(rect.0);
    app.set_frame_backdrop_y(rect.1);
    app.set_frame_backdrop_w(rect.2);
    app.set_frame_backdrop_h(rect.3);
    let (backdrop, rect) = plane_draw
        .and_then(|draw| renderer?.backdrop_placement(Pane::Composite, &draw))
        .unwrap_or_default();
    set_image_if_changed(&app.get_backdrop(), backdrop, |image| {
        app.set_backdrop(image)
    });
    app.set_backdrop_x(rect.0);
    app.set_backdrop_y(rect.1);
    app.set_backdrop_w(rect.2);
    app.set_backdrop_h(rect.3);

    let planes = plane_draw.and_then(|draw| {
        let placed = renderer?.placement(Pane::Composite, &draw)?;
        Some((draw, placed))
    });
    match planes {
        Some((draw, (image, dst))) => {
            set_image_if_changed(&app.get_composite_source(), image, |image| {
                app.set_composite_source(image)
            });
            app.set_image_x(dst.0);
            app.set_image_y(dst.1);
            app.set_image_w(dst.2);
            app.set_image_h(dst.3);
            app.set_crop_x(draw.crop.0);
            app.set_crop_y(draw.crop.1);
            app.set_crop_w(draw.crop.2);
            app.set_crop_h(draw.crop.3);
            app.set_pixelated(draw.pixelated);
        }
        None => {
            set_image_if_changed(
                &app.get_composite_source(),
                slint::Image::default(),
                |image| app.set_composite_source(image),
            );
            app.set_image_x(0.0);
            app.set_image_y(0.0);
            app.set_image_w(0.0);
            app.set_image_h(0.0);
            app.set_crop_x(0.0);
            app.set_crop_y(0.0);
            app.set_crop_w(0.0);
            app.set_crop_h(0.0);
        }
    }
}

/// The editor cursor stays visible while either image pane is hovered.
fn cursor_hovered(app: &AppWindow) -> bool {
    app.get_canvas_pane_hovered()
        || COMPARISON_WINDOW.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_some_and(|window| window.get_pane_hovered())
        })
}

fn show_comparison_pane(
    app: &AppWindow,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Canvas,
    frame_draw: Option<PaneDraw>,
    plane_draw: Option<PaneDraw>,
) {
    let cursor_hovered = cursor_hovered(app);
    let (detached, frame_label, label_mark, project_loaded, live, editor_mode, messages, cursor) = {
        let controller = controller.lock().unwrap();
        let label_mark = controller.frame_pane_label_mark();
        let detached = controller.detached_pane();
        // A Live stack pane with a picture is drawn like a project's pane.
        let live_ready = controller.live_stack_selected()
            && match detached {
                Some(PaneSource::Frame) => {
                    controller.live_frame().is_some() && frame_draw.is_some()
                }
                Some(PaneSource::Composite) => controller.live_planes().is_some(),
                None => false,
            };
        (
            detached,
            pane_label_text(&controller.frame_pane_label(), label_mark),
            label_mark,
            controller.active_project().is_some() || live_ready,
            controller.live_stack_selected() && !live_ready,
            controller.mode() == ShellMode::Editor,
            controller.composite_message_lines(),
            controller.brush_cursor_view(),
        )
    };
    let (live_selected, composite_ready, preview_stopped, preview_aligned) = {
        let controller = controller.lock().unwrap();
        (
            controller.live_stack_selected(),
            controller.live_planes().is_some(),
            controller.live_preview_stopped(),
            controller.live_preview_aligned(),
        )
    };
    let Some(detached) = detached else {
        return;
    };
    COMPARISON_WINDOW.with(|slot| {
        let Some(window) = slot.borrow().as_ref().cloned() else {
            return;
        };
        window.set_project_loaded(project_loaded);
        window.set_live_pane(if live { pane_name(detached) } else { "" }.into());
        window.set_editor_mode(editor_mode);
        window.set_live_caption_visible(
            live_selected
                && detached == PaneSource::Composite
                && (composite_ready || preview_stopped),
        );
        window.set_live_composite_ready(composite_ready);
        window.set_live_preview_stopped(preview_stopped);
        window.set_live_preview_aligned(preview_aligned);
        window.set_live_image_bottom(plane_draw.map_or(0.0, |draw| draw.crop.1 + draw.crop.3));
        if let Some(cursor) = cursor {
            window.set_cursor_extent(cursor.extent);
            window.set_cursor_ring_commands(cursor.ring_commands.into());
            window.set_cursor_core_commands(cursor.core_commands.into());
            window.set_cursor_picking(cursor.picking);
            window.set_cursor_mode_tag(cursor.mode_tag.into());
            window.set_cursor_tag_origin(cursor.tag_origin);
            window.set_cursor_checkpoint_source(cursor.checkpoint_colour.is_some());
            window.set_cursor_pick_color(slint::Color::from_rgb_u8(
                cursor.pick_color[0],
                cursor.pick_color[1],
                cursor.pick_color[2],
            ));
            window.set_cursor_visible(cursor_hovered);
            let position = match detached {
                PaneSource::Frame => cursor.frame_position,
                PaneSource::Composite => cursor.composite_position,
            };
            window.set_cursor_x(position.0);
            window.set_cursor_y(position.1);
        } else {
            window.set_cursor_visible(false);
        }
        let renderer = canvas.renderer.as_ref();
        // The backdrop of whichever pane is detached, placed by that pane's
        // draw; none clears it.
        let (backdrop, rect) = match detached {
            PaneSource::Frame => frame_draw.and_then(|draw| canvas.frame_backdrop_placement(&draw)),
            PaneSource::Composite => {
                plane_draw.and_then(|draw| renderer?.backdrop_placement(Pane::Composite, &draw))
            }
        }
        .unwrap_or_default();
        set_image_if_changed(&window.get_backdrop(), backdrop, |image| {
            window.set_backdrop(image)
        });
        window.set_backdrop_x(rect.0);
        window.set_backdrop_y(rect.1);
        window.set_backdrop_w(rect.2);
        window.set_backdrop_h(rect.3);
        match detached {
            PaneSource::Frame => {
                window.set_pane_label(frame_label.into());
                window.set_pane_label_icon(matches!(label_mark, Some(LabelMark::Icon(_))));
                window.set_pane_label_swatch(matches!(label_mark, Some(LabelMark::Swatch(_))));
                window.set_pane_label_icon_color(label_mark_color(label_mark));
                window.set_bar_title("FocusForge — Frame".into());
                if let Some(lines) =
                    changed_lines(window.get_message_lines(), canvas.frame_refusal())
                {
                    window.set_message_lines(lines);
                }
                match frame_draw
                    .and_then(|draw| Some((draw, renderer?.placement(Pane::Frame, &draw)?)))
                {
                    Some((draw, (image, dst))) => {
                        set_image_if_changed(&window.get_source(), image, |image| {
                            window.set_source(image)
                        });
                        window.set_image_x(dst.0);
                        window.set_image_y(dst.1);
                        window.set_image_w(dst.2);
                        window.set_image_h(dst.3);
                        window.set_crop_x(draw.crop.0);
                        window.set_crop_y(draw.crop.1);
                        window.set_crop_w(draw.crop.2);
                        window.set_crop_h(draw.crop.3);
                        window.set_pixelated(draw.pixelated);
                    }
                    None => {
                        set_image_if_changed(
                            &window.get_source(),
                            slint::Image::default(),
                            |image| window.set_source(image),
                        );
                        window.set_crop_x(0.0);
                        window.set_crop_y(0.0);
                        window.set_crop_w(0.0);
                        window.set_crop_h(0.0);
                    }
                }
            }
            PaneSource::Composite => {
                window.set_pane_label_icon(false);
                window.set_pane_label_swatch(false);
                window.set_bar_title("FocusForge — Composite".into());
                if let Some(lines) = changed_lines(window.get_message_lines(), &messages) {
                    window.set_message_lines(lines);
                }
                match plane_draw
                    .and_then(|draw| Some((draw, renderer?.placement(Pane::Composite, &draw)?)))
                {
                    Some((draw, (image, dst))) => {
                        set_image_if_changed(&window.get_source(), image, |image| {
                            window.set_source(image)
                        });
                        window.set_image_x(dst.0);
                        window.set_image_y(dst.1);
                        window.set_image_w(dst.2);
                        window.set_image_h(dst.3);
                        window.set_crop_x(draw.crop.0);
                        window.set_crop_y(draw.crop.1);
                        window.set_crop_w(draw.crop.2);
                        window.set_crop_h(draw.crop.3);
                        window.set_pixelated(draw.pixelated);
                    }
                    None => {
                        set_image_if_changed(
                            &window.get_source(),
                            slint::Image::default(),
                            |image| window.set_source(image),
                        );
                        window.set_crop_x(0.0);
                        window.set_crop_y(0.0);
                        window.set_crop_w(0.0);
                        window.set_crop_h(0.0);
                    }
                }
            }
        }
    });
}

/// The left pane label as the window shows it: a frame's file name is cut to
/// the pill, a checkpoint label (with its icon) is left whole for the pill to
/// elide.
fn pane_label_text(label: &str, mark: Option<LabelMark>) -> String {
    if matches!(mark, Some(LabelMark::Icon(_))) {
        label.to_string()
    } else {
        truncate_pane_label(label)
    }
}

fn label_mark_color(mark: Option<LabelMark>) -> slint::Color {
    let Some(LabelMark::Icon([r, g, b]) | LabelMark::Swatch([r, g, b])) = mark else {
        return slint::Color::default();
    };
    slint::Color::from_rgb_u8(r, g, b)
}

fn set_frame_label_mark(app: &AppWindow, mark: Option<LabelMark>) {
    app.set_frame_label_icon(matches!(mark, Some(LabelMark::Icon(_))));
    app.set_frame_label_swatch(matches!(mark, Some(LabelMark::Swatch(_))));
    app.set_frame_label_icon_color(label_mark_color(mark));
}

/// A fresh model for `lines`, or `None` when `current` already holds them:
/// a pane's message lines are replaced only on a change, since a fresh model
/// re-mounts every line.
fn changed_lines(
    current: slint::ModelRc<slint::SharedString>,
    lines: &[String],
) -> Option<slint::ModelRc<slint::SharedString>> {
    if current
        .iter()
        .map(|line| line.to_string())
        .eq(lines.iter().cloned())
    {
        return None;
    }
    let lines: Vec<slint::SharedString> = lines.iter().map(|line| line.as_str().into()).collect();
    Some(slint::ModelRc::new(slint::VecModel::from(lines)))
}

/// Hands `new` to `set` unless the property already shows it, and says
/// whether it did. A wgpu-texture image never compares equal to itself, so
/// setting it marks the window dirty and costs a frame even for the same
/// texture; two empty images and two clones of one texture count as equal.
fn set_image_if_changed(
    current: &slint::Image,
    new: slint::Image,
    set: impl FnOnce(slint::Image),
) -> bool {
    let (held, wanted) = (current.size(), new.size());
    let unchanged =
        (held.width == 0 && held.height == 0 && wanted.width == 0 && wanted.height == 0)
            || matches!(
                (current.to_wgpu_30_texture(), new.to_wgpu_30_texture()),
                (Some(held), Some(wanted)) if held == wanted
            )
            || *current == new;
    if !unchanged {
        set(new);
    }
    !unchanged
}

/// How long a repaint waits for the worker to park the live tick it just
/// queued before the frame begins. A tick takes the worker 0.36 ms at the
/// median and 0.49 ms at the 95th percentile (64 px brush on an 8192 x 5464
/// image); a slower worker lands its tick through its wake.
const LIVE_TICK_SETTLE_BOUND: Duration = Duration::from_millis(2);

/// Reconciles the open renderer cell with the active tab
/// ([`AppController::canvas_feed`]) and the selected frame, then places both
/// panes from the textures they hold, scaled and offset to the new view, plus
/// the frame label, `zoom-readout` and `project-loaded`. Exact samples are
/// read on the worker and shown by publish_completed; nothing here reads a
/// source. A pane holding nothing is cleared, not left on the previous tab.
pub fn repaint(
    app: &AppWindow,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
) {
    {
        let mut controller = controller.lock().unwrap();
        if controller.flush_live_stroke() {
            controller.settle_live_tick(LIVE_TICK_SETTLE_BOUND);
        }
    }
    let _repaint = measurement_scope("gui_repaint");
    let _publication = take_published_input(InputSurface::Canvas).map(|batch| {
        measurement_scope_with_fields(
            "gui_canvas_publication",
            batch.first,
            batch.last,
            batch.count,
            batch.coalesced,
            batch.incomplete,
            batch.publication,
        )
    });
    let (feed, loaded, live, live_planes, message_lines) = {
        let loaded = canvas.borrow().tab();
        let mut controller = controller.lock().unwrap();
        controller.fit_if_unfitted();
        let feed = controller.canvas_feed(loaded);
        controller.ensure_origin_readers();
        let live = controller.live_stack_selected();
        let live_planes = live.then(|| controller.live_planes()).flatten();
        let lines = controller.composite_message_lines();
        (feed, loaded, live, live_planes, lines)
    };
    if let Some(lines) = changed_lines(app.get_composite_message_lines(), &message_lines) {
        app.set_composite_message_lines(lines);
    }
    match feed {
        // The open live planes stay: they belong to no tab the feed knows.
        CanvasFeed::Clear if loaded.is_none() && live_planes.is_some() => {}
        CanvasFeed::Keep => {}
        CanvasFeed::Clear => canvas.borrow_mut().clear(),
        CanvasFeed::Load {
            tab,
            composite,
            zmap,
            clip_source,
        } => canvas.borrow_mut().load(
            tab,
            &composite,
            zmap.as_deref(),
            clip_source
                .as_ref()
                .map(|(first, gains)| (first.as_path(), gains.as_slice())),
        ),
    }
    match live_planes {
        Some(planes) => canvas
            .borrow_mut()
            .load_live(&planes.composite, &planes.zmap),
        // A preview that has written nothing shows none of an earlier one.
        None if live => canvas.borrow_mut().clear(),
        None => {}
    }

    let (
        frame_pane,
        frame_stack,
        frame_shared,
        frame_precision,
        frame_label,
        frame_label_mark,
        frame_draw,
        plane_draw,
        readout,
        project_loaded,
        generation,
        overlay,
    ) = {
        let controller = controller.lock().unwrap();
        (
            controller.frame_pane(),
            controller
                .selected_frame_path()
                .or_else(|| {
                    controller
                        .live_stack_selected()
                        .then(|| controller.live_frame().map(Path::to_path_buf))
                        .flatten()
                })
                .filter(|path| {
                    crate::canvas::is_jpeg_frame(path) || crate::canvas::is_raw_frame(path)
                })
                .and_then(|path| match controller.live_stack_selected() {
                    // The live frame is read as a stack of its own.
                    true => Some(vec![path]),
                    false => controller.frame_paths(),
                })
                .unwrap_or_default(),
            controller.shared_frames(),
            controller.raw_precision(),
            controller.frame_pane_label(),
            controller.frame_pane_label_mark(),
            controller.frame_draw(),
            controller.plane_draw(),
            controller.zoom_readout(),
            controller.active_project().is_some(),
            controller.edited_view().map(|view| view.tiles.generation()),
            {
                let _overlay = measurement_scope("gui_overlay_draw");
                controller.overlay_draw()
            },
        )
    };
    {
        let mut canvas = canvas.borrow_mut();
        canvas.set_frame_stack(&frame_stack);
        canvas.set_frame_shared(frame_shared);
        canvas.set_frame_precision(frame_precision);
        canvas.show_frame_pane(frame_pane, &frame_label);
    }

    app.set_zoom_readout(readout.into());
    app.set_project_loaded(project_loaded);
    app.set_frame_label(pane_label_text(&frame_label, frame_label_mark).into());
    set_frame_label_mark(app, frame_label_mark);
    if let Some(lines) = changed_lines(
        app.get_frame_message_lines(),
        canvas.borrow().frame_refusal(),
    ) {
        app.set_frame_message_lines(lines);
    }
    push_brush_cursor(app, &controller.lock().unwrap());
    {
        let controller = controller.lock().unwrap();
        if controller.live_stack_selected() {
            push_overlay_controls(app, &controller);
            push_live_panes(app, &controller);
        }
    }

    let (frame_backdrop, plane_backdrop) = {
        let controller = controller.lock().unwrap();
        // A live stroke or an unfinished region render changes the edit
        // generation every tick; the composite backdrop waits for them.
        (
            controller.frame_backdrop_draw(),
            controller
                .edits_settled()
                .then(|| controller.plane_backdrop_draw())
                .flatten(),
        )
    };
    {
        let mut controller = controller.lock().unwrap();
        let installed = canvas
            .borrow_mut()
            .publish_installs(&mut controller, overlay.as_ref());
        if let Some(generation) = installed {
            mark_composite_shown(&mut controller, generation);
            request_redraw_all(app);
        }
    }
    canvas.borrow_mut().request_reads(
        frame_draw.as_ref(),
        plane_draw.as_ref(),
        (frame_backdrop.as_ref(), plane_backdrop.as_ref()),
        generation,
        overlay.as_ref(),
    );
    let exact_pending = !canvas.borrow().exact_idle();
    {
        let mut controller = controller.lock().unwrap();
        controller.set_exact_read_pending(exact_pending);
        push_busy(app, &controller);
    }
    show_panes(app, &canvas.borrow(), frame_draw, plane_draw);
    push_stage_view_after_draw(app, controller, &canvas.borrow(), plane_draw);
    show_comparison_pane(app, controller, &canvas.borrow(), frame_draw, plane_draw);
    push_brush_preview(app, controller, canvas);
}

/// Draws the brush preview layer under the controller's current spec and
/// shows it on the composite cursor. The rectangle is converted from the
/// composite pane's coordinates into the cursor square's own.
fn push_brush_preview(
    app: &AppWindow,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
) {
    let (spec, draw, cursor, detached) = {
        let controller = controller.lock().unwrap();
        (
            controller.brush_preview_spec(),
            controller.plane_draw(),
            controller.brush_cursor_view(),
            controller.detached_pane(),
        )
    };
    let layer = (|| {
        let (image, (x, y, width, height)) =
            canvas.borrow_mut().brush_preview_layer(&spec?, &draw?)?;
        let cursor = cursor?;
        let origin = (
            cursor.composite_position.0 - cursor.extent / 2.0,
            cursor.composite_position.1 - cursor.extent / 2.0,
        );
        Some((image, (x - origin.0, y - origin.1, width, height)))
    })();
    let window = COMPARISON_WINDOW.with(|slot| slot.borrow().clone());
    show_brush_preview(app, window.as_deref(), detached, layer);
}

/// Puts `layer` -- the image and its rectangle in the cursor square's own
/// coordinates -- on the composite pane's cursor, or clears it: in the main
/// window, or in the comparison window while the composite is detached. A
/// detached frame pane's cursor never carries it.
pub fn show_brush_preview(
    app: &AppWindow,
    window: Option<&ComparisonWindow>,
    detached: Option<PaneSource>,
    layer: Option<(slint::Image, (f32, f32, f32, f32))>,
) {
    let composite_detached = detached == Some(PaneSource::Composite);
    let (main, side) = match layer {
        Some(layer) if composite_detached => (None, Some(layer)),
        layer => (layer, None),
    };
    let (image, (x, y, width, height)) = main.unwrap_or_default();
    set_image_if_changed(&app.get_cursor_preview(), image, |image| {
        app.set_cursor_preview(image)
    });
    app.set_cursor_preview_x(x);
    app.set_cursor_preview_y(y);
    app.set_cursor_preview_width(width);
    app.set_cursor_preview_height(height);
    if let Some(window) = window {
        let (image, (x, y, width, height)) = side.unwrap_or_default();
        set_image_if_changed(&window.get_cursor_preview(), image, |image| {
            window.set_cursor_preview(image)
        });
        window.set_cursor_preview_x(x);
        window.set_cursor_preview_y(y);
        window.set_cursor_preview_width(width);
        window.set_cursor_preview_height(height);
    }
}

/// Emits the final pending input batch before diagnostics closes its trace.
pub fn finish_input_trace() {
    for batch in finish_input_batches().into_iter().flatten() {
        let _scope = measurement_scope_with_fields(
            "gui_publication_pending",
            batch.first,
            batch.last,
            batch.count,
            batch.coalesced,
            batch.incomplete,
            batch.publication,
        );
    }
}

/// Stamps the start of one frame's render in the trace; free without trace
/// accounting. With [`record_frame_rendered`] it splits a frame interval into
/// the render and the wait before the next one.
pub fn record_frame_begin() {
    let _scope = measurement_scope("gui_frame_begin");
}

/// Stamps one rendered frame in the trace; free without trace accounting.
pub fn record_frame_rendered() {
    let _scope = measurement_scope("gui_frame_rendered");
}

fn terminal_input_scope(kind: &'static str, batch: InputBatch) {
    let _scope = measurement_scope_with_fields(
        kind,
        batch.first,
        batch.last,
        batch.count,
        batch.coalesced,
        batch.incomplete,
        batch.publication,
    );
}

fn direct_publication_scope(surface: InputSurface) {
    if let Some(batch) = take_published_input(surface) {
        terminal_input_scope("gui_direct_publication", batch);
    }
}

fn model_publication_scope(event: &ShellEvent) -> Option<crate::diagnostics::MeasurementScope> {
    let surface = match event {
        ShellEvent::WindowMaximizeToggled(_)
        | ShellEvent::ModeChanged(_)
        | ShellEvent::DockTabSelected(_)
        | ShellEvent::DiagnosticsWriteFinished(_)
        | ShellEvent::DiagnosticsScanFinished { .. }
        | ShellEvent::DiagnosticsDestinationChecked { .. }
        | ShellEvent::UpdateChecked(_)
        | ShellEvent::UpdateCheckedNow(_)
        | ShellEvent::JobChanged
        | ShellEvent::LoadStarted
        | ShellEvent::LoadReady
        | ShellEvent::ImportReady
        | ShellEvent::SaveReady
        | ShellEvent::RegionRenderReady
        | ShellEvent::EditSessionReady
        | ShellEvent::OriginReadersReady
        | ShellEvent::CheckpointRenderReady
        | ShellEvent::ThumbnailsReady
        | ShellEvent::ExportReady
        | ShellEvent::CheckpointsChanged => InputSurface::Other,
        ShellEvent::ProjectsChanged
        | ShellEvent::TabScrollChanged
        | ShellEvent::QuestionRaised(_)
        | ShellEvent::EntryRefused(_)
        | ShellEvent::MismatchRaised
        | ShellEvent::LocateReady
        | ShellEvent::OverlayChanged
        | ShellEvent::CalculatorChanged
        | ShellEvent::LiveStackChanged
        | ShellEvent::AnalyticsChanged
        | ShellEvent::AnalyticsReady
        | ShellEvent::GalleryScrolled => InputSurface::Gallery,
        ShellEvent::SettingsChanged | ShellEvent::SettingsScrolled => InputSurface::Settings,
        ShellEvent::ImagesChanged
        | ShellEvent::ImagesScrolled
        | ShellEvent::SourcePreviewsReady => InputSurface::Images,
        ShellEvent::EditorChanged => InputSurface::Other,
        ShellEvent::WindowMinimizeRequested
        | ShellEvent::WindowCloseRequested
        | ShellEvent::WindowChrome { .. }
        | ShellEvent::DetachedWindowCloseRequested
        | ShellEvent::CheckpointExportRequested
        | ShellEvent::PaneUndockRequested(_)
        | ShellEvent::PaneDocked(_)
        | ShellEvent::Input(_)
        | ShellEvent::LoadProgress { .. } => return None,
    };
    take_published_input(surface).map(|batch| {
        measurement_scope_with_fields(
            "gui_model_publication",
            batch.first,
            batch.last,
            batch.count,
            batch.coalesced,
            batch.incomplete,
            batch.publication,
        )
    })
}

fn record_direct_input() {
    let _scope = measurement_scope("gui_input_origin_unavailable");
}

fn record_settings_input() {
    record_surface_input(InputSurface::Settings);
}

fn record_images_input() {
    record_surface_input(InputSurface::Images);
}

/// Hides the refusal dialog once the controller has dismissed its refusal.
fn close_refusal_dialog(
    app_weak: &slint::Weak<AppWindow>,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
) {
    if let Some(app) = app_weak.upgrade() {
        app.set_refusal_open(false);
        direct_publication_scope(InputSurface::Gallery);
        repaint(&app, controller, canvas);
    }
}

fn record_gallery_input() {
    record_surface_input(InputSurface::Gallery);
}

/// Shortest gap between two coalesced pointer stamps.
const POINTER_STAMP_INTERVAL: Duration = Duration::from_millis(100);

/// Stamps a window pointer event. A coalesced event inside
/// `POINTER_STAMP_INTERVAL` of the last stamp leaves no span, so a continuous
/// hover costs at most ten spans a second whatever the pointer's report rate.
fn stamp_pointer(last: &mut Option<Instant>, now: Instant, coalesce: bool) {
    if coalesce && last.is_some_and(|at| now.duration_since(at) < POINTER_STAMP_INTERVAL) {
        return;
    }
    *last = Some(now);
    let _scope = measurement_scope("gui_pointer");
}

fn record_surface_input(surface: InputSurface) {
    let sequence = record_input(surface);
    let _scope = measurement_scope_with_fields(
        "gui_input_callback",
        sequence,
        sequence,
        1,
        0,
        input_trace_incomplete(),
        0,
    );
}

fn record_shared_surface_input(primary: InputSurface, secondary: InputSurface) {
    let sequence = record_shared_input(primary, secondary);
    let _scope = measurement_scope_with_fields(
        "gui_input_callback",
        sequence,
        sequence,
        1,
        0,
        input_trace_incomplete(),
        0,
    );
}

fn record_native_surface_input(surface: InputSurface) {
    let sequence = record_input(surface);
    let _scope = measurement_scope_with_fields(
        "gui_native_callback",
        sequence,
        sequence,
        1,
        0,
        input_trace_incomplete(),
        0,
    );
}

fn record_layout_callback() {
    let _scope = measurement_scope("gui_layout_callback");
}

/// The `PointerEventKind` fold a `.slint` file forwards: 0 = Down, 1 = Up or
/// Cancel, 2 = Move.
fn pointer_kind(kind: i32) -> PointerKind {
    match kind {
        0 => PointerKind::Down,
        2 => PointerKind::Move,
        _ => PointerKind::Up,
    }
}

/// Locks `controller`, runs `mutate` against it, then repaints if the
/// window is still alive.
fn dispatch(
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
    app_weak: &slint::Weak<AppWindow>,
    mutate: impl FnOnce(&mut AppController),
) {
    let sequence = record_input(InputSurface::Canvas);
    let _input = measurement_scope_with_fields(
        "gui_input",
        sequence,
        sequence,
        1,
        0,
        input_trace_incomplete(),
        0,
    );
    mutate(&mut controller.lock().unwrap());
    if let Some(app) = app_weak.upgrade() {
        repaint(&app, controller, canvas);
    } else {
        for batch in record_destroyed_window().into_iter().flatten() {
            terminal_input_scope("gui_input_window_destroyed", batch);
        }
    }
}

fn dispatch_gallery(
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
    app_weak: &slint::Weak<AppWindow>,
    mutate: impl FnOnce(&mut AppController),
) {
    dispatch_shared(InputSurface::Gallery, controller, canvas, app_weak, mutate);
}

/// [`dispatch`] for a callback whose input belongs to `surface` as well as
/// the canvas it repaints.
fn dispatch_shared(
    surface: InputSurface,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
    app_weak: &slint::Weak<AppWindow>,
    mutate: impl FnOnce(&mut AppController),
) {
    record_shared_surface_input(surface, InputSurface::Canvas);
    mutate(&mut controller.lock().unwrap());
    if let Some(app) = app_weak.upgrade() {
        repaint(&app, controller, canvas);
    } else {
        for batch in record_destroyed_window().into_iter().flatten() {
            terminal_input_scope("gui_input_window_destroyed", batch);
        }
    }
}

/// [`dispatch`] for pointer events: `mutate` runs at once, the repaint is
/// deferred to one zero-delay timer, so every pointer event delivered before
/// it fires shares one repaint and a drag costs one per event-loop turn.
/// `mutate` returns whether the event changed anything a repaint shows; one
/// that did not schedules none, and its input closes on its own unless a
/// repaint is already pending to carry it.
fn dispatch_coalesced(
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
    app_weak: &slint::Weak<AppWindow>,
    gate: &Rc<RepaintGate>,
    mutate: impl FnOnce(&mut AppController) -> bool,
) {
    let sequence = record_input(InputSurface::Canvas);
    let _input = measurement_scope_with_fields(
        "gui_input",
        sequence,
        sequence,
        1,
        0,
        input_trace_incomplete(),
        0,
    );
    let changed = mutate(&mut controller.lock().unwrap());
    if !changed && !gate.pending() {
        if let Some(batch) = take_published_input(InputSurface::Canvas) {
            terminal_input_scope("gui_input_unchanged", batch);
        }
        return;
    }
    if !gate.request() {
        record_coalesced_input(InputSurface::Canvas);
        return;
    }
    let (controller, canvas, app_weak, gate) = (
        controller.clone(),
        canvas.clone(),
        app_weak.clone(),
        gate.clone(),
    );
    slint::Timer::single_shot(Duration::ZERO, move || {
        if gate.take()
            && let Some(app) = app_weak.upgrade()
        {
            repaint(&app, &controller, &canvas);
        } else {
            for batch in record_destroyed_window().into_iter().flatten() {
                terminal_input_scope("gui_input_window_destroyed", batch);
            }
        }
    });
}

/// Reads `FFCanvas`'s five geometry `out` properties (mirrored at the root)
/// and pushes them into the controller as the two panes' current rects.
/// `pub` so `src/main.rs`'s startup push reads the same properties through
/// the same function rather than re-listing them.
pub fn read_pane_geometry(app: &AppWindow) -> (PaneRect, PaneRect) {
    let scale_factor = app.window().scale_factor();
    (
        PaneRect {
            x: app.get_canvas_pane_left_x(),
            y: app.get_canvas_pane_left_y(),
            width: app.get_canvas_pane_left_width(),
            height: app.get_canvas_pane_left_height(),
            scale_factor,
        },
        PaneRect {
            x: app.get_canvas_pane_right_x(),
            y: app.get_canvas_pane_right_y(),
            width: app.get_canvas_pane_right_width(),
            height: app.get_canvas_pane_right_height(),
            scale_factor,
        },
    )
}

/// The name the window components know a pane by.
fn pane_name(pane: PaneSource) -> &'static str {
    match pane {
        PaneSource::Frame => "frame",
        PaneSource::Composite => "composite",
    }
}

fn push_detached_pane(app: &AppWindow, controller: &AppController) {
    let detached = controller.detached_pane().map_or("", pane_name);
    app.set_detached_pane(detached.into());
    app.set_canvas_undock_enabled(detached.is_empty());
}

fn comparison_rect(window: &ComparisonWindow) -> PaneRect {
    PaneRect {
        x: window.get_pane_x(),
        y: window.get_pane_y(),
        width: window.get_pane_width(),
        height: window.get_pane_height(),
        scale_factor: window.window().scale_factor(),
    }
}

/// Reconciles independently-sized panes without resetting manual zoom.
/// The comparison origin is local to its window, like its input callbacks.
fn update_detached_geometry(
    app: &AppWindow,
    window: &ComparisonWindow,
    controller: &Arc<Mutex<AppController>>,
) {
    push_detached_pane(app, &controller.lock().unwrap());
    let (left, right) = read_pane_geometry(app);
    let comparison = comparison_rect(window);
    let mut controller = controller.lock().unwrap();
    match controller.detached_pane() {
        Some(PaneSource::Frame) => {
            controller.set_pane_geometry_for(PaneSource::Composite, right);
            controller.set_pane_geometry_for(PaneSource::Frame, comparison);
        }
        Some(PaneSource::Composite) => {
            controller.set_pane_geometry_for(PaneSource::Frame, left);
            controller.set_pane_geometry_for(PaneSource::Composite, comparison);
        }
        None => controller.set_pane_geometry(left, right),
    }
}

fn dock_comparison(
    app: &AppWindow,
    pane: PaneSource,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
) {
    controller.lock().unwrap().undocked_window_closed(pane);
    hide_comparison();
    push_detached_pane(app, &controller.lock().unwrap());
    let (left, right) = read_pane_geometry(app);
    controller.lock().unwrap().set_pane_geometry(left, right);
    repaint(app, controller, canvas);
}

fn open_comparison(
    app: &AppWindow,
    pane: PaneSource,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
) -> Result<(), slint::PlatformError> {
    let window = Rc::new(ComparisonWindow::new()?);
    window
        .global::<comparison::Theme>()
        .set_reduce_motion(controller.lock().unwrap().reduce_motion());
    window.on_dock_requested({
        let app_weak = app.as_weak();
        let controller = controller.clone();
        let canvas = canvas.clone();
        move || {
            if let Some(app) = app_weak.upgrade() {
                dock_comparison(&app, pane, &controller, &canvas);
            }
        }
    });
    let controller_for_chrome = controller.clone();
    window.on_window_drag_pointer(move |pointer_button, down| {
        if down {
            record_direct_input();
        }
        controller_for_chrome.lock().unwrap().window_drag_pointer(
            WindowTarget::Comparison,
            button(pointer_button),
            down,
        );
    });
    let controller_for_chrome = controller.clone();
    window.on_window_minimize_requested(move || {
        controller_for_chrome
            .lock()
            .unwrap()
            .window_chrome(WindowTarget::Comparison, WindowChromeIntent::Minimize);
    });
    let controller_for_chrome = controller.clone();
    window.on_window_maximize_toggled(move || {
        controller_for_chrome
            .lock()
            .unwrap()
            .window_chrome(WindowTarget::Comparison, WindowChromeIntent::ToggleMaximize);
    });
    window.on_window_close_requested({
        let app_weak = app.as_weak();
        let controller = controller.clone();
        let canvas = canvas.clone();
        move || {
            if let Some(app) = app_weak.upgrade() {
                dock_comparison(&app, pane, &controller, &canvas);
            }
        }
    });
    window.window().on_close_requested({
        let app_weak = app.as_weak();
        let controller = controller.clone();
        let canvas = canvas.clone();
        move || {
            if let Some(app) = app_weak.upgrade() {
                dock_comparison(&app, pane, &controller, &canvas);
            }
            slint::CloseRequestResponse::HideWindow
        }
    });
    let ready = Rc::new(Cell::new(false));
    install_comparison_input(
        &window,
        pane,
        app.as_weak(),
        controller.clone(),
        canvas.clone(),
        ready.clone(),
    );
    let last_scale = Cell::new(window.window().scale_factor());
    let window_weak = window.as_weak();
    // A scale-factor change without a resize fires no Slint callback.
    if let Err(error) = window.window().set_rendering_notifier(move |state, _| {
        if matches!(state, slint::RenderingState::BeforeRendering)
            && let Some(window) = window_weak.upgrade()
            && last_scale.replace(window.window().scale_factor()) != window.window().scale_factor()
        {
            slint::Timer::single_shot(Duration::ZERO, move || window.invoke_pane_resized());
        }
    }) {
        tracing::warn!("comparison window cannot watch its scale factor: {error}");
    }
    COMPARISON_WINDOW.with(|slot| *slot.borrow_mut() = Some(window.clone()));
    update_detached_geometry(app, &window, controller);
    controller.lock().unwrap().fit();
    repaint(app, controller, canvas);
    if let Err(error) = window.window().show() {
        COMPARISON_WINDOW.with(|slot| {
            let _ = slot.borrow_mut().take();
        });
        return Err(error);
    }
    window.window().request_redraw();
    ready.set(true);
    Ok(())
}

fn hide_comparison() {
    let window = COMPARISON_WINDOW.with(|slot| slot.borrow_mut().take());
    if let Some(window) = window {
        window.window().hide().ok();
    }
}

/// Starts the compositor's window move for `window`. Both results are
/// discarded: `with_winit_window` returns `None` off the winit backend or
/// an inactive event loop, and a refused move is a no-op, not an error to
/// surface. macOS starts the move from the current event, which is the
/// mouse-down only while the press is being dispatched.
fn drag_native(window: &slint::Window) {
    window.with_winit_window(|native| {
        let _ = native.drag_window();
    });
}

/// Applies native chrome to the currently visible detached window only.
fn perform_comparison_chrome(intent: WindowChromeIntent) {
    COMPARISON_WINDOW.with(|slot| {
        let Some(window) = slot.borrow().as_ref().cloned() else {
            return;
        };
        match intent {
            WindowChromeIntent::Minimize => window.window().set_minimized(true),
            WindowChromeIntent::ToggleMaximize => {
                let maximized = window
                    .window()
                    .with_winit_window(|native| {
                        let maximized = !native.is_maximized();
                        native.set_maximized(maximized);
                        maximized
                    })
                    .unwrap_or(!window.get_window_maximized());
                window.set_window_maximized(maximized);
            }
        }
    });
}

/// Releases the detached Slint component while the event loop is still live.
pub fn shutdown_windows() {
    hide_comparison();
}

/// Captures the detached pane when it is visible.
pub fn comparison_snapshot()
-> Result<Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>, slint::PlatformError> {
    let window = COMPARISON_WINDOW.with(|slot| slot.borrow().as_ref().cloned());
    window
        .map(|window| window.window().take_snapshot())
        .transpose()
}

/// The detached pane's physical size and scale factor, when it is open.
pub fn comparison_window_size() -> Option<(slint::PhysicalSize, f32)> {
    COMPARISON_WINDOW.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|window| (window.window().size(), window.window().scale_factor()))
    })
}

/// The detached pane's window, when it is open.
pub fn comparison_window() -> Option<Rc<ComparisonWindow>> {
    COMPARISON_WINDOW.with(|slot| slot.borrow().clone())
}

/// Uses the detached pane's own dock control path for timed inspection.
pub fn dock_comparison_for_inspection() {
    let window = COMPARISON_WINDOW.with(|slot| slot.borrow().as_ref().cloned());
    if let Some(window) = window {
        window.invoke_dock_requested();
    }
}

/// The detached window reports pane-local coordinates. Its callbacks use the
/// same controller transitions as the main canvas and repaint both surfaces.
fn install_comparison_input(
    window: &ComparisonWindow,
    pane: PaneSource,
    app_weak: slint::Weak<AppWindow>,
    controller: Arc<Mutex<AppController>>,
    canvas: Rc<RefCell<Canvas>>,
    ready: Rc<Cell<bool>>,
) {
    let gate = Rc::new(RepaintGate::default());
    window.on_pane_hover_changed({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app_weak.clone();
        move || {
            if let Some(app) = app_weak.upgrade() {
                repaint(&app, &controller, &canvas);
            }
        }
    });
    window.on_pane_key_pressed({
        let app_weak = app_weak.clone();
        move |text, ctrl, shift, alt| {
            if let Some(app) = app_weak.upgrade() {
                app.invoke_canvas_key_pressed(text, ctrl, shift, alt);
            }
        }
    });
    window.on_pane_key_released({
        let app_weak = app_weak.clone();
        move |text, ctrl, shift, alt| {
            if let Some(app) = app_weak.upgrade() {
                app.invoke_canvas_key_released(text, ctrl, shift, alt);
            }
        }
    });
    window.on_pane_focus_changed({
        let app_weak = app_weak.clone();
        move || {
            if let Some(app) = app_weak.upgrade() {
                app.invoke_canvas_focus_changed();
            }
        }
    });
    window.on_pane_scrolled({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app_weak.clone();
        let gate = gate.clone();
        move |delta_x, delta_y, x, y, ctrl, shift, alt| {
            dispatch_coalesced(&controller, &canvas, &app_weak, &gate, |controller| {
                let mods = modifiers(controller, ctrl, shift, alt);
                controller.wheel_for_pane(pane, delta_x, delta_y, x, y, mods);
                true
            });
        }
    });
    window.on_pane_pointer({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app_weak.clone();
        let gate = gate.clone();
        move |btn, kind, x, y, ctrl, shift, alt| {
            dispatch_coalesced(&controller, &canvas, &app_weak, &gate, |controller| {
                let mods = modifiers(controller, ctrl, shift, alt);
                let kind = match kind {
                    0 => PointerKind::Down,
                    2 => PointerKind::Move,
                    _ => PointerKind::Up,
                };
                controller.pointer_for_pane(pane, kind, button(btn), x, y, mods)
            });
        }
    });
    window.on_pane_dragged({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app_weak.clone();
        let gate = gate.clone();
        move |x, y| {
            dispatch_coalesced(&controller, &canvas, &app_weak, &gate, |controller| {
                controller.pointer_moved_for_pane(pane, x, y);
                true
            });
        }
    });
    window.on_pane_resized({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app_weak.clone();
        let window_weak = window.as_weak();
        move || {
            if !ready.get() {
                return;
            }
            if let (Some(app), Some(window)) = (app_weak.upgrade(), window_weak.upgrade()) {
                update_detached_geometry(&app, &window, &controller);
                repaint(&app, &controller, &canvas);
            }
        }
    });
}

/// Locks `controller`, runs `mutate` against it, then pushes the resulting
/// manifest scroll offset into the window if it's still alive -- the tail
/// shared by every manifest-scrollbar callback below.
fn dispatch_manifest_scroll(
    controller: &Arc<Mutex<AppController>>,
    app_weak: &slint::Weak<AppWindow>,
    mutate: impl FnOnce(&mut AppController),
) {
    let offset = {
        let mut controller = controller.lock().unwrap();
        mutate(&mut controller);
        controller.manifest_scroll_offset()
    };
    if let Some(app) = app_weak.upgrade() {
        app.set_diagnostics_manifest_scroll_offset(offset);
        direct_publication_scope(InputSurface::Other);
    }
}

/// Rebuilds the diagnostics panel's whole view from the controller and
/// pushes it into the window -- the panel carries no state of its own, so
/// every change that could affect it re-runs this rather than patching one
/// property.
pub fn push_diagnostics_view(app: &AppWindow, controller: &Arc<Mutex<AppController>>) {
    let view = controller.lock().unwrap().diagnostics_view();
    let rows: Vec<FFManifestRow> = view
        .entries
        .iter()
        .map(|entry| FFManifestRow {
            name: entry.name.clone().into(),
            value: entry.value.clone().into(),
            not_redacted: entry.not_redacted,
        })
        .collect();
    app.set_diagnostics_rows(Rc::new(slint::VecModel::from(rows)).into());
    app.set_diagnostics_note(view.note.as_deref().unwrap_or_default().into());
    app.set_diagnostics_include_minidumps(view.include_minidumps);
    app.set_diagnostics_loading(view.loading);
    app.set_diagnostics_manifest_scroll_offset(view.manifest_scroll_offset);
    app.set_diagnostics_manifest_content_height(view.manifest_content_height);
    set_diagnostics_destination_fields(app, &view);
}

/// Pushes the destination field and the footer it drives, leaving the
/// manifest rows model in place: a keystroke or a cursor move changes
/// nothing else.
fn push_diagnostics_destination(app: &AppWindow, controller: &Arc<Mutex<AppController>>) {
    let view = controller.lock().unwrap().diagnostics_view();
    set_diagnostics_destination_fields(app, &view);
}

fn set_diagnostics_destination_fields(app: &AppWindow, view: &DiagnosticsView) {
    app.set_diagnostics_destination(view.destination.as_str().into());
    let status = match view.status {
        DiagnosticsStatus::Idle => "idle",
        DiagnosticsStatus::ExistingFile => "existing-file",
        DiagnosticsStatus::Writing => "writing",
        DiagnosticsStatus::Written => "written",
        DiagnosticsStatus::Failed => "failed",
    };
    app.set_diagnostics_status(status.into());
    app.set_diagnostics_message(view.message.as_str().into());
    app.set_diagnostics_primary_label(view.primary_label.as_str().into());
    app.set_diagnostics_busy(view.busy);
    app.set_diagnostics_destination_scroll_offset(view.destination_scroll_offset);
}

/// Which Performance cap field the user is typing in.
#[derive(Clone, Copy)]
enum EditedCap {
    HostMemory,
    Vram,
}

/// Rebuilds the Performance tab's whole view from the controller and pushes
/// it into the window. The view is built under the controller lock and
/// pushed after the guard drops.
pub fn push_performance_view(app: &AppWindow, controller: &Arc<Mutex<AppController>>) {
    push_performance(app, controller, None);
}

/// Applies `change` to the controller, then pushes the Performance view.
fn performance_change(
    app_weak: &slint::Weak<AppWindow>,
    controller: &Arc<Mutex<AppController>>,
    change: impl FnOnce(&mut AppController),
) {
    record_surface_input(InputSurface::Other);
    change(&mut controller.lock().unwrap());
    if let Some(app) = app_weak.upgrade() {
        push_performance_view(&app, controller);
        direct_publication_scope(InputSurface::Other);
    }
}

/// [`push_performance_view`] that leaves the text of the field being typed in
/// as the window has it, so a push never rewrites what the user is typing.
fn push_performance(
    app: &AppWindow,
    controller: &Arc<Mutex<AppController>>,
    editing: Option<EditedCap>,
) {
    let view = controller.lock().unwrap().performance_view();
    let cap = |field: &crate::performance_settings::CapField| PerformanceCap {
        text: field.text.as_str().into(),
        placeholder: field.placeholder.into(),
        unit: field.unit.label().into(),
        invalid: field.invalid,
        enabled: field.enabled,
        scroll_offset: field.scroll_offset,
        limit: field.limit.as_str().into(),
        unit_open: field.unit_open,
    };
    let mut state = PerformanceState {
        gpu: view.gpu,
        gpu_enabled: view.gpu_enabled,
        backend: view.backend.into(),
        host_cap: cap(&view.host_cap),
        vram_cap: cap(&view.vram_cap),
        note: view.note.into(),
    };
    let shown = app.get_performance();
    match editing {
        Some(EditedCap::HostMemory) => state.host_cap.text = shown.host_cap.text,
        Some(EditedCap::Vram) => state.vram_cap.text = shown.vram_cap.text,
        None => {}
    }
    app.set_performance(state);
}

/// Rebuilds the Storage tab's whole view from the controller and pushes it
/// into the window. The view is built under the controller lock and pushed
/// after the guard drops.
pub fn push_storage_view(app: &AppWindow, controller: &Arc<Mutex<AppController>>) {
    let view = controller.lock().unwrap().storage_view();
    let path = |row: StoragePath| StoragePathState {
        path: row.path.into(),
        missing: row.missing,
        available: row.available,
    };
    app.set_storage(StorageState {
        settings_file: path(view.settings_file),
        logs: path(view.logs),
        crashes: path(view.crashes),
        scratch: path(view.scratch),
        clear_enabled: view.clear_enabled,
        status: view.status.into(),
        status_tone: view.status_tone.as_str().into(),
    });
}

/// Rebuilds the About tab's update controls from the controller and pushes
/// them into the window.
pub fn push_update_controls_view(app: &AppWindow, controller: &Arc<Mutex<AppController>>) {
    let view = controller.lock().unwrap().update_controls_view();
    app.set_update_controls(UpdateControlsState {
        check_on_start: view.check_on_start,
        check_enabled: view.check_enabled,
        checking: view.checking,
        status: view.status.into(),
        status_tone: view.status_tone.as_str().into(),
        result_text: view.result_text.into(),
        skip_enabled: view.skip_enabled,
        failure: view.failure.into(),
        save_error: view.save_error.into(),
    });
}

/// Pushes the About tab's view into the window: the build's version and
/// repository, the repository shown without its scheme.
pub fn push_about_view(app: &AppWindow) {
    let repository = env!("CARGO_PKG_REPOSITORY");
    app.set_about(AboutState {
        version: env!("CARGO_PKG_VERSION").into(),
        source: repository
            .strip_prefix("https://")
            .unwrap_or(repository)
            .into(),
    });
}

/// Scans for unreported crash evidence, publishes its record and shows the
/// toast that raises. Called before `run()`.
pub fn install_crash_notice(
    controller: &Arc<Mutex<AppController>>,
    app: &AppWindow,
    toast_timer: &Rc<RefCell<Option<slint::Timer>>>,
) {
    controller.lock().unwrap().scan_crash_notice();
    push_toast(app, controller, toast_timer);
}

/// Pushes the controller's project-tab state (`project_tabs`,
/// `tab_scroll_x`, the two scroll-enabled flags, `show_empty_state`,
/// `project_loaded`, `plus_selected`) into
/// `app` -- the one place `ShellEvent::ProjectsChanged` is performed. `pub`
/// so a test can call it directly without a real event loop (`install`'s
/// sink needs one; this function does not).
pub fn push_projects(app: &AppWindow, controller: &Arc<Mutex<AppController>>) {
    let mut controller = controller.lock().unwrap();
    push_tab_rows(app, &controller);
    push_tab_scroll(app, &controller);
    app.set_show_empty_state(controller.plus_selected());
    app.set_live_stack_selected(controller.live_stack_selected());
    // The open calculator shows Wait before shot only on the Live stack tab.
    push_calculator(app, &controller);
    // The grouping question closes itself here rather than in its own
    // answer handler -- answering opens a project, which raises this same
    // `ProjectsChanged` push, so the dialog only needs to track whether a
    // question is still pending.
    app.set_question_open(controller.pending_question().is_some());
    match controller
        .pending_close()
        .or_else(|| controller.pending_quit_copy())
        .or_else(|| controller.pending_restore_copy())
        .or_else(|| controller.pending_fuse_copy())
    {
        Some(copy) => {
            app.set_close_guard_title(copy.title.into());
            app.set_close_guard_context(copy.context.into());
            app.set_close_guard_body(copy.body.into());
            app.set_close_guard_info(copy.info.into());
            app.set_close_guard_secondary_label(copy.secondary_label.into());
            app.set_close_guard_confirm_label(copy.confirm_label.into());
            app.set_close_guard_open(true);
        }
        None => app.set_close_guard_open(false),
    }
    app.set_rail_close_open(controller.rail_close_open());
    app.set_live_close_open(controller.live_close_open());
    app.set_series_stop_open(controller.series_stop_open());
    push_resume_list(app, &controller);
    match controller.pending_checkpoint_delete_copy() {
        Some((context, body)) => {
            app.set_checkpoint_delete_context(context.into());
            app.set_checkpoint_delete_body(body.into());
            app.set_checkpoint_delete_open(true);
        }
        None => app.set_checkpoint_delete_open(false),
    }
    // The dock's own gate for the tab row, the settings panel and the
    // "No project open." note (`crates/ui/ui/shell/dock.slint`) -- otherwise stuck at
    // whatever a canvas gesture (`repaint`, above) last set it to, since a
    // tab switch or close never fires one of its own.
    app.set_project_loaded(controller.active_project().is_some());
    app.set_composite_ready(controller.composite_ready());
    push_overlay_controls(app, &controller);
    app.set_checkpoint_line(controller.checkpoint_panel_line().into());
    app.set_plus_selected(controller.plus_selected());
    // The active tab may have changed with no `JobChanged`/poll event of its
    // own in between -- push its own run onto the bar right here rather than
    // leaving the words the previously active tab last wrote.
    push_job(app, &controller.job_view());
    push_settings_panel(app, &controller);
    push_images_panel(app, &controller);
    push_checkpoint_panel(app, &mut controller);
    push_projects_overlay(app, &controller);
    push_divergence(app, &controller);
}

/// Pushes the tab strip's own rows -- title, unsaved marker, selection and
/// each tab's own run mark -- so a mark appears or clears the moment that
/// tab's run state changes, not only when the project list itself does.
/// Also pushes the toolbar's own preview of what a `Fuse stack` press on the
/// active tab would do right now, read off that tab's own row.
fn push_tab_rows(app: &AppWindow, controller: &AppController) {
    let rows = controller.project_tabs();
    let active = controller.active_project();
    let would_queue = active
        .and_then(|i| rows.get(i))
        .is_some_and(|row| row.would_queue);
    app.set_toolbar_would_queue(would_queue);
    let tabs: Vec<ProjectTabView> = rows
        .into_iter()
        .map(|t| ProjectTabView {
            title: t.title.into(),
            unsaved: t.unsaved,
            selected: t.selected,
            run_mark_icon: t.run_mark_icon.into(),
            leading_icon: t.leading_icon.into(),
            badge: t.badge.into(),
            badge_live: t.badge_live,
        })
        .collect();
    let updates = sync_rows(app.get_project_tabs(), tabs, |model| {
        app.set_project_tabs(model)
    });
    record_timing(TimingCounter::RowUpdates, updates as u64);
}

/// Pushes the tab strip's scroll offset, overflow layout and two arrow
/// flags -- the one place `ShellEvent::TabScrollChanged` is performed.
fn push_tab_scroll(app: &AppWindow, controller: &AppController) {
    app.set_tab_scroll_x(controller.tab_scroll_x());
    app.set_tabs_overflow(controller.tabs_overflow());
    app.set_can_scroll_left(controller.can_scroll_left());
    app.set_can_scroll_right(controller.can_scroll_right());
}

/// Shows the notification queue's visible toast and arms
/// one single-shot timer at its deadline. The timer re-enters this function,
/// whose expiry check closes only a toast whose own deadline has passed, so
/// a timer armed for an earlier toast never closes a later one.
pub fn push_toast(
    app: &AppWindow,
    controller: &Arc<Mutex<AppController>>,
    toast_timer: &Rc<RefCell<Option<slint::Timer>>>,
) {
    TOAST_SLOT.with(|slot| *slot.borrow_mut() = Rc::downgrade(toast_timer));
    refresh_toast(app, controller);
}

thread_local! {
    /// The timer slot [`push_toast`] last armed, so a push that arrives from
    /// the event sink, which holds no slot of its own, arms the same one.
    static TOAST_SLOT: RefCell<std::rc::Weak<RefCell<Option<slint::Timer>>>> =
        const { RefCell::new(std::rc::Weak::new()) };
}

/// [`push_toast`] through the slot registered by the last call to it.
/// Pushes the center's count line and its rows, newest first.
fn push_notification_rows(app: &AppWindow, controller: &AppController) {
    let records = controller.notifications();
    let (selected, expanded) = controller.notification_selection();
    let rows: Vec<NotificationRowView> = records
        .iter()
        .rev()
        .map(|n| {
            let is_selected = selected == Some(n.id);
            let (crash_state, crash_error) = match &n.crash {
                None => ("", String::new()),
                Some(c) if c.acknowledged => ("acknowledged", String::new()),
                Some(c) if c.unavailable => ("unavailable", String::new()),
                Some(c) => match &c.error {
                    Some(error) => ("failed", error.clone()),
                    None => ("unacknowledged", String::new()),
                },
            };
            let message = n.message.as_str();
            NotificationRowView {
                id: i32::try_from(n.id).unwrap_or(i32::MAX),
                kind: kind_word(n.kind).into(),
                title: n.title.as_str().into(),
                context: crate::notifications::context_line(n).into(),
                message: message.into(),
                selected: is_selected,
                expanded: is_selected && expanded,
                crash_state: crash_state.into(),
                crash_error: crash_error.into(),
            }
        })
        .collect();
    let count_text = format!(
        "{} notification{}",
        records.len(),
        if records.len() == 1 { "" } else { "s" }
    );
    app.set_notification_count_text(count_text.into());
    sync_rows(app.get_notification_rows(), rows, |model| {
        app.set_notification_rows(model)
    });
}

fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Info => "info",
        Kind::Warning => "warning",
        Kind::Failure => "failure",
        Kind::Crash => "crash",
    }
}

/// Runs `act` on the controller, then pushes the notification views.
fn dispatch_notifications(
    controller: &Arc<Mutex<AppController>>,
    app_weak: &slint::Weak<AppWindow>,
    act: impl FnOnce(&mut AppController),
) {
    act(&mut controller.lock().unwrap());
    if let Some(app) = app_weak.upgrade() {
        refresh_toast(&app, controller);
    }
}

fn refresh_toast(app: &AppWindow, controller: &Arc<Mutex<AppController>>) {
    let (shown, wait, banners) = {
        let mut controller = lock_job_tick(controller);
        let now = Instant::now();
        controller.expire_toast(now);
        let banners = controller.take_native_notifications();
        let shown = controller
            .visible_toast()
            .map(|n| (n.id, kind_word(n.kind), n.title.clone(), n.url.is_some()));
        let wait = controller
            .toast_deadline()
            .map(|deadline| deadline.saturating_duration_since(now));
        (shown, wait, banners)
    };
    if !banners.is_empty() {
        crate::native_notify::spawn(banners);
    }
    match shown {
        Some((id, kind, title, has_page)) => {
            app.set_toast_id(i32::try_from(id).unwrap_or(i32::MAX));
            app.set_toast_kind(kind.into());
            app.set_toast_title(title.into());
            app.set_toast_link_label(
                if has_page {
                    "Open download page"
                } else {
                    "Open notification"
                }
                .into(),
            );
            app.set_toast_open(true);
        }
        None => app.set_toast_open(false),
    }
    {
        let controller = lock_job_tick(controller);
        app.set_notifications_unread(
            i32::try_from(controller.unread_notifications()).unwrap_or(i32::MAX),
        );
        let center_open = controller.notification_center_open();
        app.set_notification_center_open(center_open);
        if center_open {
            push_notification_rows(app, &controller);
        }
    }
    let Some(toast_timer) = TOAST_SLOT.with(|slot| slot.borrow().upgrade()) else {
        return;
    };
    let mut slot = toast_timer.borrow_mut();
    match wait {
        Some(wait) => {
            let app_weak = app.as_weak();
            let controller = controller.clone();
            slot.get_or_insert_with(slint::Timer::default).start(
                slint::TimerMode::SingleShot,
                wait,
                move || {
                    if let Some(app) = app_weak.upgrade() {
                        refresh_toast(&app, &controller);
                    }
                },
            );
        }
        None => {
            if let Some(timer) = slot.as_ref() {
                timer.stop();
            }
        }
    }
}

/// Pushes the run's current view onto the toolbar/bottom-bar properties --
/// the one place `ShellEvent::JobChanged` and the poll timer both write.
pub fn push_job(app: &AppWindow, view: &JobView) {
    app.set_toolbar_run_state(view.toolbar_run_state.as_str().into());
    app.set_stage_word(view.stage_word.as_str().into());
    app.set_step_text(view.step_text.as_str().into());
    app.set_bar_fraction(view.fraction);
    app.set_bar_tone(view.bar_tone.as_str().into());
    app.set_fuse_enabled(view.fuse_enabled);
    app.set_capture_error(view.capture_error.as_str().into());
    app.set_capture_resume_reason(view.resume_reason.as_str().into());
}

/// The sharpness ramp from the theme's five colour tokens, darkest stop
/// first: canvas surface, subtle accent, pressed accent, default accent,
/// primary text.
pub fn heat_ramp(stops: [slint::Color; 5]) -> job::HeatRamp {
    job::HeatRamp::new(stops.map(|c| [c.red(), c.green(), c.blue()]))
}

/// [`push_stage_view`] once `show_panes` has run: a Composite pane that now
/// holds an image lets a landed run's mosaic go in the same pass, so the
/// pane never shows neither.
fn push_stage_view_after_draw(
    app: &AppWindow,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Canvas,
    plane_draw: Option<PaneDraw>,
) {
    let mut controller = controller.lock().unwrap();
    if let (Some(renderer), Some(draw)) = (canvas.renderer.as_ref(), plane_draw.as_ref())
        && (renderer.placement(Pane::Composite, draw).is_some()
            || renderer.backdrop_placement(Pane::Composite, draw).is_some())
    {
        controller.composite_drawn(Instant::now());
    }
    push_stage_view(app, &controller);
}

/// The Composite pane's label and stage view as the properties the docked
/// window and the detached Composite window both take.
#[derive(Default)]
struct StageProps {
    label: String,
    card: (&'static str, &'static str),
    visible: bool,
    inset_only: bool,
    inset_visible: bool,
    mosaic_fading: bool,
    inset_fading: bool,
    source: slint::Image,
    heat: slint::Image,
    rect: (f32, f32, f32, f32),
    tiles: Vec<TileRect>,
}

/// One stage-view tile; each window's generated `StageTile` is built from it.
/// `key` is the tile's place in the image, which a zoom or pan does not move.
#[derive(Clone)]
struct TileRect {
    key: job::Rect,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    front: bool,
}

/// Sets `$props` on `$target`, a window with the `stage-*` properties, whose
/// tile type is the generated `StageTile` named by the path `$tile`.
macro_rules! apply_stage {
    ($target:expr, $props:expr, $($tile:ident)::+) => {{
        let (t, p) = (&$target, &$props);
        t.set_stage_card_title(p.card.0.into());
        t.set_stage_card_body(p.card.1.into());
        t.set_stage_visible(p.visible);
        t.set_stage_inset_only(p.inset_only);
        t.set_stage_inset_visible(p.inset_visible);
        t.set_stage_mosaic_fading(p.mosaic_fading);
        t.set_stage_inset_fading(p.inset_fading);
        set_image_if_changed(&t.get_stage_source(), p.source.clone(), |image| t.set_stage_source(image));
        set_image_if_changed(&t.get_stage_heat(), p.heat.clone(), |image| t.set_stage_heat(image));
        t.set_stage_image_x(p.rect.0);
        t.set_stage_image_y(p.rect.1);
        t.set_stage_image_w(p.rect.2);
        t.set_stage_image_h(p.rect.3);
        let tiles: Vec<(job::Rect, $($tile)::+)> = p
            .tiles
            .iter()
            .map(|r| {
                let tile = $($tile)::+ {
                    x: r.x,
                    y: r.y,
                    width: r.width,
                    height: r.height,
                    front: r.front,
                };
                (r.key, tile)
            })
            .collect();
        let updates = sync_keyed_rows(t.get_stage_tiles(), tiles, |model| {
            t.set_stage_tiles(model)
        });
        record_timing(TimingCounter::RowUpdates, updates as u64);
    }};
}

/// The live run's stage view, placed over the pane the way the composite
/// itself is, so the stage image follows the shared zoom and pan; everything
/// is empty while no run shows one.
fn stage_props(controller: &AppController) -> StageProps {
    let mut props = StageProps {
        label: "Composite".to_string(),
        ..StageProps::default()
    };
    match controller.stage_view(Instant::now()) {
        Some(job::StageView::Inset { pixels, fading }) => {
            props.inset_only = true;
            props.inset_fading = fading;
            props.inset_visible = true;
            props.visible = true;
            props.heat = source_preview_image(Some(&pixels));
        }
        Some(job::StageView::Picture(stage)) => {
            if let Some(draw) = controller.plane_draw() {
                props.label = truncate_pane_label(&stage.label);
                let extent = stage.extent;
                let (x, y, w, h) = draw.place((extent.x, extent.y, extent.width, extent.height));
                // Whole-pixel edges keep the one-pixel grid lines crisp, and
                // tiles that share an edge round it the same way.
                let scale = |v: u32, origin: f32, size: f32, over: u32| {
                    (origin + size * v as f32 / over.max(1) as f32).round()
                };
                props.tiles = stage
                    .tiles
                    .iter()
                    .map(|mark| {
                        let r = mark.rect;
                        let x0 = scale(r.x, x, w, extent.width);
                        let y0 = scale(r.y, y, h, extent.height);
                        TileRect {
                            key: r,
                            x: x0,
                            y: y0,
                            width: scale(r.x + r.width, x, w, extent.width) - x0,
                            height: scale(r.y + r.height, y, h, extent.height) - y0,
                            front: mark.front,
                        }
                    })
                    .collect();
                props.source = source_preview_image(Some(&stage.pixels));
                props.heat = source_preview_image(stage.inset.as_ref());
                props.rect = (x, y, w, h);
                props.mosaic_fading = stage.fading;
                props.inset_fading = stage.inset_fading;
                props.inset_visible = stage.inset.is_some();
                props.visible = true;
            }
        }
        Some(job::StageView::Placeholder { title, body }) => props.card = (title, body),
        None => {}
    }
    props
}

/// Pushes the live run's stage view and the Composite pane's label to the
/// docked window and, while the Composite pane is detached, to its window.
pub fn push_stage_view(app: &AppWindow, controller: &AppController) {
    let _push = measurement_scope("gui_stage_view_push");
    let props = stage_props(controller);
    app.set_composite_label(props.label.as_str().into());
    apply_stage!(app, props, focusforge_ui::StageTile);
    if controller.detached_pane() == Some(PaneSource::Composite) {
        COMPARISON_WINDOW.with(|slot| {
            if let Some(window) = slot.borrow().as_ref() {
                window.set_pane_label(props.label.as_str().into());
                apply_stage!(window, props, comparison::StageTile);
            }
        });
    }
}

/// What the job poll timer did on this thread since the last
/// [`take_job_tick_counts`].
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JobTickCounts {
    /// Controller lock takes by the tick and its toast refresh.
    pub locks: u64,
    /// Toast refreshes the tick started.
    pub toast_refreshes: u64,
    /// Ticks that pushed the settings, images, Performance and Storage
    /// views of a landed run.
    pub landing_pushes: u64,
}

thread_local! {
    static JOB_TICK_COUNTS: Cell<JobTickCounts> = const {
        Cell::new(JobTickCounts {
            locks: 0,
            toast_refreshes: 0,
            landing_pushes: 0,
        })
    };
}

/// Returns this thread's [`JobTickCounts`] and resets them.
#[doc(hidden)]
pub fn take_job_tick_counts() -> JobTickCounts {
    JOB_TICK_COUNTS.with(Cell::take)
}

fn count_job_tick(bump: impl FnOnce(&mut JobTickCounts)) {
    JOB_TICK_COUNTS.with(|cell| {
        let mut counts = cell.get();
        bump(&mut counts);
        cell.set(counts);
    });
}

/// Locks the controller for the job tick, counting the take and measuring
/// the wait for it.
fn lock_job_tick(controller: &Arc<Mutex<AppController>>) -> MutexGuard<'_, AppController> {
    count_job_tick(|counts| counts.locks += 1);
    let _wait = measurement_scope("gui_job_tick_lock");
    controller.lock().unwrap()
}

/// Installs a repeating timer, on the window's own clock ([`job::POLL`]),
/// that polls the live run's progress onto the toolbar/bottom-bar
/// properties, opens the failure toast the moment a run fails, and stops
/// itself once the run settles -- what `Fuse stack`/`Retry` starts, and the
/// only place [`AppController::settle_job`] is called from. A completed run
/// pushes the projects and repaints regardless of which tab it ran against;
/// `repaint`'s own reconcile decides whether its planes belong on screen.
fn start_job_timer(
    app_weak: slint::Weak<AppWindow>,
    controller: Arc<Mutex<AppController>>,
    canvas: Rc<RefCell<Canvas>>,
    job_timer: Rc<RefCell<Option<slint::Timer>>>,
    toast_timer: Rc<RefCell<Option<slint::Timer>>>,
) {
    let timer = slint::Timer::default();
    let timer_slot = job_timer.clone();
    let last_toast = Cell::new(None);
    let was_live = Cell::new(true);
    timer.start(slint::TimerMode::Repeated, job::POLL, move || {
        let _poll = measurement_scope("gui_job_poll");
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        record_timing(TimingCounter::JobPolls, 1);
        let exact_idle = canvas.borrow().exact_idle();
        lock_job_tick(&controller).relax_admission(exact_idle, Instant::now());
        let settled = lock_job_tick(&controller).settle_job();
        if settled.is_some() {
            push_projects(&app, &controller);
            repaint(&app, &controller, &canvas);
        }
        let (view, toast) = {
            let mut controller = lock_job_tick(&controller);
            (controller.job_view_if_changed(), controller.toast_key())
        };
        // A toast that expires meanwhile is closed by its own timer.
        if last_toast.replace(Some(toast)) != Some(toast) {
            count_job_tick(|counts| counts.toast_refreshes += 1);
            push_toast(&app, &controller, &toast_timer);
        }
        let live = lock_job_tick(&controller).work_pending();
        if let Some(view) = view {
            push_job(&app, &view);
        }
        // Checked before the push: the tick that finds the inset's time up
        // drops it, clears it from the pane and may stop the timer.
        let inset_pending = lock_job_tick(&controller).inset_pending(Instant::now());
        push_stage_view(&app, &lock_job_tick(&controller));
        push_projects_overlay(&app, &lock_job_tick(&controller));
        push_divergence(&app, &lock_job_tick(&controller));
        // Once per landing: a queued run that goes live re-arms it.
        if was_live.replace(live) && !live {
            count_job_tick(|counts| counts.landing_pushes += 1);
            // The run just settled -- the moment the images/settings panels'
            // own whole-panel disable must lift again.
            {
                let controller = lock_job_tick(&controller);
                push_settings_panel(&app, &controller);
                push_images_panel(&app, &controller);
            }
            if app.get_settings_open() {
                let section = app.get_settings_section();
                if section.as_str() == SettingsSection::Performance.slug() {
                    // The finished run's backend line replaces the one on show.
                    push_performance_view(&app, &controller);
                } else if section.as_str() == SettingsSection::Storage.slug() {
                    // The finished run lifts the clear's refusal.
                    push_storage_view(&app, &controller);
                }
            }
        }
        if !live
            && !inset_pending
            && let Some(t) = timer_slot.borrow().as_ref()
        {
            t.stop();
        }
    });
    *job_timer.borrow_mut() = Some(timer);
}

/// Starts the job poll timer when an answer to a dialog left a run live or
/// queued -- the fuse question's answers start one from a dialog callback.
fn poll_if_work_pending(
    app_weak: &slint::Weak<AppWindow>,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
    job_timer: &Rc<RefCell<Option<slint::Timer>>>,
    toast_timer: &Rc<RefCell<Option<slint::Timer>>>,
) {
    if controller.lock().unwrap().work_pending() {
        start_job_timer(
            app_weak.clone(),
            controller.clone(),
            canvas.clone(),
            job_timer.clone(),
            toast_timer.clone(),
        );
    }
}

/// Polls [`AppController::load_in_flight`], opening each `queued` path once
/// the one before it settles, then repaints -- the sink that settles a load
/// cannot reach the canvas. Replaces (and so stops) any timer in `slot`.
pub fn start_load_timer(
    app_weak: slint::Weak<AppWindow>,
    controller: Arc<Mutex<AppController>>,
    canvas: Rc<RefCell<Canvas>>,
    slot: &Rc<RefCell<Option<slint::Timer>>>,
    queued: Vec<PathBuf>,
) {
    let mut queued = queued.into_iter();
    let timer_slot = slot.clone();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, job::POLL, move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if controller.lock().unwrap().load_in_flight() {
            return;
        }
        if let Some(next) = queued.next() {
            controller
                .lock()
                .unwrap()
                .open_paths(std::slice::from_ref(&next));
            return;
        }
        repaint(&app, &controller, &canvas);
        if let Some(t) = timer_slot.borrow().as_ref() {
            t.stop();
        }
    });
    *slot.borrow_mut() = Some(timer);
}

/// `RowKind`'s own string reading -- the settings panel's `.slint` side
/// branches on this, never on a `ParamKind` or an algorithm id.
fn row_kind_str(kind: RowKind) -> &'static str {
    match kind {
        RowKind::SectionHeading => "heading",
        RowKind::Picker => "picker",
        RowKind::LinearFloat => "linear-float",
        RowKind::LogFloat => "log-float",
        RowKind::Int => "int",
        RowKind::Bool => "bool",
        RowKind::Enum => "enum",
        RowKind::Error => "error",
        RowKind::ResetAll => "reset-all",
        RowKind::More => "more",
        RowKind::MoreEnd => "more-end",
    }
}

/// `HeadingState`'s own string reading, matching `FFSectionHeading`'s
/// `provenance` property.
fn heading_state_str(state: HeadingState) -> &'static str {
    match state {
        HeadingState::Default => "default",
        HeadingState::Explicit => "explicit",
        HeadingState::Pending => "pending",
    }
}

/// Brings the live `VecModel` behind `existing` to `rows` in place: trims or
/// extends its tail and calls `set_row_data` only where a row differs, so an
/// unchanged row keeps its element tree -- a fresh model would rebuild every
/// row's tree and drop a `TouchArea` mid-gesture. Any other model is replaced
/// through `install`. Returns how many rows were notified.
fn sync_rows<T: Clone + PartialEq + 'static>(
    existing: slint::ModelRc<T>,
    rows: Vec<T>,
    install: impl FnOnce(slint::ModelRc<T>),
) -> usize {
    let Some(model) = existing.as_any().downcast_ref::<slint::VecModel<T>>() else {
        let count = rows.len();
        install(std::rc::Rc::new(slint::VecModel::from(rows)).into());
        return count;
    };
    let mut updates = 0;
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
        updates += 1;
    }
    for (i, row) in rows.into_iter().enumerate() {
        if i >= model.row_count() {
            model.push(row);
            updates += 1;
        } else if model.row_data(i).as_ref() != Some(&row) {
            model.set_row_data(i, row);
            updates += 1;
        }
    }
    updates
}

/// `existing` brought to `rows` by [`sync_rows`], or a fresh model in its place.
fn synced<T: Clone + PartialEq + 'static>(
    existing: slint::ModelRc<T>,
    rows: Vec<T>,
) -> slint::ModelRc<T> {
    let mut model = existing.clone();
    sync_rows(existing, rows, |fresh| model = fresh);
    model
}

/// A `VecModel` that remembers each row's key.
struct KeyedRows<K, T> {
    keys: RefCell<Vec<K>>,
    rows: slint::VecModel<T>,
}

impl<K: 'static, T: Clone + 'static> slint::Model for KeyedRows<K, T> {
    type Data = T;

    fn row_count(&self) -> usize {
        self.rows.row_count()
    }

    fn row_data(&self, row: usize) -> Option<T> {
        self.rows.row_data(row)
    }

    fn set_row_data(&self, row: usize, data: T) {
        self.rows.set_row_data(row, data);
    }

    fn model_tracker(&self) -> &dyn slint::ModelTracker {
        self.rows.model_tracker()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// [`sync_rows`] for rows with an identity: a row whose key left the list is
/// removed and a row with a new key is inserted where it belongs, so the rows
/// after it keep their element trees instead of each taking its neighbour's
/// content. Row order equals `rows`. Returns removals plus insertions plus
/// rows set.
fn sync_keyed_rows<K: PartialEq + 'static, T: Clone + PartialEq + 'static>(
    existing: slint::ModelRc<T>,
    rows: Vec<(K, T)>,
    install: impl FnOnce(slint::ModelRc<T>),
) -> usize {
    let Some(model) = existing.as_any().downcast_ref::<KeyedRows<K, T>>() else {
        let count = rows.len();
        let (keys, rows): (Vec<K>, Vec<T>) = rows.into_iter().unzip();
        install(
            Rc::new(KeyedRows {
                keys: RefCell::new(keys),
                rows: slint::VecModel::from(rows),
            })
            .into(),
        );
        return count;
    };
    let mut keys = model.keys.borrow_mut();
    let len = rows.len();
    let mut updates = 0;
    for (i, (key, row)) in rows.into_iter().enumerate() {
        // Every row before `i` is settled, so `keys` holds at least `i` keys.
        match keys[i..].iter().position(|k| *k == key) {
            Some(stale) => {
                for _ in 0..stale {
                    keys.remove(i);
                    model.rows.remove(i);
                }
                updates += stale;
                if model.rows.row_data(i).as_ref() != Some(&row) {
                    model.rows.set_row_data(i, row);
                    updates += 1;
                }
            }
            None => {
                keys.insert(i, key);
                model.rows.insert(i, row);
                updates += 1;
            }
        }
    }
    while model.rows.row_count() > len {
        model.rows.remove(model.rows.row_count() - 1);
        updates += 1;
    }
    keys.truncate(len);
    updates
}

fn sync_image_rows(
    existing: slint::ModelRc<GeneratedImageRow>,
    rows: Vec<GeneratedImageRow>,
    install: impl FnOnce(slint::ModelRc<GeneratedImageRow>),
) -> usize {
    let Some(model) = existing
        .as_any()
        .downcast_ref::<slint::VecModel<GeneratedImageRow>>()
    else {
        let count = rows.len();
        install(std::rc::Rc::new(slint::VecModel::from(rows)).into());
        return count;
    };
    let mut updates = 0;
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
        updates += 1;
    }
    for (index, row) in rows.into_iter().enumerate() {
        if index >= model.row_count() {
            model.push(row);
            updates += 1;
        } else if let Some(previous) = model.row_data(index)
            && (previous.kind != row.kind
                || previous.method != row.method
                || previous.strokes != row.strokes
                || previous.badges.iter().ne(row.badges.iter())
                || previous.collapsed != row.collapsed
                || previous.top != row.top
                || previous.height != row.height
                || previous.index != row.index
                || previous.chip != row.chip
                || previous.name != row.name
                || previous.time_text != row.time_text
                || previous.capture_stamp != row.capture_stamp
                || previous.excluded != row.excluded
                || previous.unresolved != row.unresolved
                || previous.selected != row.selected
                || previous.hovered != row.hovered
                || previous.focused != row.focused
                || previous.job_disabled != row.job_disabled
                || previous.preview_state != row.preview_state)
        {
            model.set_row_data(index, row);
            updates += 1;
        }
    }
    updates
}

/// `live` when it already lists exactly `strings`, a fresh model otherwise:
/// `ModelRc` equality is model identity, so only a kept model lets its row
/// compare equal.
fn retained_strings(
    live: Option<slint::ModelRc<slint::SharedString>>,
    strings: &[String],
) -> slint::ModelRc<slint::SharedString> {
    match live {
        Some(model)
            if model.row_count() == strings.len()
                && model.iter().zip(strings).all(|(a, b)| a.as_str() == b) =>
        {
            model
        }
        _ => std::rc::Rc::new(slint::VecModel::from(
            strings
                .iter()
                .map(slint::SharedString::from)
                .collect::<Vec<_>>(),
        ))
        .into(),
    }
}

/// Pushes the settings panel's rows through `sync_rows`, reusing each live
/// row's choice models while their strings are unchanged. The one place
/// `ShellEvent::SettingsChanged` is performed; also called from
/// `push_projects` so a tab switch or close rebuilds the panel for the
/// newly active tab. `pub` so a test can push a real, unmodified row set
/// and then edit one row's own text without going through a live event.
pub fn push_settings_panel(app: &AppWindow, controller: &AppController) {
    let _scope = measurement_scope("gui_settings_rows");
    let panel = controller.settings_panel();
    let existing = app.get_settings_rows();
    let rows: Vec<GeneratedSettingsRow> = panel
        .rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let live = existing.row_data(i);
            GeneratedSettingsRow {
                kind: row_kind_str(row.kind).into(),
                section: row.section.clone().into(),
                id: row.id.clone().into(),
                label: row.label.clone().into(),
                value_text: row.value_text.clone().into(),
                fraction: row.fraction,
                choices: retained_strings(live.as_ref().map(|r| r.choices.clone()), &row.choices),
                choice_ids: retained_strings(live.map(|r| r.choice_ids), &row.choice_ids),
                selected: row.selected.clone().into(),
                menu_open: row.menu_open,
                heading_state: heading_state_str(row.heading_state).into(),
                top: row.top,
                disabled: row.disabled,
                nested: row.nested,
                extent: row.extent,
            }
        })
        .collect();
    let updates = sync_rows(existing, rows, |model| app.set_settings_rows(model));
    record_timing(TimingCounter::RowUpdates, updates as u64);
    app.set_settings_content_height(panel.content_height);
    push_settings_scroll(app, &panel);
    app.set_settings_enabled(!controller.job_running() && controller.active_project().is_some());
}

/// Pushes the settings panel's scroll offset and sticky heading alone -- the
/// one place `ShellEvent::SettingsScrolled` is performed. Rows sit in content
/// space, so a scroll moves no row.
pub fn push_settings_scroll(app: &AppWindow, panel: &PanelModel) {
    app.set_settings_scroll_y(panel.scroll_y);
    let sticky = panel.sticky.map(|i| &panel.rows[i]);
    app.set_settings_sticky(SectionHeadView {
        visible: sticky.is_some(),
        section: sticky
            .map(|r| r.section.as_str())
            .unwrap_or_default()
            .into(),
        label: sticky.map(|r| r.label.as_str()).unwrap_or_default().into(),
        provenance: sticky
            .map(|r| heading_state_str(r.heading_state))
            .unwrap_or("default")
            .into(),
        push: panel.sticky_push,
    });
}

/// Characters of a name the dock's name column holds: about 142 px in the
/// list and large views, 88 px in the image list, at roughly 6 px a character.
fn image_row_name_max_chars(presentation: SourcePresentation) -> usize {
    match presentation {
        SourcePresentation::List | SourcePresentation::Large => 21,
        SourcePresentation::ImageList => 13,
    }
}

/// Characters of a name the Analytics row's 112 px name column holds.
const ANALYTICS_NAME_MAX_CHARS: usize = 16;

/// Pushes the `Images` panel's whole state -- [`push_settings_panel`]'s
/// twin.
pub fn push_images_panel(app: &AppWindow, controller: &AppController) {
    let _scope = measurement_scope("gui_image_rows");
    prune_source_preview_images();
    app.set_editor_enabled(controller.editor_enabled());
    let panel = controller.images_panel();
    let visible_rows = controller.visible_image_rows(&panel);
    let published = controller.published_image_rows(&panel);
    let name_max = image_row_name_max_chars(controller.source_presentation());
    let mut native_previews = std::collections::HashSet::new();
    let mut native_preview_bytes = 0_u64;
    let rows: Vec<GeneratedImageRow> = published
        .into_iter()
        .map(|index| (index, &panel.rows[index]))
        .map(|(index, row)| {
            let frame = row.kind == crate::images::RowKind::Frame;
            let source = visible_rows
                .contains(&index)
                .then(|| controller.row_preview_source(row))
                .flatten();
            let preview = source
                .as_ref()
                .and_then(|source| controller.source_preview(source));
            if let Some(pixels) = preview
                && native_previews.insert(Arc::as_ptr(pixels))
            {
                native_preview_bytes =
                    native_preview_bytes.saturating_add(pixels.rgba.len() as u64);
            }
            GeneratedImageRow {
                kind: match row.kind {
                    crate::images::RowKind::Frame => "frame",
                    crate::images::RowKind::Checkpoint => "checkpoint",
                    crate::images::RowKind::Hidden => "hidden",
                    crate::images::RowKind::ResultsHeading
                    | crate::images::RowKind::FramesHeading => "heading",
                }
                .into(),
                method: row.method.clone().into(),
                strokes: row.strokes.clone().into(),
                badges: slint::ModelRc::new(slint::VecModel::from(
                    row.badges
                        .iter()
                        .map(|badge| badge.as_str().into())
                        .collect::<Vec<slint::SharedString>>(),
                )),
                collapsed: row.collapsed,
                warning: slint::SharedString::new(),
                top: row.top,
                height: row.height,
                index: index as i32,
                chip: slint::Color::from_rgb_u8(row.chip[0], row.chip[1], row.chip[2]),
                name: if frame {
                    truncate_tail(&row.name, name_max)
                } else {
                    row.name.clone()
                }
                .into(),
                full_name: if frame {
                    row.name.clone()
                } else {
                    String::new()
                }
                .into(),
                time_text: row.trailing_text.clone().into(),
                capture_stamp: row.capture_stamp.clone().into(),
                excluded: row.excluded,
                unresolved: row.unresolved,
                selected: row.selected,
                hovered: false,
                focused: false,
                job_disabled: false,
                preview: source_preview_image(preview),
                preview_state: if let Some(source) = &source {
                    controller.source_preview_state(source, row.unresolved)
                } else if row.unresolved {
                    "missing"
                } else {
                    "loading"
                }
                .into(),
            }
        })
        .collect();
    let updates = sync_image_rows(app.get_images_rows(), rows, |model| {
        app.set_images_rows(model)
    });
    controller.set_published_preview_bytes(native_preview_bytes);
    record_timing(TimingCounter::RowUpdates, updates as u64);
    app.set_images_content_height(panel.content_height());
    app.set_images_list_viewport_y(-controller.images_scroll_y_in(panel.content_height()));
    app.set_images_header_text(panel.header_text.into());
    let sort = match controller.frame_sort() {
        Some(crate::images::FrameSort::Name) => "name",
        Some(crate::images::FrameSort::CaptureTime) => "capture-time",
        None => "",
    };
    app.set_images_sort(sort.into());
    app.set_images_sort_menu_open(controller.images_sort_menu_open());
    app.set_images_dragging_row(controller.dragging_row().map_or(-1, |i| i as i32));
    app.set_images_drag_offset(controller.drag_offset());
    app.set_images_drag_capture_active(controller.drag_capture_active());
    app.set_images_drag_target_row(controller.drag_target_row().map_or(-1, |i| i as i32));
    app.set_images_enabled(!controller.job_running());
    app.set_images_presentation(controller.source_presentation().slug().into());

    match controller.pending_frame_change() {
        Some(copy) => {
            let secondary = copy.secondary_label();
            let tertiary = copy.tertiary_label();
            app.set_frame_warning_open(true);
            app.set_frame_warning_title(copy.title.into());
            app.set_frame_warning_body(copy.body.into());
            app.set_frame_warning_info(copy.info.into());
            app.set_frame_warning_confirm_label(copy.confirm_label.into());
            app.set_frame_warning_secondary_label(secondary.into());
            app.set_frame_warning_tertiary_label(tertiary.into());
        }
        None => app.set_frame_warning_open(false),
    }
}

type PreviewImageCache = Vec<(
    std::sync::Weak<crate::source_previews::PreviewPixels>,
    slint::Image,
)>;

thread_local! {
    static SOURCE_PREVIEW_IMAGES: RefCell<PreviewImageCache> = const { RefCell::new(Vec::new()) };
    static EMPTY_SOURCE_PREVIEW_IMAGE: slint::Image = slint::Image::default();
}

fn source_preview_image(
    preview: Option<&Arc<crate::source_previews::PreviewPixels>>,
) -> slint::Image {
    let cached = SOURCE_PREVIEW_IMAGES.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.retain(|(weak, _)| weak.strong_count() > 0);
        preview.and_then(|preview| {
            cache
                .iter()
                .find(|(weak, _)| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(preview)))
                .map(|(_, image)| image.clone())
        })
    });
    if let Some(image) = cached {
        return image;
    }
    let Some(preview) = preview else {
        return EMPTY_SOURCE_PREVIEW_IMAGE.with(Clone::clone);
    };
    let mut buffer =
        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(preview.width, preview.height);
    buffer.make_mut_bytes().copy_from_slice(&preview.rgba);
    let image = slint::Image::from_rgba8(buffer);
    SOURCE_PREVIEW_IMAGES.with(|cache| {
        cache
            .borrow_mut()
            .push((Arc::downgrade(preview), image.clone()))
    });
    image
}

fn prune_source_preview_images() {
    SOURCE_PREVIEW_IMAGES.with(|cache| {
        cache
            .borrow_mut()
            .retain(|(weak, _)| weak.strong_count() > 0);
    });
}

/// Pushes the `Checkpoints` panel's whole state -- [`push_images_panel`]'s
/// twin.
pub fn push_checkpoint_panel(app: &AppWindow, controller: &mut AppController) {
    let _scope = measurement_scope("gui_checkpoint_rows");
    app.set_checkpoint_export_enabled(controller.export_enabled());
    let panel = controller.checkpoints_panel();
    let flash = controller.take_checkpoint_flash();
    // The fresh mark is part of a row's key: a row that loses it to a newer
    // row gets a new delegate, so its tint stops as the new row's starts.
    let rows: Vec<_> = panel
        .entries
        .iter()
        .map(|entry| {
            let id = entry.id.clone().or_else(|| entry.separator_label.clone());
            let key = (id, entry.fresh);
            let row = GeneratedCheckpointEntry {
                kind: if entry.separator_label.is_some() {
                    "separator".into()
                } else {
                    "row".into()
                },
                label: entry.separator_label.clone().unwrap_or_default().into(),
                algorithm: entry.algorithm.clone().into(),
                time_text: entry.time_text.clone().into(),
                top: entry.top,
                selected: entry.selected,
                flash: flash.is_some() && entry.fresh == flash,
                deletable: panel.row_count > 1,
            };
            (key, row)
        })
        .collect();
    let updates = sync_keyed_rows(app.get_checkpoint_rows(), rows, |model| {
        app.set_checkpoint_rows(model)
    });
    record_timing(TimingCounter::RowUpdates, updates as u64);
    // The separator whose band holds the offset stays pinned at the list's
    // top until the next separator's `top` reaches it, then slides out.
    let scroll_y = panel.scroll_y;
    let sticky = panel.entries.iter().find(|entry| {
        entry.separator_label.is_some()
            && entry.top <= scroll_y
            && entry.next_separator_top.is_none_or(|next| scroll_y < next)
    });
    app.set_checkpoint_sticky(sticky.map_or_else(CheckpointStickyView::default, |entry| {
        CheckpointStickyView {
            label: entry.separator_label.clone().unwrap_or_default().into(),
            y: entry.next_separator_top.map_or(0.0, |next| {
                (next - scroll_y - crate::checkpoints::SEPARATOR_HEIGHT).min(0.0)
            }),
            shown: true,
        }
    }));
    app.set_checkpoint_content_height(panel.content_height);
    app.set_checkpoint_scroll_y(panel.scroll_y);
}

/// The glyph the registry's icon `name` names; blank for a name with no
/// bundled glyph.
fn function_icon(name: &str) -> slint::Image {
    let svg: &[u8] = match name {
        "pipette" => include_bytes!("../../../assets/icons/pipette.svg"),
        _ => return slint::Image::default(),
    };
    slint::Image::load_from_svg_data(svg).expect("a bundled glyph is valid SVG")
}

/// Pushes the editor toolbar's own state -- one chip per editor function
/// and the undo, redo and save enablement -- the one place
/// `ShellEvent::EditorChanged` is performed.
pub fn push_editor_toolbar(app: &AppWindow, controller: &AppController) {
    let chips = controller
        .function_chips()
        .into_iter()
        .map(|chip| FunctionChipView {
            id: chip.id.to_string().into(),
            label: chip.label.into(),
            icon: chip.icon.map(function_icon).unwrap_or_default(),
            show_dot: chip.dot_diameter.is_some(),
            dot_diameter: chip.dot_diameter.unwrap_or_default(),
            value_text: chip.value_text.unwrap_or_default().into(),
            active: chip.active,
            muted: chip.muted,
            open: chip.open,
            temporary: chip.temporary,
        })
        .collect();
    sync_rows(app.get_function_chips(), chips, |model| {
        app.set_function_chips(model)
    });
    push_function_flyout(app, controller);
    push_function_search(app, controller);
    let view = controller.brush_toolbar_view();
    app.set_can_undo(view.can_undo);
    app.set_can_redo(view.can_redo);
    app.set_can_save_checkpoint(view.can_save_checkpoint);
    push_overlay_controls(app, controller);
}

/// Pushes the function search: whether it is available and open, its rows
/// grouped under upper-case headings, and the line shown when a query matches
/// nothing.
fn push_function_search(app: &AppWindow, controller: &AppController) {
    let available = controller.function_search_available();
    if app.get_function_search_available() != available {
        app.set_function_search_available(available);
        push_input_map_view(app, controller);
    }
    app.set_function_search_key_caps(
        Rc::new(slint::VecModel::from(
            controller
                .function_search_key_caps()
                .into_iter()
                .map(slint::SharedString::from)
                .collect::<Vec<_>>(),
        ))
        .into(),
    );
    app.set_function_search_open(controller.function_search_open());
    let groups = controller.function_search_groups();
    let query = controller.function_search_query().trim();
    let empty_text = if groups.is_empty() && !query.is_empty() {
        format!("No tools match \u{201c}{query}\u{201d}")
    } else {
        String::new()
    };
    app.set_function_search_empty_text(empty_text.into());
    app.set_function_search_footer_text(controller.function_search_footer().into());
    let groups = groups
        .into_iter()
        .map(|group| SearchGroupView {
            label: group.label.to_uppercase().into(),
            rows: Rc::new(slint::VecModel::from(
                group
                    .rows
                    .into_iter()
                    .map(|row| SearchRowView {
                        id: row.id.to_string().into(),
                        label: row.label.into(),
                        icon: row.icon.map(function_icon).unwrap_or_default(),
                        show_dot: row.dot_diameter.is_some(),
                        dot_diameter: row.dot_diameter.unwrap_or_default(),
                        key_caps: Rc::new(slint::VecModel::from(
                            row.key_caps
                                .into_iter()
                                .map(slint::SharedString::from)
                                .collect::<Vec<_>>(),
                        ))
                        .into(),
                        reason: row.reason.unwrap_or_default().into(),
                        muted: row.muted,
                        pinned: row.pinned,
                        pin_enabled: row.pin_enabled,
                        highlighted: row.highlighted,
                    })
                    .collect::<Vec<_>>(),
            ))
            .into(),
        })
        .collect();
    sync_rows(app.get_function_search_groups(), groups, |model| {
        app.set_function_search_groups(model)
    });
}

/// Pushes the open function flyout. When none is open the last content stays,
/// for the flyout to fold back with. The rows go through `sync_rows` so a
/// slider being dragged keeps its element.
fn push_function_flyout(app: &AppWindow, controller: &AppController) {
    let flyout = controller.open_flyout();
    app.set_function_flyout_open(flyout.is_some());
    let Some(flyout) = flyout else {
        return;
    };
    app.set_flyout_title(flyout.title.into());
    let caps: Vec<slint::SharedString> = flyout.key_caps.into_iter().map(Into::into).collect();
    app.set_flyout_key_caps(Rc::new(slint::VecModel::from(caps)).into());
    app.set_flyout_how_to(flyout.how_to.unwrap_or_default().into());
    app.set_flyout_notice_reason(flyout.notice.unwrap_or_default().into());
    app.set_flyout_locked(flyout.locked);
    let rows = flyout
        .rows
        .into_iter()
        .map(|row| GeneratedFlyoutRow {
            kind: row.kind.into(),
            id: row.id.into(),
            label: row.label.into(),
            value_text: row.value_text.into(),
            fraction: row.fraction,
            choices: Rc::new(slint::VecModel::from(
                row.choices
                    .into_iter()
                    .map(slint::SharedString::from)
                    .collect::<Vec<_>>(),
            ))
            .into(),
            selected: row.selected.into(),
            on: row.on,
        })
        .collect();
    sync_rows(app.get_flyout_rows(), rows, |model| {
        app.set_flyout_rows(model)
    });
}

/// Pushes the bottom bar's overlay controls: state, opacity readout and
/// whether the active tab has a fuse to draw over.
fn push_overlay_controls(app: &AppWindow, controller: &AppController) {
    let overlay = controller.overlay_view();
    app.set_overlay_available(controller.overlay_available());
    app.set_overlay_on(overlay.on);
    app.set_overlay_fraction(overlay.opacity);
    app.set_overlay_text(format!("{:.0}%", overlay.opacity * 100.0).into());
}

/// Pushes the brush cursor overlay's own view -- every repaint, since its
/// extent also depends on the active tab's current zoom, which
/// [`push_editor_toolbar`]'s own `EditorChanged` trigger does not cover.
fn push_brush_cursor(app: &AppWindow, controller: &AppController) {
    let Some(view) = controller.brush_cursor_view() else {
        app.set_cursor_extent(0.0);
        app.set_cursor_visible(false);
        return;
    };
    app.set_cursor_extent(view.extent);
    app.set_cursor_ring_commands(view.ring_commands.into());
    app.set_cursor_core_commands(view.core_commands.into());
    app.set_cursor_picking(view.picking);
    app.set_cursor_mode_tag(view.mode_tag.into());
    app.set_cursor_tag_origin(view.tag_origin);
    app.set_cursor_checkpoint_source(view.checkpoint_colour.is_some());
    app.set_cursor_pick_color(slint::Color::from_rgb_u8(
        view.pick_color[0],
        view.pick_color[1],
        view.pick_color[2],
    ));
    app.set_cursor_visible(cursor_hovered(app));
    app.set_cursor_frame_x(view.frame_position.0);
    app.set_cursor_frame_y(view.frame_position.1);
    app.set_cursor_composite_x(view.composite_position.0);
    app.set_cursor_composite_y(view.composite_position.1);
}

/// Opens the Keep/Discard dialog while the active tab holds a parked run,
/// naming its unaligned frames; closes it otherwise.
fn push_divergence(app: &AppWindow, controller: &AppController) {
    match controller.pending_divergence() {
        Some(names) => {
            app.set_divergence_body(job::divergence_body(names).into());
            app.set_divergence_open(true);
        }
        None => app.set_divergence_open(false),
    }
}

/// A converted card picture per thumbnail, keyed by the thumbnail's `Arc`:
/// a thumbnail changes only by being replaced, and the held `Weak` keeps its
/// address from being reused while it is cached.
type PictureCache = Vec<(std::sync::Weak<Thumbnail>, slint::Image)>;

thread_local! {
    /// The pictures of the cards the open overlay last showed.
    static PICTURES: RefCell<PictureCache> = const { RefCell::new(Vec::new()) };
}

/// A card picture as a Slint image -- the one place
/// `crate::overlay::Thumbnail` crosses into `slint::Image`: the `cached`
/// handle when this same thumbnail was converted before, a fresh conversion
/// otherwise. A blank 1x1 image with no picture yet -- `FFProjectCard` only
/// draws it when `has-picture` is set, so its content never shows.
fn thumbnail_image(thumbnail: Option<&Arc<Thumbnail>>, cached: &PictureCache) -> slint::Image {
    let Some(thumbnail) = thumbnail else {
        return slint::Image::default();
    };
    if let Some((_, image)) = cached
        .iter()
        .find(|(weak, _)| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(thumbnail)))
    {
        return image.clone();
    }
    let _scope = measurement_scope("gui_thumbnail");
    let mut buffer =
        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(thumbnail.width, thumbnail.height);
    buffer.make_mut_bytes().copy_from_slice(&thumbnail.rgba);
    record_timing(TimingCounter::ThumbnailBytes, thumbnail.rgba.len() as u64);
    slint::Image::from_rgba8(buffer)
}

/// Pushes the Live stack tab's settings, its NEXT RUN rows and the toolbar's
/// frame count.
pub fn push_live_stack(app: &AppWindow, controller: &AppController) {
    push_rig(app, controller);
    push_live_panes(app, controller);
    push_live_frames(app, controller);
    push_live_run_card(app, controller);
    push_jog_bar(app, controller);
    let Some(view) = controller.live_settings_view() else {
        return;
    };
    let range = |field: &live_stack::RangeFieldView| LiveRangeField {
        text: field.text.as_str().into(),
        invalid: field.invalid,
    };
    let timing: Vec<LiveTimingRow> = view
        .timing
        .iter()
        .map(|(id, field)| LiveTimingRow {
            id: id.as_str().into(),
            label: field.label.as_str().into(),
            text: field.text.as_str().into(),
            error: field.error.as_str().into(),
        })
        .collect();
    let summary: Vec<RunSummaryRow> = view
        .summary
        .iter()
        .map(|(label, value)| RunSummaryRow {
            label: label.as_str().into(),
            value: value.as_str().into(),
            ..RunSummaryRow::default()
        })
        .collect();
    app.set_live_info(LiveInfo {
        position: view.info.position.as_str().into(),
        chip: view.info.chip.into(),
        connected: view.info.connected,
        frames: view.info.frames.as_str().into(),
        duration: view.info.duration.as_str().into(),
        depth_range: view.info.depth_range.as_str().into(),
        plan_error: view.info.plan_error.as_str().into(),
    });
    // The rows are updated in place: a fresh model would drop the focused field.
    let shown = app.get_live_settings();
    app.set_live_settings(LiveSettings {
        start: range(&view.start),
        end: range(&view.end),
        step: range(&view.step),
        step_caption: view.step_caption.as_str().into(),
        find_range: LiveFindRange {
            available: view.find_range.available,
            refusal: view.find_range.refusal.as_str().into(),
            open: view.find_range.open,
            state: view.find_range.state.into(),
            from: range(&view.find_range.from),
            to: range(&view.find_range.to),
            step: range(&view.find_range.step),
            search_enabled: view.find_range.search_enabled,
            swept: view.find_range.swept.as_str().into(),
            fraction: view.find_range.fraction,
            subject: view.find_range.subject.as_str().into(),
            proposal: view.find_range.proposal.as_str().into(),
            error: view.find_range.error.as_str().into(),
        },
        turntable: view
            .turntable
            .as_ref()
            .map_or_else(LiveTurntable::default, |t| {
                let field = |index: usize| {
                    t.fields
                        .get(index)
                        .map_or_else(LiveTurntableField::default, |f| LiveTurntableField {
                            id: f.id.as_str().into(),
                            label: f.label.as_str().into(),
                            text: f.text.as_str().into(),
                            invalid: f.invalid,
                        })
                };
                LiveTurntable {
                    shown: true,
                    caption: t.caption.as_str().into(),
                    unit: t.unit.as_str().into(),
                    start: field(0),
                    step: field(1),
                    count: field(2),
                    stacks_at: t.stacks_at.as_str().into(),
                    error: t.error.as_str().into(),
                }
            }),
        timing: synced(shown.timing, timing),
        reshoot_label: view.reshoot_label.as_str().into(),
        reshoot_text: view.reshoot_passes.to_string().into(),
        reshoot_can_decrement: view.reshoot_can_decrement,
        reshoot_can_increment: view.reshoot_can_increment,
        align_frames: view.align_frames,
        output_folder: view.output_folder.as_str().into(),
        output_folder_invalid: view.output_folder_refusal.is_some(),
        output_folder_note: if view.output_folder_missing {
            "Created at start".into()
        } else {
            slint::SharedString::new()
        },
        summary: synced(shown.summary, summary),
    });
}

/// Pushes the card of the running or ended capture.
fn push_live_run_card(app: &AppWindow, controller: &AppController) {
    let card = controller.live_run_card().unwrap_or_default();
    let shown = app.get_live_run_card();
    // A list with another number of rows starts at its first one.
    if card.rows.len() != shown.gaps.row_count() {
        app.set_live_run_gaps_viewport_y(0.0);
    }
    if card.positions.len() != shown.positions.row_count() {
        app.set_live_run_positions_viewport_y(0.0);
    }
    let paragraphs = |texts: Vec<String>| -> Vec<RunSummaryLine> {
        let muted = |text: String| RunSummaryLine {
            text: text.into(),
            muted: true,
        };
        texts.into_iter().map(muted).collect()
    };
    let rows: Vec<RunSummaryGap> = card
        .rows
        .into_iter()
        .map(|row| match row {
            CardRow::Heading(heading) | CardRow::Note(heading) => RunSummaryGap {
                heading: heading.into(),
                ..RunSummaryGap::default()
            },
            CardRow::Gap { flag, range } => RunSummaryGap {
                tag: gap_tag(flag),
                range: range.into(),
                ..RunSummaryGap::default()
            },
        })
        .collect();
    app.set_live_run_card(LiveRunCard {
        heading: card.heading.into(),
        status_icon: card.icon.into(),
        title: card.title.into(),
        quiet_title: card.progress,
        lines: synced(shown.lines, paragraphs(card.lines)),
        positions: synced(
            shown.positions,
            card.positions.into_iter().map(Into::into).collect(),
        ),
        gaps: synced(shown.gaps, rows),
        gap_lines_shown: card.rows_shown as i32,
        closing_lines: synced(shown.closing_lines, paragraphs(card.closing)),
    });
}

fn gap_tag(flag: live_stack::GapFlag) -> GapTag {
    let [red, green, blue] = flag.color;
    GapTag {
        number: flag.number.to_string().into(),
        color: slint::Color::from_rgb_u8(red, green, blue),
    }
}

/// Pushes the Live stack tab's list of shots, and whether the next
/// run's summary stands over the tabs.
fn push_live_frames(app: &AppWindow, controller: &AppController) {
    app.set_live_next_run_shown(controller.live_next_run_shown());
    let list = controller.live_frame_list();
    // A shorter list is a new one: it starts at its top and follows its end.
    if list.rows.len() < app.get_live_frames().row_count() {
        app.set_live_frames_viewport_y(0.0);
        app.set_live_frames_at_end(true);
    }
    let grey = job::source_color(job::NO_SOURCE, 0);
    let color = |[red, green, blue]: [u8; 3]| slint::Color::from_rgb_u8(red, green, blue);
    let name_max = image_row_name_max_chars(SourcePresentation::List);
    let rows: Vec<GeneratedImageRow> = list
        .rows
        .iter()
        .enumerate()
        .map(|(index, row)| GeneratedImageRow {
            kind: "frame".into(),
            index: index as i32,
            top: index as f32 * ROW_HEIGHT,
            height: ROW_HEIGHT,
            chip: color(grey),
            name: truncate_tail(&row.name, name_max).into(),
            full_name: row.name.as_str().into(),
            time_text: row.rail.as_str().into(),
            warning: row.warning.as_str().into(),
            ..GeneratedImageRow::default()
        })
        .collect();
    let flags: Vec<slint::ModelRc<GapTag>> = list
        .rows
        .iter()
        .map(|row| {
            let tags: Vec<GapTag> = row.flags.iter().copied().map(gap_tag).collect();
            Rc::new(slint::VecModel::from(tags)).into()
        })
        .collect();
    app.set_live_frames_content_height(rows.len() as f32 * ROW_HEIGHT);
    app.set_live_frames(synced(app.get_live_frames(), rows));
    app.set_live_frame_flags(Rc::new(slint::VecModel::from(flags)).into());
    app.set_live_frames_header(list.header.into());
    app.set_live_frames_note(list.note.into());
}

/// Pushes the Live stack tab's jog bar and the rail message beside it.
fn push_jog_bar(app: &AppWindow, controller: &AppController) {
    let view = controller.jog_bar_view();
    let (message, tone) = view.message();
    app.set_rail_message(message.into());
    app.set_rail_tone(tone.into());
    app.set_jog_bar(JogBarView {
        idle: view.idle,
        sweeping: view.sweeping,
        moving: view.moving,
        coarse_label: view.coarse_label.as_str().into(),
        fine_label: view.fine_label.as_str().into(),
        fine: view.fine,
        goto_mode: view.goto_mode,
        goto_available: view.goto_available,
        start_enabled: view.start_enabled,
        end_enabled: view.end_enabled,
        start_current: view.start_current,
        end_current: view.end_current,
        menu_open: controller.jog_mode_menu_open(),
        warning_open: controller.move_warning_open(),
    });
}

/// Pushes the rig header, its popover and the driver confirmation.
fn push_rig(app: &AppWindow, controller: &AppController) {
    let view = controller.rig().view();
    let profiles: Vec<RigProfileRow> = view
        .profiles
        .iter()
        .map(|(name, dot, chosen)| RigProfileRow {
            name: name.as_str().into(),
            dot: (*dot).into(),
            chosen: *chosen,
        })
        .collect();
    let (driver_path, driver_hash) = view.driver.clone().unwrap_or_default();
    app.set_rig(RigView {
        dot: view.dot.into(),
        name: view.name.as_str().into(),
        status: view.status.as_str().into(),
        failed: view.failed,
        action: view.action.into(),
        action_enabled: view.action_enabled,
        menu_open: controller.rig_menu_open(),
        chosen: view.chosen,
        connected: view.connected,
        backend: view.backend.as_str().into(),
        error_title: view.error_title.as_str().into(),
        error_message: view.error_message.as_str().into(),
        profiles: Rc::new(slint::VecModel::from(profiles)).into(),
        test_enabled: view.test_enabled,
        can_create: view.can_create,
        locked: view.locked,
        driver_open: view.driver.is_some(),
        driver_path: driver_path.into(),
        driver_hash: driver_hash.into(),
    });
    let test = controller.rig().shown_test();
    let steps: Vec<TestStepView> = test
        .map(crate::rig::TestRun::rows)
        .unwrap_or_default()
        .into_iter()
        .map(|row| TestStepView {
            state: row.state.into(),
            name: row.name.into(),
            detail: row.detail.into(),
        })
        .collect();
    app.set_rig_test(RigTestView {
        open: test.is_some(),
        running: test.is_some_and(crate::rig::TestRun::running),
        steps: Rc::new(slint::VecModel::from(steps)).into(),
        outcome: test
            .map(crate::rig::TestRun::outcome_text)
            .unwrap_or_default()
            .into(),
        outcome_tone: test.map_or("", crate::rig::TestRun::outcome_tone).into(),
        refusal: test
            .and_then(|t| t.refusal.as_deref())
            .unwrap_or_default()
            .into(),
    });
    app.set_test_close_open(controller.test_close_open());
    push_rig_editor(app, controller, &view);
}

/// Pushes what the Live stack panes hold: which has a picture, why no preview
/// runs, and where the composite's picture ends.
fn push_live_panes(app: &AppWindow, controller: &AppController) {
    let draw = controller.plane_draw();
    app.set_live_frame_ready(
        controller.live_frame().is_some() && controller.frame_draw().is_some(),
    );
    app.set_live_composite_ready(controller.live_planes().is_some());
    app.set_live_preview_reason(controller.live_preview_reason().unwrap_or_default().into());
    app.set_live_preview_stopped(controller.live_preview_stopped());
    app.set_live_preview_aligned(controller.live_preview_aligned());
    COMPARISON_WINDOW.with(|slot| {
        if let Some(window) = slot.borrow().as_ref() {
            window.set_live_preview_reason(app.get_live_preview_reason());
        }
    });
    app.set_live_image_bottom(draw.map_or(0.0, |draw| draw.crop.1 + draw.crop.3));
    push_gap_marks(app, &controller.live_gap_marks());
}

/// Sets `marks` on both windows; each shows them while it holds the Composite.
fn push_gap_marks(app: &AppWindow, marks: &live_stack::GapMarks) {
    macro_rules! set {
        ($window:expr, $($module:ident)::+) => {{
            let cell = |mark: &live_stack::GapCell| {
                let ((x, y, width, height), [red, green, blue]) = (mark.rect, mark.color);
                $($module)::+::GapCellMark {
                    x,
                    y,
                    width,
                    height,
                    color: slint::Color::from_rgb_u8(red, green, blue),
                }
            };
            let cells: Vec<_> = marks.cells.iter().map(cell).collect();
            let labels: Vec<_> = marks
                .labels
                .iter()
                .map(|label| $($module)::+::GapLabelMark {
                    anchor: cell(&label.anchor),
                    top: label.top,
                    number: label.number.to_string().into(),
                    text: label.words.as_str().into(),
                })
                .collect();
            $window.set_live_gap_cells(Rc::new(slint::VecModel::from(cells)).into());
            $window.set_live_gap_labels(Rc::new(slint::VecModel::from(labels)).into());
        }};
    }
    set!(app, focusforge_ui);
    COMPARISON_WINDOW.with(|slot| {
        if let Some(window) = slot.borrow().as_ref() {
            set!(window, comparison);
        }
    });
}

/// Pushes the Rig settings overlay over the chosen profile's connection.
fn push_rig_editor(app: &AppWindow, controller: &AppController, rig: &crate::rig::RigHeaderView) {
    app.set_start_capture_reason(controller.start_capture_reason().unwrap_or_default().into());
    push_device_choice(app, controller);
    let Some(editor) = controller.rig().editor() else {
        app.set_rig_editor(RigEditorView::default());
        return;
    };
    let model = |items: Vec<slint::SharedString>| -> slint::ModelRc<slint::SharedString> {
        Rc::new(slint::VecModel::from(items)).into()
    };
    // The rows are updated in place: a fresh model would drop the focused field.
    let shown = app.get_rig_editor();
    let columns: Vec<RigColumnView> = Column::ALL
        .into_iter()
        .enumerate()
        .map(|(i, column)| {
            let before = shown.columns.row_data(i).unwrap_or_default();
            let kinds = RigEditor::kind_choices(column);
            let mut group = None;
            let fields: Vec<RigFieldView> = editor
                .fields(column)
                .into_iter()
                .map(|field| {
                    let heading = if group == Some(field.group) {
                        String::new()
                    } else {
                        editor.heading(column, field.group)
                    };
                    group = Some(field.group);
                    let segments = field.segments();
                    let session = controller.rig();
                    let auto = field.auto() == Some(true);
                    let searching = session.device_searching(column, field.id());
                    let (note, note_failed) =
                        session.device_line(column, field.id()).unwrap_or_default();
                    RigFieldView {
                        id: field.id().into(),
                        heading: heading.into(),
                        label: field.label.as_str().into(),
                        unit: field.unit.as_str().into(),
                        text: if auto {
                            field.automatic_text()
                        } else {
                            field.text.clone()
                        }
                        .into(),
                        error: field.error.as_deref().unwrap_or_default().into(),
                        required: field.required(),
                        control: match field.control() {
                            Control::Segmented => "enum",
                            Control::Toggle => "toggle",
                            Control::Field => "field",
                        }
                        .into(),
                        selected: segments
                            .iter()
                            .find(|(id, _)| *id == field.text)
                            .map(|(_, label)| label.as_str())
                            .unwrap_or_default()
                            .into(),
                        segments: model(segments.iter().map(|(_, l)| l.as_str().into()).collect()),
                        on: field.text == "true",
                        removable: field.removable,
                        folder: field.folder(),
                        has_auto: field.auto().is_some(),
                        auto,
                        note: note.into(),
                        note_failed,
                        search: field.searchable() && !auto,
                        search_enabled: searching
                            || session.device_search_refusal(column, field.id()).is_none(),
                        searching,
                    }
                })
                .collect();
            let rows: Vec<RigSettingRowView> = editor
                .rows(column)
                .iter()
                .map(|row| RigSettingRowView {
                    key: row.key.as_str().into(),
                    text: row.text.as_str().into(),
                    added: row.added,
                    error: row.error.as_deref().unwrap_or_default().into(),
                })
                .collect();
            let enabled = editor.column_enabled(column);
            let missing = (column == Column::Rail && editor.kind(column).is_none())
                || editor.fields(column).iter().any(|field| field.missing());
            RigColumnView {
                name: column.field().into(),
                title: match column {
                    Column::Rail => "Rail",
                    Column::Trigger => "Trigger",
                    Column::Frames => "Frames",
                }
                .into(),
                number: (i + 1).to_string().into(),
                badge: match (enabled, missing) {
                    (false, _) => "waiting",
                    (true, true) => "missing",
                    (true, false) => "filled",
                }
                .into(),
                enabled,
                kind: editor.kind(column).unwrap_or_default().into(),
                kind_label: editor.kind_name(column).into(),
                choices: model(kinds.iter().map(|(_, name)| name.as_str().into()).collect()),
                choice_ids: model(kinds.iter().map(|(id, _)| id.as_str().into()).collect()),
                error: editor.kind_error(column).unwrap_or_default().into(),
                linked_note: if column == Column::Frames && editor.linked() {
                    editor.linked_note().into()
                } else {
                    "".into()
                },
                takes_rows: editor.takes_rows(column),
                fields: synced(before.fields, fields),
                rows: synced(before.rows, rows),
            }
        })
        .collect();
    let (footer, footer_failed) = match (
        editor.save_error.clone(),
        controller.rig().save_refusal(),
        editor.fill_in(),
    ) {
        (Some(error), ..) => (error, true),
        (None, Some(refusal), _) => (refusal, false),
        (None, None, fill_in) => (fill_in.unwrap_or_default(), false),
    };
    app.set_rig_editor(RigEditorView {
        open: true,
        new: editor.is_new(),
        title: if editor.is_new() {
            "New profile"
        } else {
            "Edit profile"
        }
        .into(),
        name: editor.name.as_str().into(),
        name_error: editor.name_error.as_deref().unwrap_or_default().into(),
        test_enabled: rig.test_enabled,
        columns: synced(shown.columns, columns),
        open_menu: controller.rig_settings_menu().into(),
        can_save: controller.rig().editor_can_save(),
        delete_enabled: !rig.locked,
        footer: footer.into(),
        footer_failed,
        delete_asked: controller.rig_delete_asked(),
    });
}

/// Pushes the "Choose a device" dialog over a pressed search's answer.
fn push_device_choice(app: &AppWindow, controller: &AppController) {
    let choice = controller.rig().device_choice();
    let rows = choice
        .map(crate::rig::DeviceChoice::rows)
        .unwrap_or_default();
    let column = |pick: fn(&(String, String, String)) -> &String| {
        let cells: Vec<slint::SharedString> = rows.iter().map(|row| pick(row).into()).collect();
        slint::ModelRc::new(slint::VecModel::from(cells))
    };
    app.set_device_choice_titles(column(|row| &row.0));
    app.set_device_choice_keys(column(|row| &row.1));
    app.set_device_choice_notes(column(|row| &row.2));
    app.set_device_choice_selected(choice.map_or("", |choice| choice.selected.as_str()).into());
    app.set_device_choice_open(choice.is_some());
}

thread_local! {
    static RIG_POLL: slint::Timer = slint::Timer::default();
}

/// Polls the rig worker while it has unanswered commands, the editor's device
/// search is running, or the live preview frames to write, pushing each change
/// reported.
pub fn arm_rig_poll(app_weak: &slint::Weak<AppWindow>, controller: &Arc<Mutex<AppController>>) {
    {
        let controller = controller.lock().unwrap();
        if !controller.rig().busy()
            && !controller.rig().searching()
            && !controller.live_preview_busy()
        {
            return;
        }
    }
    RIG_POLL.with(|timer| {
        if timer.running() {
            return;
        }
        let app_weak = app_weak.clone();
        let controller = controller.clone();
        timer.start(slint::TimerMode::Repeated, job::POLL, move || {
            let lock = measurement_scope("gui_timer_lock");
            let mut state = controller.lock().unwrap();
            // Read before the poll: a write landing during it gets one more.
            let writing = state.live_preview_busy();
            let changed = state.poll_rig();
            let preview_changed = state.take_live_preview_change();
            let app = changed.then(|| app_weak.upgrade()).flatten();
            if let Some(app) = &app {
                push_calculator(app, &state);
            }
            if !state.rig().busy()
                && !state.rig().searching()
                && !writing
                && !state.live_preview_busy()
            {
                RIG_POLL.with(slint::Timer::stop);
            }
            drop(state);
            drop(lock);
            if preview_changed
                && let Some(handler) = LIVE_PREVIEW_HANDLER.with(|slot| slot.borrow().clone())
            {
                handler();
            }
            // A capture that ended may have a toast or a system banner due.
            if let Some(app) = &app {
                refresh_toast(app, &controller);
            }
        });
    });
}

/// Shows what a rig input changed, which a repaint alone does not push, then
/// polls the rig while it is busy.
fn settle_rig_input(app_weak: &slint::Weak<AppWindow>, controller: &Arc<Mutex<AppController>>) {
    if let Some(app) = app_weak.upgrade() {
        push_calculator(&app, &controller.lock().unwrap());
    }
    arm_rig_poll(app_weak, controller);
}

/// Pushes the step calculator's open flag, entries and read-outs.
pub fn push_calculator(app: &AppWindow, controller: &AppController) {
    let _scope = measurement_scope("gui_calculator");
    // Opening emits `CalculatorChanged`, which pushes the whole view, so a
    // closed calculator needs nothing beyond its open flag.
    let open = controller.calculator_open();
    app.set_calculator_open(open);
    app.set_start_capture_reason(controller.start_capture_reason().unwrap_or_default().into());
    push_live_stack(app, controller);
    // The tab's run state follows the rig and its inputs too: a range edit
    // turns the stage word, a profile change drops an ended run and its badge.
    if controller.live_stack_selected() {
        push_job(app, &controller.job_view());
        push_tab_rows(app, controller);
    }
    if !open {
        return;
    }
    let view = controller.calculator_view();
    let cells = |pairs: Vec<(String, String)>| -> Vec<SummaryCell> {
        pairs
            .into_iter()
            .map(|(caption, value)| SummaryCell {
                caption: caption.into(),
                value: value.into(),
            })
            .collect()
    };
    let fields: Vec<CalculatorFieldView> = view
        .fields
        .into_iter()
        .map(|field| match field {
            Some(field) => CalculatorFieldView {
                label: field.label.into(),
                text: field.text.into(),
                error: field.error.into(),
                shown: true,
            },
            None => CalculatorFieldView::default(),
        })
        .collect();
    app.set_calculator_objective(view.objective);
    let labels: Vec<slint::SharedString> = view.optics_labels.into_iter().map(Into::into).collect();
    let updates = sync_rows(app.get_calculator_optics_labels(), labels, |model| {
        app.set_calculator_optics_labels(model)
    }) + sync_rows(app.get_calculator_fields(), fields, |model| {
        app.set_calculator_fields(model)
    }) + sync_rows(app.get_calculator_entered(), cells(view.entered), |model| {
        app.set_calculator_entered(model)
    }) + sync_rows(
        app.get_calculator_calculated(),
        cells(view.calculated),
        |model| app.set_calculator_calculated(model),
    );
    record_timing(TimingCounter::RowUpdates, updates as u64);
    app.set_calculator_optics_selected(view.optics_selected.into());
    app.set_calculator_step(view.step.into());
    app.set_calculator_depth_of_field(view.depth_of_field.into());
    app.set_calculator_frames(view.frames.into());
    app.set_calculator_duration(view.duration.into());
    app.set_calculator_planes(i32::try_from(view.planes).unwrap_or(i32::MAX));
    app.set_calculator_overlap(view.overlap);
}

/// Pushes every full-canvas overlay's state and the notification center's
/// open flag: opening one overlay closes the others, so any of them changing
/// can change all of them.
pub fn push_overlays(app: &AppWindow, controller: &Arc<Mutex<AppController>>) {
    refresh_toast(app, controller);
    let controller = controller.lock().unwrap();
    push_projects_overlay(app, &controller);
    push_project_dialogs(app, &controller);
    push_calculator(app, &controller);
    push_analytics(app, &controller);
}

/// Pushes the Analytics overlay's open flag and state; the rows and overlap
/// segments go through `sync_rows`, so one that did not change keeps its
/// element tree.
pub fn push_analytics(app: &AppWindow, controller: &AppController) {
    app.set_analytics_open(controller.analytics_open());
    let row_views = |rows: &[crate::analytics::AnalyticsRow]| -> Vec<AnalyticsRowView> {
        rows.iter()
            .map(|row| AnalyticsRowView {
                chip: slint::Color::from_rgb_u8(row.chip[0], row.chip[1], row.chip[2]),
                name: truncate_tail(&row.name, ANALYTICS_NAME_MAX_CHARS).into(),
                mm_text: row.mm_text.as_str().into(),
                fraction: row.fraction,
                count: i32::try_from(row.count).unwrap_or(i32::MAX),
                value_state: match row.value {
                    RowValue::Pending => "pending",
                    RowValue::Partial => "partial",
                    RowValue::Final => "final",
                }
                .into(),
                tinted: row.tinted,
            })
            .collect()
    };
    let segment_views = |segments: &[crate::analytics::OverlapSegment]| -> Vec<OverlapSegmentView> {
        segments
            .iter()
            .map(|segment| OverlapSegmentView {
                scale: segment.scale,
                has_data: segment.has_data,
                dimmed: segment.dimmed,
                percent: segment.percent.as_str().into(),
                tooltip: segment.tooltip.as_str().into(),
            })
            .collect()
    };
    let boundary_tooltips = |rows: &[crate::analytics::AnalyticsRow]| -> Vec<slint::SharedString> {
        rows.iter()
            .enumerate()
            .map(|(i, row)| {
                let name = truncate_tail(&row.name, ANALYTICS_NAME_MAX_CHARS);
                format!("Image {} · {name}", i + 1).into()
            })
            .collect()
    };
    let mut proposal = "";
    let (state, rows, segments, tooltips, error) = match controller.analytics_view() {
        AnalyticsView::Waiting => ("waiting", Vec::new(), Vec::new(), Vec::new(), ""),
        AnalyticsView::NoSweep => ("no-sweep", Vec::new(), Vec::new(), Vec::new(), ""),
        AnalyticsView::Capture(rows, line) => {
            proposal = line;
            ("capture", row_views(rows), Vec::new(), Vec::new(), "")
        }
        AnalyticsView::Counting(rows) => (
            "counting",
            row_views(rows),
            vec![OverlapSegmentView::default(); rows.len().saturating_sub(1)],
            Vec::new(),
            "",
        ),
        AnalyticsView::Rows(rows, segments) => (
            "rows",
            row_views(rows),
            segment_views(segments),
            boundary_tooltips(rows),
            "",
        ),
        AnalyticsView::Failed(message) => (
            "failed",
            Vec::new(),
            Vec::new(),
            Vec::new(),
            message.as_str(),
        ),
    };
    app.set_analytics_state(state.into());
    app.set_analytics_error(error.into());
    app.set_analytics_proposal(proposal.into());
    sync_rows(app.get_analytics_rows(), rows, |model| {
        app.set_analytics_rows(model);
    });
    sync_rows(app.get_analytics_segments(), segments, |model| {
        app.set_analytics_segments(model);
    });
    sync_rows(app.get_analytics_boundary_tooltips(), tooltips, |model| {
        app.set_analytics_boundary_tooltips(model);
    });
    push_analytics_selection(app, controller);
}

/// Pushes the frame the Analytics overlay marks, `-1` for none, without
/// touching its rows or segments.
fn push_analytics_selection(app: &AppWindow, controller: &AppController) {
    let selected = controller
        .analytics_selected_frame()
        .map_or(-1, |index| i32::try_from(index).unwrap_or(i32::MAX));
    app.set_analytics_selected_frame(selected);
}

/// Pushes the projects overlay's whole state -- the one place
/// `ShellEvent::OverlayChanged` is performed. A closed overlay publishes
/// only that it is closed; opening it pushes again. Cards and Recent rows
/// go through `sync_rows`, and each picture keeps its handle until its
/// thumbnail is replaced or its card leaves.
pub fn push_projects_overlay(app: &AppWindow, controller: &AppController) {
    let _scope = measurement_scope("gui_projects_overlay");
    let open = controller.projects_overlay_open();
    app.set_projects_overlay_open(open);
    if !open {
        return;
    }
    app.set_projects_save_enabled(controller.save_enabled());
    app.set_gallery_heading(controller.gallery_heading().into());
    app.set_gallery_count_text(controller.gallery_count_text().into());
    let cached = PICTURES.take();
    let mut pictures = PictureCache::new();
    let cards: Vec<GeneratedProjectCard> = controller
        .project_cards()
        .into_iter()
        .map(|c| {
            let picture = thumbnail_image(c.picture.as_ref(), &cached);
            if let Some(thumbnail) = &c.picture {
                pictures.push((Arc::downgrade(thumbnail), picture.clone()));
            }
            GeneratedProjectCard {
                kind: c.kind.into(),
                opened: c.opened,
                current: c.current,
                unsaved: c.unsaved,
                fusing: c.fusing,
                fusing_fraction: c.fusing_fraction,
                project_name: c.project_name.into(),
                meta_text: c.meta_text.into(),
                headline: c.headline.into(),
                stage: c.stage.into(),
                reason: c.reason.into(),
                action_label: c.action_label.into(),
                has_picture: c.picture.is_some(),
                picture,
                x: c.x,
                y: c.y,
            }
        })
        .collect();
    PICTURES.set(pictures);
    let updates = sync_rows(app.get_project_cards(), cards, |model| {
        app.set_project_cards(model)
    });
    record_timing(TimingCounter::RowUpdates, updates as u64);
    app.set_gallery_content_height(controller.gallery_content_height_px());
    app.set_gallery_scroll_y(controller.gallery_scroll_y());

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let recent: Vec<GeneratedRecentRow> = controller
        .recent_rows(now)
        .into_iter()
        .map(|r| GeneratedRecentRow {
            name: r.name.into(),
            folder: r.folder.into(),
            date_text: r.date_text.into(),
        })
        .collect();
    let updates = sync_rows(app.get_recent_rows(), recent, |model| {
        app.set_recent_rows(model)
    });
    record_timing(TimingCounter::RowUpdates, updates as u64);
}

/// Pushes a raised [`GroupingQuestion`] into `app`'s dialog properties.
fn push_question(app: &AppWindow, question: &GroupingQuestion) {
    app.set_question_open(true);
    app.set_question_body(grouping_body(&question.stack_sizes).into());
    app.set_question_project_count(question.project_count as i32);
}

/// The key text Slint gives a pressed winit key, for the keys the input table
/// can bind; any other named key reads as the text it types.
fn slint_key_text(key: &winit::keyboard::Key, text: Option<&str>) -> String {
    use winit::keyboard::{Key, NamedKey};
    match key {
        Key::Named(NamedKey::Escape) => "\u{1b}",
        Key::Named(NamedKey::ArrowLeft) => "\u{f702}",
        Key::Named(NamedKey::ArrowRight) => "\u{f703}",
        Key::Named(NamedKey::F8) => "\u{f70b}",
        Key::Character(character) => character,
        _ => text.unwrap_or_default(),
    }
    .to_string()
}

/// Offers a winit key event to the stop key ahead of Slint, and returns whether
/// the key was taken. A release and a synthetic press never are; `repeat` marks
/// the repeat of a held key.
pub fn window_stop_key(
    controller: &mut AppController,
    pressed: bool,
    repeat: bool,
    synthetic: bool,
    key: &winit::keyboard::Key,
    text: Option<&str>,
    mods: winit::keyboard::ModifiersState,
) -> bool {
    if !pressed || synthetic {
        return false;
    }
    // Slint reports the Command key as Control on Apple platforms.
    let ctrl = if cfg!(target_vendor = "apple") {
        mods.super_key()
    } else {
        mods.control_key()
    };
    let text = slint_key_text(key, text);
    stop_from_key(
        controller,
        &text,
        ctrl,
        mods.shift_key(),
        mods.alt_key(),
        repeat,
    )
}

/// Winit-level drop observer, installed via
/// `BackendSelector::with_winit_custom_application_handler` -- the only
/// route to a file-manager drop. Buffers every `WindowEvent::DroppedFile`
/// and flushes the buffer into one
/// `open_paths` call in `about_to_wait`: one gesture is one open, whether it
/// delivered one folder path or three file paths. It also tells the
/// controller the long edge of the screen the window is on, whenever the
/// window is resized, rescaled or moved.
///
/// Every window's key presses go to [`window_stop_key`] before Slint sees
/// them: Slint hands no handler a key while no element holds focus. A press
/// that stops a move goes no further.
pub struct DropHandler {
    controller: Arc<Mutex<AppController>>,
    canvas: Rc<RefCell<Canvas>>,
    app_handle: Rc<RefCell<Option<slint::Weak<AppWindow>>>>,
    pending: Vec<PathBuf>,
    load_timer: Rc<RefCell<Option<slint::Timer>>>,
    /// Shared with `install`'s own failure toast -- one slot, so a blocked
    /// drop's toast and a blocked add's toast never close each other's
    /// auto-dismiss timer early.
    toast_timer: Rc<RefCell<Option<slint::Timer>>>,
    last_pointer_stamp: Option<Instant>,
    /// The modifiers held, as winit last reported them.
    modifiers: winit::keyboard::ModifiersState,
}

impl DropHandler {
    /// `controller` and `canvas` are cloned into this handler before any
    /// window exists (`src/main.rs`), and `app_handle` is filled in once
    /// `AppWindow::new` runs -- the handler is installed on the
    /// `BackendSelector` chain before that, so it cannot hold an
    /// `AppWindow` of its own at construction time.
    pub fn new(
        controller: Arc<Mutex<AppController>>,
        canvas: Rc<RefCell<Canvas>>,
        app_handle: Rc<RefCell<Option<slint::Weak<AppWindow>>>>,
        toast_timer: Rc<RefCell<Option<slint::Timer>>>,
    ) -> Self {
        DropHandler {
            controller,
            canvas,
            app_handle,
            pending: Vec::new(),
            load_timer: Rc::new(RefCell::new(None)),
            toast_timer,
            last_pointer_stamp: None,
            modifiers: Default::default(),
        }
    }
}

/// The long edge, in physical pixels, of the screen `window` is on; `None`
/// while the platform does not name one.
fn screen_long_edge(window: &winit::window::Window) -> Option<u32> {
    let size = window.current_monitor()?.size();
    Some(size.width.max(size.height)).filter(|edge| *edge > 0)
}

impl CustomApplicationHandler for DropHandler {
    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        window_id: WindowId,
        winit_window: Option<&winit::window::Window>,
        _slint_window: Option<&slint::Window>,
        event: &winit::event::WindowEvent,
    ) -> EventResult {
        use winit::event::WindowEvent;
        let focused = match event {
            WindowEvent::Resized(_)
            | WindowEvent::ScaleFactorChanged { .. }
            | WindowEvent::Moved(_) => {
                if let Some(edge) = winit_window.and_then(screen_long_edge) {
                    self.controller.lock().unwrap().set_screen_long_edge(edge);
                }
                None
            }
            WindowEvent::DroppedFile(path) => {
                record_gallery_input();
                self.pending.push(path.clone());
                None
            }
            WindowEvent::CursorMoved { .. } | WindowEvent::MouseWheel { .. } => {
                stamp_pointer(&mut self.last_pointer_stamp, Instant::now(), true);
                None
            }
            WindowEvent::CursorEntered { .. } | WindowEvent::MouseInput { .. } => {
                stamp_pointer(&mut self.last_pointer_stamp, Instant::now(), false);
                None
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
                None
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => {
                let stopped = window_stop_key(
                    &mut self.controller.lock().unwrap(),
                    event.state.is_pressed(),
                    event.repeat,
                    *is_synthetic,
                    &event.logical_key,
                    event.text.as_deref(),
                    self.modifiers,
                );
                if stopped {
                    return EventResult::PreventDefault;
                }
                None
            }
            WindowEvent::Focused(focused) => Some(*focused),
            WindowEvent::Destroyed => Some(false),
            _ => None,
        };
        if let Some(focused) = focused {
            self.controller
                .lock()
                .unwrap()
                .set_window_focused(window_id.into(), focused);
            let app = self
                .app_handle
                .borrow()
                .as_ref()
                .and_then(|app| app.upgrade());
            if let Some(app) = app {
                push_toast(&app, &self.controller, &self.toast_timer);
            }
        }
        EventResult::Propagate
    }

    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) -> EventResult {
        if !self.pending.is_empty() {
            let paths = std::mem::take(&mut self.pending);
            let result = self.controller.lock().unwrap().drop_paths(&paths);
            match result {
                Ok(_) => {
                    // The same settle-then-repaint tail every other open
                    // path ends in, so a dropped project's own planes
                    // replace whatever the canvas held before, with no
                    // further gesture needed.
                    if let Some(app_weak) = self.app_handle.borrow().clone() {
                        start_load_timer(
                            app_weak,
                            self.controller.clone(),
                            self.canvas.clone(),
                            &self.load_timer,
                            Vec::new(),
                        );
                    }
                }
                Err(_) => {
                    if let Some(app) = self.app_handle.borrow().clone().and_then(|w| w.upgrade()) {
                        push_toast(&app, &self.controller, &self.toast_timer);
                    }
                }
            }
        }
        EventResult::Propagate
    }
}

/// The one path a single-path dialog answered with; `None` when cancelled.
fn chosen_path(answer: DialogAnswer) -> Option<PathBuf> {
    answer?.into_iter().next()
}

/// Opens the dialog `request` names and opens everything it answers with
/// (one folder or project, or a whole file selection), repainting when the
/// load settles. The projects overlay closes once the load lands on a real
/// tab (`AppController::accept`).
fn open_from_picker(
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
    app_weak: &slint::Weak<AppWindow>,
    load_timer: &Rc<RefCell<Option<slint::Timer>>>,
    request: DialogRequest,
) {
    let (controller, canvas) = (controller.clone(), canvas.clone());
    let (app_weak, load_timer) = (app_weak.clone(), load_timer.clone());
    picker::request(request, move |answer| {
        let Some(paths) = answer else {
            return;
        };
        controller.lock().unwrap().open_paths(&paths);
        start_load_timer(
            app_weak,
            controller.clone(),
            canvas,
            &load_timer,
            Vec::new(),
        );
    });
}

/// Opens the folder dialog and hands the chosen folder to `locate`, which
/// checks for itself that the question it answers is still open.
fn locate_from_picker(
    controller: &Arc<Mutex<AppController>>,
    locate: impl FnOnce(&mut AppController, PathBuf) + 'static,
) {
    let controller = controller.clone();
    picker::request(DialogRequest::Entry, move |answer| {
        if let Some(folder) = chosen_path(answer) {
            locate(&mut controller.lock().unwrap(), folder);
        }
    });
}

/// The active tab's id, `None` with no tab open.
fn active_tab_id(controller: &Arc<Mutex<AppController>>) -> Option<u64> {
    let controller = controller.lock().unwrap();
    controller
        .active_project()
        .and_then(|index| controller.tab_id_at(index))
}

/// Opens the `Recent` row at `index` through [`AppController::open_recent`]
/// and repaints once it settles -- covers a fresh load, an in-place tab
/// switch and a no-op alike, the same polling tail [`open_from_picker`]
/// uses.
fn open_recent(
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
    app_weak: &slint::Weak<AppWindow>,
    load_timer: &Rc<RefCell<Option<slint::Timer>>>,
    index: usize,
) {
    controller.lock().unwrap().open_recent(index);
    start_load_timer(
        app_weak.clone(),
        controller.clone(),
        canvas.clone(),
        load_timer,
        Vec::new(),
    );
}

/// Starts one of the controller's saves -- `Save project`, its `Ctrl+S` twin
/// and the close guard's answers -- and shows the busy indicator. A save
/// that cannot start closes the projects overlay before opening the failure
/// toast; [`publish_saved`] shows the outcome of one that does.
fn save_project(
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
    app_weak: &slint::Weak<AppWindow>,
    toast_timer: &Rc<RefCell<Option<slint::Timer>>>,
    start: impl FnOnce(&mut AppController),
) {
    start(&mut controller.lock().unwrap());
    let Some(app) = app_weak.upgrade() else {
        return;
    };
    show_save_state(&app, controller, canvas, toast_timer);
}

/// Hands `then` the tab `ask` names and where it saves: an opened tab's own
/// file at once, a never-saved tab's whatever the save dialog answers (the
/// dialog runs with the controller unlocked).
fn ask_save(ask: SaveAsk, then: impl FnOnce(u64, Option<PathBuf>) + 'static) {
    match ask {
        SaveAsk::Write(id, path) => then(id, Some(path)),
        SaveAsk::Ask(id, proposed) => {
            picker::request(DialogRequest::SaveProject(proposed), move |answer| {
                then(id, chosen_path(answer))
            });
        }
    }
}

/// `Save project` on the active tab, from `Ctrl+S` or the projects rail.
fn save_active_project(
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
    app_weak: &slint::Weak<AppWindow>,
    toast_timer: &Rc<RefCell<Option<slint::Timer>>>,
) {
    let ask = controller.lock().unwrap().save_active_request();
    let (controller, canvas) = (controller.clone(), canvas.clone());
    let (app_weak, toast_timer) = (app_weak.clone(), toast_timer.clone());
    let finish = move |chosen: Option<(u64, PathBuf)>| {
        save_project(&controller, &canvas, &app_weak, &toast_timer, |c| {
            if let Some((id, path)) = chosen {
                c.save_project_chosen(id, path);
            }
        })
    };
    match ask {
        Some(ask) => ask_save(ask, move |id, path| finish(path.map(|path| (id, path)))),
        None => finish(None),
    }
}

/// What the close guard's `Save…` answer needs to run a save and resume
/// polling once a dialog has answered.
#[derive(Clone)]
struct GuardSave {
    controller: Arc<Mutex<AppController>>,
    canvas: Rc<RefCell<Canvas>>,
    app_weak: slint::Weak<AppWindow>,
    job_timer: Rc<RefCell<Option<slint::Timer>>>,
    toast_timer: Rc<RefCell<Option<slint::Timer>>>,
}

impl GuardSave {
    /// Runs `start` on the controller, shows the save state it leaves and
    /// resumes polling for pending work.
    fn run(&self, start: impl FnOnce(&mut AppController)) {
        save_project(
            &self.controller,
            &self.canvas,
            &self.app_weak,
            &self.toast_timer,
            start,
        );
        poll_if_work_pending(
            &self.app_weak,
            &self.controller,
            &self.canvas,
            &self.job_timer,
            &self.toast_timer,
        );
    }

    /// The guard's secondary answer. A close question asks for its tab's
    /// destination, a quit question for each never-saved tab's, one dialog at
    /// a time; a declined dialog ends the chain and saves what was answered.
    fn secondary(self) {
        let request = self
            .controller
            .lock()
            .unwrap()
            .close_guard_secondary_request();
        match request {
            GuardSecondary::Done(_) => self.run(|_| {}),
            GuardSecondary::Close(ask) => ask_save(ask, move |id, path| {
                self.run(|c| {
                    c.save_and_close_chosen(id, path);
                })
            }),
            GuardSecondary::Quit(requests) => self.ask_each(requests.into(), Vec::new()),
        }
    }

    fn ask_each(self, mut pending: VecDeque<(u64, PathBuf)>, mut chosen: Vec<(u64, PathBuf)>) {
        if self
            .controller
            .lock()
            .unwrap()
            .pending_quit_copy()
            .is_none()
        {
            return;
        }
        let Some((id, proposed)) = pending.pop_front() else {
            self.run(|c| {
                c.save_all_and_quit_chosen(&chosen);
            });
            return;
        };
        picker::request(
            DialogRequest::SaveProject(proposed),
            move |answer| match chosen_path(answer) {
                Some(path) => {
                    chosen.push((id, path));
                    self.ask_each(pending, chosen)
                }
                None => self.run(|c| {
                    c.save_all_and_quit_chosen(&chosen);
                }),
            },
        );
    }
}

/// Publishes a save worker's result: settles it, then shows what it changed
/// and any failure it noted.
fn publish_saved(
    app: &AppWindow,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
    toast_timer: &Rc<RefCell<Option<slint::Timer>>>,
) {
    controller.lock().unwrap().settle_save();
    show_save_state(app, controller, canvas, toast_timer);
}

/// Shows the toast a failed save queued, then refreshes the busy indicator,
/// the tabs and the canvas.
fn show_save_state(
    app: &AppWindow,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
    toast_timer: &Rc<RefCell<Option<slint::Timer>>>,
) {
    push_toast(app, controller, toast_timer);
    push_busy(app, &controller.lock().unwrap());
    push_projects(app, controller);
    direct_publication_scope(InputSurface::Gallery);
    repaint(app, controller, canvas);
}

/// Wires every callback in `app` to `controller`, and returns [`Installed`]
/// so `main.rs` can read the same state the window shows. `controller` and
/// `canvas` are both parameters, not created here: `main.rs` builds both
/// first and clones them into the winit-level [`DropHandler`], which must
/// be installed on the `BackendSelector` chain before any window exists.
/// The sink wraps `slint::invoke_from_event_loop` so a worker thread's own
/// push and a callback's own event take the same path.
pub fn install(
    app: &AppWindow,
    controller: Arc<Mutex<AppController>>,
    canvas: Rc<RefCell<Canvas>>,
    toast_timer: Rc<RefCell<Option<slint::Timer>>>,
) -> Installed {
    TOAST_SLOT.with(|slot| *slot.borrow_mut() = Rc::downgrade(&toast_timer));
    controller.lock().unwrap().set_heat_ramp({
        let theme = app.global::<Theme>();
        heat_ramp([
            theme.get_surface_canvas(),
            theme.get_accent_subtle(),
            theme.get_accent_pressed(),
            theme.get_accent_default(),
            theme.get_text_primary(),
        ])
    });
    let job_timer: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
    let load_timer: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
    let preview_timer = Rc::new(slint::Timer::default());

    {
        let app_weak = app.as_weak();
        controller
            .lock()
            .unwrap()
            .set_native_drag(Arc::new(move |target| match target {
                WindowTarget::Main => {
                    if let Some(app) = app_weak.upgrade() {
                        drag_native(app.window());
                    }
                }
                WindowTarget::Comparison => {
                    let window = COMPARISON_WINDOW.with(|slot| slot.borrow().as_ref().cloned());
                    if let Some(window) = window {
                        drag_native(window.window());
                    }
                }
            }));
    }

    controller.lock().unwrap().set_url_opener(Arc::new(|url| {
        if let Err(err) = webbrowser::open(url) {
            tracing::warn!("could not open {url} in the browser: {err}");
        }
    }));
    controller
        .lock()
        .unwrap()
        .set_folder_opener(Arc::new(|folder| {
            let program = if cfg!(windows) {
                "explorer"
            } else if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            match std::process::Command::new(program).arg(folder).spawn() {
                // Reaped off the UI thread; the file manager outlives it.
                Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
                Err(err) => tracing::warn!("could not open {}: {err}", folder.display()),
            }
        }));

    {
        let app_weak = app.as_weak();
        let controller_for_sink = controller.clone();
        controller.lock().unwrap().set_sink(Arc::new(move |event| {
            let app_weak = app_weak.clone();
            let controller = controller_for_sink.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(app) = app_weak.upgrade() else {
                    return;
                };
                perform(&app, &controller, event);
            });
        }));
    }

    {
        let app_weak = app.as_weak();
        let controller = controller.clone();
        let canvas_for_handler = canvas.clone();
        PREPARED_HANDLER.with(|slot| {
            *slot.borrow_mut() = Some(Rc::new(move || {
                if let Some(app) = app_weak.upgrade() {
                    publish_completed(&app, &controller, &canvas_for_handler);
                }
            }));
        });
        // Errors are ignored like the sink's: no event loop, nobody to wake.
        canvas.borrow_mut().attach_preparer(|| {
            let _ = slint::invoke_from_event_loop(|| {
                if let Some(handler) = PREPARED_HANDLER.with(|slot| slot.borrow().clone()) {
                    handler();
                }
            });
        });
    }

    {
        let app_weak = app.as_weak();
        let controller = controller.clone();
        let canvas = canvas.clone();
        let toast_timer = toast_timer.clone();
        SAVE_HANDLER.with(|slot| {
            *slot.borrow_mut() = Some(Rc::new(move || {
                if let Some(app) = app_weak.upgrade() {
                    publish_saved(&app, &controller, &canvas, &toast_timer);
                }
            }));
        });
    }

    {
        let app_weak = app.as_weak();
        let controller = controller.clone();
        let canvas = canvas.clone();
        REGION_RENDER_HANDLER.with(|slot| {
            *slot.borrow_mut() = Some(Rc::new(move || {
                if let Some(app) = app_weak.upgrade() {
                    let installed = {
                        let _settle = measurement_scope("gui_region_render_settle");
                        controller.lock().unwrap().install_parked_region_renders()
                    };
                    // A tick the repaint already settled leaves nothing to show.
                    if installed {
                        repaint(&app, &controller, &canvas);
                    }
                }
            }));
        });
    }

    {
        let app_weak = app.as_weak();
        let controller = controller.clone();
        let canvas = canvas.clone();
        LIVE_PREVIEW_HANDLER.with(|slot| {
            *slot.borrow_mut() = Some(Rc::new(move || {
                if let Some(app) = app_weak.upgrade() {
                    repaint(&app, &controller, &canvas);
                    push_live_frames(&app, &controller.lock().unwrap());
                }
            }));
        });
    }

    {
        let app_weak = app.as_weak();
        let controller = controller.clone();
        let canvas = canvas.clone();
        COMPLETION_HANDLER.with(|slot| {
            *slot.borrow_mut() = Some(Rc::new(move |event| {
                let Some(app) = app_weak.upgrade() else {
                    return;
                };
                {
                    let mut controller = controller.lock().unwrap();
                    match event {
                        ShellEvent::EditSessionReady => {
                            let _settle = measurement_scope("gui_session_settle");
                            controller.settle_edit_session();
                        }
                        ShellEvent::OriginReadersReady => {
                            let _settle = measurement_scope("gui_origin_settle");
                            controller.settle_origin_readers();
                        }
                        _ => {
                            let _settle = measurement_scope("gui_checkpoint_render_settle");
                            controller.settle_checkpoint_render();
                        }
                    }
                }
                repaint(&app, &controller, &canvas);
            }));
        });
    }

    app.on_window_drag_pointer({
        let controller = controller.clone();
        move |pointer_button, down| {
            if down {
                record_direct_input();
            }
            controller.lock().unwrap().window_drag_pointer(
                WindowTarget::Main,
                button(pointer_button),
                down,
            )
        }
    });
    app.on_window_minimize_requested({
        let controller = controller.clone();
        move || {
            record_direct_input();
            controller.lock().unwrap().window_minimize()
        }
    });
    app.on_window_maximize_toggled({
        let controller = controller.clone();
        move || {
            record_surface_input(InputSurface::Other);
            controller.lock().unwrap().window_maximize_toggle()
        }
    });
    app.on_window_close_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.window_close();
            });
        }
    });
    // A native `WindowEvent::CloseRequested` (Alt+F4, taskbar close) reaches
    // Slint's own hook, not the app-drawn x above; unregistered, it hides
    // the window with no guard at all.
    app.window().on_close_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            record_native_surface_input(InputSurface::Gallery);
            let keep_shown = {
                let mut controller = controller.lock().unwrap();
                controller.window_close();
                controller.pending_close().is_some()
                    || controller.pending_quit_copy().is_some()
                    || controller.pending_restore_copy().is_some()
                    || controller.pending_fuse_copy().is_some()
                    || controller.pending_checkpoint_delete_copy().is_some()
                    || controller.rail_close_open()
                    || controller.live_close_open()
                    || controller.close_waits_for_export()
            };
            if let Some(app) = app_weak.upgrade() {
                repaint(&app, &controller, &canvas);
            }
            if keep_shown {
                slint::CloseRequestResponse::KeepWindowShown
            } else {
                slint::CloseRequestResponse::HideWindow
            }
        }
    });
    app.on_mode_selected({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |mode| {
            record_surface_input(InputSurface::Other);
            let mode = if mode.as_str() == "editor" {
                ShellMode::Editor
            } else {
                ShellMode::Stacking
            };
            controller.lock().unwrap().set_mode(mode);
            if let Some(app) = app_weak.upgrade() {
                repaint(&app, &controller, &canvas);
            }
        }
    });
    app.on_dock_tab_selected({
        let controller = controller.clone();
        move |tab| {
            record_surface_input(InputSurface::Other);
            let tab = if tab.as_str() == "settings" {
                DockTab::Settings
            } else {
                DockTab::Images
            };
            controller.lock().unwrap().select_dock_tab(tab);
        }
    });
    app.on_checkpoint_export_requested({
        let controller = controller.clone();
        move || {
            record_direct_input();
            controller.lock().unwrap().checkpoint_export_requested()
        }
    });
    app.on_export_confirmed({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || {
            // The refused state's confirm button reads "Find frames…" and
            // needs a folder, not a save destination -- the same
            // locate-by-hash flow the missing-sources notice already runs,
            // re-attempting the export once it settles
            // (`AppController::settle_locate`).
            if controller.lock().unwrap().export_stage() == "refused" {
                locate_from_picker(&controller, |c, folder| {
                    c.export_locate_frames(folder);
                });
                return;
            }
            let request = controller.lock().unwrap().export_destination_request();
            let (controller, app_weak) = (controller.clone(), app_weak.clone());
            let finish = move |chosen: Option<(u64, job::ExportFormat, PathBuf)>| {
                if let Some((tab_id, format, path)) = chosen {
                    controller
                        .lock()
                        .unwrap()
                        .export_destination_chosen(tab_id, format, path);
                }
                if let Some(app) = app_weak.upgrade() {
                    push_export_dialog(&app, &controller.lock().unwrap());
                }
            };
            match request {
                Some((tab_id, format, proposed)) => {
                    picker::request(DialogRequest::SaveImage(proposed, format), move |answer| {
                        finish(chosen_path(answer).map(|path| (tab_id, format, path)))
                    });
                }
                None => finish(None),
            }
        }
    });
    app.on_export_cancelled({
        let controller = controller.clone();
        move || controller.lock().unwrap().cancel_export()
    });
    app.on_export_format_chosen({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |label| export_edit(&app_weak, &controller, |c| c.export_select_format(&label))
    });
    app.on_export_menu_toggled({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |id| export_edit(&app_weak, &controller, |c| c.export_toggle_menu(&id))
    });
    app.on_export_option_chosen({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |id, variant| export_edit(&app_weak, &controller, |c| c.export_choose(&id, &variant))
    });
    app.on_export_quality_changed({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |fraction| {
            export_edit(&app_weak, &controller, |c| {
                c.export_set_quality_fraction(fraction)
            })
        }
    });
    app.on_export_chroma_chosen({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |id, label| {
            export_edit(&app_weak, &controller, |c| {
                c.export_choose_label(&id, &label)
            })
        }
    });
    app.on_export_metadata_toggled({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || export_edit(&app_weak, &controller, |c| c.export_toggle_metadata())
    });
    // The editor toolbar: each callback is a single forward into the
    // controller method already driving the matching input-map row.
    app.on_function_selected({
        let controller = controller.clone();
        move |id| {
            if let Ok(id) = id.parse() {
                controller.lock().unwrap().select_function(id);
            }
        }
    });
    app.on_function_flyout_toggled({
        let controller = controller.clone();
        move |id| {
            if let Ok(id) = id.parse() {
                controller.lock().unwrap().toggle_function_flyout(id);
            }
        }
    });
    app.on_function_search_requested({
        let controller = controller.clone();
        move || controller.lock().unwrap().open_function_search()
    });
    app.on_function_search_edited({
        let controller = controller.clone();
        move |query| controller.lock().unwrap().function_search_edited(&query)
    });
    app.on_function_search_chosen({
        let controller = controller.clone();
        move |id| {
            if let Ok(id) = id.parse() {
                controller.lock().unwrap().function_search_chosen(id);
            }
        }
    });
    app.on_function_search_pin_toggled({
        let controller = controller.clone();
        move |id| {
            if let Ok(id) = id.parse() {
                controller.lock().unwrap().toggle_function_pin(id);
            }
        }
    });
    app.on_function_search_highlight_moved({
        let controller = controller.clone();
        move |delta| {
            controller
                .lock()
                .unwrap()
                .function_search_move_highlight(delta)
        }
    });
    app.on_function_search_accepted({
        let controller = controller.clone();
        move || controller.lock().unwrap().function_search_accept()
    });
    app.on_function_search_dismissed({
        let controller = controller.clone();
        move || controller.lock().unwrap().close_function_search()
    });
    app.on_function_flyout_dismissed({
        let controller = controller.clone();
        move || controller.lock().unwrap().close_function_flyout()
    });
    app.on_flyout_fraction_changed({
        let controller = controller.clone();
        move |setting, f| {
            controller
                .lock()
                .unwrap()
                .flyout_fraction_changed(&setting, f)
        }
    });
    app.on_flyout_committed({
        let controller = controller.clone();
        move |setting| controller.lock().unwrap().flyout_committed(&setting)
    });
    app.on_flyout_choice_selected({
        let controller = controller.clone();
        move |setting, label| {
            controller
                .lock()
                .unwrap()
                .flyout_choice_selected(&setting, &label)
        }
    });
    app.on_flyout_setting_toggled({
        let controller = controller.clone();
        move |setting| controller.lock().unwrap().flyout_toggled(&setting)
    });
    // The bottom bar's overlay controls: both change what the `Composite`
    // pane's next repaint blends in, so both go through `dispatch`.
    app.on_overlay_toggled({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |on| {
            dispatch(&controller, &canvas, &app_weak, |controller| {
                controller.set_overlay_on(on);
            });
        }
    });
    app.on_overlay_fraction_changed({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |fraction| {
            dispatch(&controller, &canvas, &app_weak, |controller| {
                controller.set_overlay_opacity_fraction(fraction);
            });
        }
    });
    app.on_undo_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || dispatch(&controller, &canvas, &app_weak, AppController::undo)
    });
    app.on_save_checkpoint_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch(&controller, &canvas, &app_weak, |controller| {
                controller.save_checkpoint();
            });
        }
    });
    app.on_redo_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || dispatch(&controller, &canvas, &app_weak, AppController::redo)
    });
    // The run's own transport. `fuse-requested`/`retry-requested` start the
    // poll timer that feeds the rest; `pause-or-resume-requested` and
    // `cancel-requested` need nothing extra -- the timer already running for
    // a live job keeps polling through a pause or a cancel.
    app.on_fuse_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let job_timer = job_timer.clone();
        let toast_timer = toast_timer.clone();
        let app_weak = app.as_weak();
        move || {
            record_surface_input(InputSurface::Other);
            let started = controller.lock().unwrap().start_fuse();
            if started {
                start_job_timer(
                    app_weak.clone(),
                    controller.clone(),
                    canvas.clone(),
                    job_timer.clone(),
                    toast_timer.clone(),
                );
            }
        }
    });
    app.on_pause_or_resume_requested({
        let controller = controller.clone();
        move || {
            record_surface_input(InputSurface::Other);
            controller.lock().unwrap().pause_or_resume()
        }
    });
    app.on_cancel_requested({
        let controller = controller.clone();
        move || {
            record_surface_input(InputSurface::Other);
            controller.lock().unwrap().cancel_fuse()
        }
    });
    app.on_retry_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let job_timer = job_timer.clone();
        let toast_timer = toast_timer.clone();
        let app_weak = app.as_weak();
        move || {
            record_surface_input(InputSurface::Other);
            let started = controller.lock().unwrap().retry_fuse();
            if started {
                start_job_timer(
                    app_weak.clone(),
                    controller.clone(),
                    canvas.clone(),
                    job_timer.clone(),
                    toast_timer.clone(),
                );
            }
        }
    });
    app.on_frame_undock_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            record_direct_input();
            let _undock = measurement_scope("gui_comparison_undock");
            let pane = PaneSource::Frame;
            controller.lock().unwrap().undock_requested(pane);
            if let Some(app) = app_weak.upgrade() {
                push_detached_pane(&app, &controller.lock().unwrap());
                if let Err(error) = open_comparison(&app, pane, &controller, &canvas) {
                    tracing::error!("could not show the comparison window: {error}");
                    controller.lock().unwrap().undocked_window_closed(pane);
                    push_detached_pane(&app, &controller.lock().unwrap());
                    repaint(&app, &controller, &canvas);
                }
            }
        }
    });
    app.on_composite_undock_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            record_direct_input();
            let _undock = measurement_scope("gui_comparison_undock");
            let pane = PaneSource::Composite;
            controller.lock().unwrap().undock_requested(pane);
            if let Some(app) = app_weak.upgrade() {
                push_detached_pane(&app, &controller.lock().unwrap());
                if let Err(error) = open_comparison(&app, pane, &controller, &canvas) {
                    tracing::error!("could not show the comparison window: {error}");
                    controller.lock().unwrap().undocked_window_closed(pane);
                    push_detached_pane(&app, &controller.lock().unwrap());
                    repaint(&app, &controller, &canvas);
                }
            }
        }
    });
    let pointer_repaint = Rc::new(RepaintGate::default());
    app.on_canvas_scrolled({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        let gate = pointer_repaint.clone();
        move |delta_x, delta_y, x, y, ctrl, shift, alt| {
            dispatch_coalesced(&controller, &canvas, &app_weak, &gate, |controller| {
                let mods = modifiers(controller, ctrl, shift, alt);
                controller.wheel(delta_x, delta_y, x, y, mods);
                true
            });
        }
    });
    app.on_canvas_pointer({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        let gate = pointer_repaint.clone();
        move |btn, kind, x, y, ctrl, shift, alt| {
            dispatch_coalesced(&controller, &canvas, &app_weak, &gate, |controller| {
                let mods = modifiers(controller, ctrl, shift, alt);
                // `kind` is `crates/ui/ui/shell/canvas.slint`'s fold of `PointerEventKind`:
                // 0 = Down, 1 = Up or Cancel, 2 = Move. `Move` fires on every
                // mouse movement over the area, before `moved`, and carries no
                // motion of its own -- forwarded as `PointerKind::Move` rather
                // than folded into `Up`, which would end a live drag on the
                // first movement.
                let kind = match kind {
                    0 => PointerKind::Down,
                    2 => PointerKind::Move,
                    _ => PointerKind::Up,
                };
                controller.pointer(kind, button(btn), x, y, mods)
            });
        }
    });
    app.on_canvas_dragged({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |x, y| {
            dispatch_coalesced(
                &controller,
                &canvas,
                &app_weak,
                &pointer_repaint,
                |controller| {
                    controller.pointer_moved(x, y);
                    true
                },
            );
        }
    });
    app.on_canvas_resized({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            record_layout_callback();
            if let Some(app) = app_weak.upgrade() {
                let (left, right) = read_pane_geometry(&app);
                let mut guard = controller.lock().unwrap();
                match guard.detached_pane() {
                    Some(PaneSource::Frame) => {
                        guard.set_pane_geometry_for(PaneSource::Composite, right)
                    }
                    Some(PaneSource::Composite) => {
                        guard.set_pane_geometry_for(PaneSource::Frame, left)
                    }
                    None => guard.set_pane_geometry(left, right),
                }
                drop(guard);
                repaint(&app, &controller, &canvas);
            }
        }
    });
    app.on_canvas_hover_changed({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            if let Some(app) = app_weak.upgrade() {
                repaint(&app, &controller, &canvas);
            }
        }
    });
    app.on_zoom_in_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || dispatch(&controller, &canvas, &app_weak, AppController::zoom_in)
    });
    app.on_zoom_out_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || dispatch(&controller, &canvas, &app_weak, AppController::zoom_out)
    });
    app.on_zoom_fit_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || dispatch(&controller, &canvas, &app_weak, AppController::fit)
    });
    // Runs ahead of whatever holds keyboard focus, so neither a text field nor
    // an overlay can swallow the stop key.
    app.on_stop_key_pressed({
        let controller = controller.clone();
        move |text, ctrl, shift, alt, repeat| {
            let mut controller = controller.lock().unwrap();
            stop_from_key(&mut controller, &text, ctrl, shift, alt, repeat)
        }
    });
    // The five chrome keys are consulted before the rebindable table on
    // every key press, whether or not the projects overlay is open, so none
    // of them can be shadowed by a user's `settings.toml` `[input]` table.
    app.on_canvas_key_pressed({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        let load_timer = load_timer.clone();
        let toast_timer = toast_timer.clone();
        move |text, ctrl, shift, alt| {
            let mods = {
                let controller = controller.lock().unwrap();
                modifiers(&controller, ctrl, shift, alt)
            };
            let chrome = controller.lock().unwrap().chrome_key(text.as_str(), mods);
            match chrome {
                ChromeKey::None => {
                    dispatch(&controller, &canvas, &app_weak, |controller| {
                        controller.key(true, text.as_str(), mods);
                    });
                    arm_rig_poll(&app_weak, &controller);
                }
                ChromeKey::Consumed => record_gallery_input(),
                ChromeKey::RefusalDismissed => {
                    record_gallery_input();
                    close_refusal_dialog(&app_weak, &controller, &canvas);
                }
                ChromeKey::NewProject => {
                    record_surface_input(InputSurface::Other);
                    open_from_picker(
                        &controller,
                        &canvas,
                        &app_weak,
                        &load_timer,
                        DialogRequest::Entry,
                    )
                }
                ChromeKey::OpenProject => {
                    record_surface_input(InputSurface::Other);
                    open_from_picker(
                        &controller,
                        &canvas,
                        &app_weak,
                        &load_timer,
                        DialogRequest::Project,
                    )
                }
                ChromeKey::SaveProject => {
                    record_gallery_input();
                    save_active_project(&controller, &canvas, &app_weak, &toast_timer)
                }
            }
        }
    });
    app.on_canvas_key_released({
        let controller = controller.clone();
        move |text, ctrl, shift, alt| {
            record_direct_input();
            let mut controller = controller.lock().unwrap();
            let mods = modifiers(&controller, ctrl, shift, alt);
            controller.key(false, text.as_str(), mods);
        }
    });
    app.on_canvas_focus_changed({
        let controller = controller.clone();
        move || {
            record_direct_input();
            controller.lock().unwrap().clear_input_modifiers()
        }
    });
    app.on_notification_row_clicked({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |id| {
            dispatch_notifications(&controller, &app_weak, |c| {
                c.select_notification(u64::try_from(id).unwrap_or_default());
            });
        }
    });
    app.on_notification_selection_moved({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |delta| {
            dispatch_notifications(&controller, &app_weak, |c| {
                c.move_notification_selection(delta as isize);
            });
        }
    });
    app.on_notification_expansion_toggled({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch_notifications(&controller, &app_weak, |c| c.toggle_notification_expanded());
        }
    });
    app.on_notification_center_close_requested({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || dispatch_notifications(&controller, &app_weak, |c| c.close_center())
    });
    app.on_notification_acknowledge_requested({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |id| {
            dispatch_notifications(&controller, &app_weak, |c| {
                let _ = c.acknowledge_crash(u64::try_from(id).unwrap_or_default());
            });
        }
    });
    app.on_notification_diagnostics_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |id| {
            record_settings_input();
            let (open, section) = {
                let mut controller = controller.lock().unwrap();
                let open = controller.crash_diagnostics(u64::try_from(id).unwrap_or_default());
                (open, controller.settings_section())
            };
            if let Some(app) = app_weak.upgrade() {
                app.set_settings_open(open);
                app.set_settings_section(section.slug().into());
                push_performance_view(&app, &controller);
                push_storage_view(&app, &controller);
                refresh_toast(&app, &controller);
                direct_publication_scope(InputSurface::Settings);
                repaint(&app, &controller, &canvas);
            }
        }
    });
    app.on_toast_activated({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |id| {
            controller
                .lock()
                .unwrap()
                .activate_toast(u64::try_from(id).unwrap_or_default());
            if let Some(app) = app_weak.upgrade() {
                refresh_toast(&app, &controller);
                push_projects_overlay(&app, &controller.lock().unwrap());
            }
        }
    });
    app.on_toast_hold_changed({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |held| dispatch_notifications(&controller, &app_weak, |c| c.hold_toast(held))
    });
    app.on_bell_activated({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || {
            controller.lock().unwrap().toggle_center();
            if let Some(app) = app_weak.upgrade() {
                refresh_toast(&app, &controller);
                push_projects_overlay(&app, &controller.lock().unwrap());
                push_calculator(&app, &controller.lock().unwrap());
                push_analytics(&app, &controller.lock().unwrap());
            }
        }
    });
    app.on_settings_open_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            record_settings_input();
            let open = controller.lock().unwrap().open_settings();
            if let Some(app) = app_weak.upgrade() {
                app.set_settings_open(open);
                push_performance_view(&app, &controller);
                push_storage_view(&app, &controller);
                direct_publication_scope(InputSurface::Settings);
                repaint(&app, &controller, &canvas);
            }
        }
    });
    app.on_settings_close_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            record_settings_input();
            let open = controller.lock().unwrap().close_settings();
            if let Some(app) = app_weak.upgrade() {
                app.set_settings_open(open);
                direct_publication_scope(InputSurface::Settings);
                repaint(&app, &controller, &canvas);
            }
        }
    });
    app.on_settings_section_selected({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |section| {
            record_settings_input();
            let Some(parsed) = SettingsSection::from_slug(section.as_str()) else {
                return;
            };
            controller.lock().unwrap().select_settings_section(parsed);
            if let Some(app) = app_weak.upgrade() {
                app.set_input_map_viewport_y(0.0);
                app.set_settings_section(parsed.slug().into());
                push_performance_view(&app, &controller);
                push_storage_view(&app, &controller);
                direct_publication_scope(InputSurface::Settings);
            }
        }
    });
    app.on_appearance_presentation_selected({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        let canvas = canvas.clone();
        move |choice| {
            let Some(presentation) =
                crate::appearance_settings::SourcePresentation::from_slug(choice.as_str())
            else {
                return;
            };
            let save_error = {
                let mut state = controller.lock().unwrap();
                state.set_source_presentation(presentation);
                state.appearance_save_error().map(str::to_owned)
            };
            if let Some(app) = app_weak.upgrade() {
                app.set_appearance_presentation(presentation.slug().into());
                app.set_appearance_menu_open(false);
                app.set_appearance_save_error(save_error.unwrap_or_default().into());
                push_images_panel(&app, &controller.lock().unwrap());
                repaint(&app, &controller, &canvas);
            }
        }
    });
    app.on_appearance_sharpness_heatmap_toggled({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |on| {
            let save_error = {
                let mut state = controller.lock().unwrap();
                state.set_sharpness_heatmap(on);
                state.appearance_save_error().map(str::to_owned)
            };
            if let Some(app) = app_weak.upgrade() {
                app.set_appearance_sharpness_heatmap(on);
                app.set_appearance_save_error(save_error.unwrap_or_default().into());
            }
        }
    });
    app.on_appearance_reduce_motion_toggled({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |on| {
            let save_error = {
                let mut state = controller.lock().unwrap();
                state.set_reduce_motion(on);
                state.appearance_save_error().map(str::to_owned)
            };
            if let Some(app) = app_weak.upgrade() {
                app.set_appearance_reduce_motion(on);
                app.global::<Theme>().set_reduce_motion(on);
                app.set_appearance_save_error(save_error.unwrap_or_default().into());
            }
            COMPARISON_WINDOW.with(|slot| {
                if let Some(window) = slot.borrow().as_ref() {
                    window.global::<comparison::Theme>().set_reduce_motion(on);
                }
            });
        }
    });
    app.on_appearance_menu_toggled({
        let app_weak = app.as_weak();
        move || {
            if let Some(app) = app_weak.upgrade() {
                app.set_appearance_menu_open(!app.get_appearance_menu_open());
            }
        }
    });
    app.on_storage_open_requested({
        let controller = controller.clone();
        move |row| controller.lock().unwrap().open_storage_folder(&row)
    });
    app.on_storage_clear_requested({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || {
            record_surface_input(InputSurface::Other);
            controller.lock().unwrap().clear_stage_cache();
            if let Some(app) = app_weak.upgrade() {
                push_storage_view(&app, &controller);
                direct_publication_scope(InputSurface::Other);
            }
        }
    });
    app.on_update_check_on_start_toggled({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |on| {
            record_surface_input(InputSurface::Other);
            controller.lock().unwrap().set_update_check_on_start(on);
            if let Some(app) = app_weak.upgrade() {
                push_update_controls_view(&app, &controller);
                direct_publication_scope(InputSurface::Other);
            }
        }
    });
    app.on_update_check_now_requested({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || {
            record_surface_input(InputSurface::Other);
            // The check reports through the sink and needs no join.
            drop(controller.lock().unwrap().check_for_updates_now());
            if let Some(app) = app_weak.upgrade() {
                push_update_controls_view(&app, &controller);
                direct_publication_scope(InputSurface::Other);
            }
        }
    });
    app.on_update_skip_requested({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || {
            record_surface_input(InputSurface::Other);
            controller.lock().unwrap().skip_update_version();
            if let Some(app) = app_weak.upgrade() {
                push_update_controls_view(&app, &controller);
                direct_publication_scope(InputSurface::Other);
            }
        }
    });
    app.on_update_page_requested({
        let controller = controller.clone();
        move || {
            record_surface_input(InputSurface::Other);
            controller.lock().unwrap().open_update_page();
        }
    });
    app.on_performance_gpu_toggled({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |on| {
            record_surface_input(InputSurface::Other);
            controller.lock().unwrap().set_gpu_fusion(on);
            if let Some(app) = app_weak.upgrade() {
                push_performance_view(&app, &controller);
                direct_publication_scope(InputSurface::Other);
            }
        }
    });
    app.on_performance_host_cap_edited({
        let controller = controller.clone();
        move |text| {
            record_surface_input(InputSurface::Other);
            controller
                .lock()
                .unwrap()
                .edit_host_memory_cap(text.as_str());
            direct_publication_scope(InputSurface::Other);
        }
    });
    app.on_performance_vram_cap_edited({
        let controller = controller.clone();
        move |text| {
            record_surface_input(InputSurface::Other);
            controller.lock().unwrap().edit_vram_cap(text.as_str());
            direct_publication_scope(InputSurface::Other);
        }
    });
    app.on_performance_cap_committed({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || performance_change(&app_weak, &controller, |c| c.commit_cap_drafts())
    });
    app.on_performance_host_unit_toggled({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || performance_change(&app_weak, &controller, |c| c.toggle_host_unit_list())
    });
    app.on_performance_vram_unit_toggled({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || performance_change(&app_weak, &controller, |c| c.toggle_vram_unit_list())
    });
    app.on_performance_host_unit_selected({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |unit| performance_change(&app_weak, &controller, |c| c.set_host_cap_unit(&unit))
    });
    app.on_performance_vram_unit_selected({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |unit| performance_change(&app_weak, &controller, |c| c.set_vram_cap_unit(&unit))
    });
    app.on_performance_unit_dismissed({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || performance_change(&app_weak, &controller, |c| c.close_unit_lists())
    });
    app.on_performance_host_cap_cursor_moved({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |cursor_x, viewport_width| {
            record_surface_input(InputSurface::Other);
            controller
                .lock()
                .unwrap()
                .host_memory_cap_cursor_moved(cursor_x, viewport_width);
            if let Some(app) = app_weak.upgrade() {
                push_performance(&app, &controller, Some(EditedCap::HostMemory));
                direct_publication_scope(InputSurface::Other);
            }
        }
    });
    app.on_performance_vram_cap_cursor_moved({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |cursor_x, viewport_width| {
            record_surface_input(InputSurface::Other);
            controller
                .lock()
                .unwrap()
                .vram_cap_cursor_moved(cursor_x, viewport_width);
            if let Some(app) = app_weak.upgrade() {
                push_performance(&app, &controller, Some(EditedCap::Vram));
                direct_publication_scope(InputSurface::Other);
            }
        }
    });
    app.on_diagnostics_minidumps_toggled({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |include| {
            record_surface_input(InputSurface::Other);
            // Detached: the rescan's own outcome reaches the window through
            // the sink, the same way `on_diagnostics_primary_clicked`'s
            // write does below.
            let _ = controller.lock().unwrap().set_include_minidumps(include);
            if let Some(app) = app_weak.upgrade() {
                push_diagnostics_view(&app, &controller);
                direct_publication_scope(InputSurface::Other);
            }
        }
    });
    app.on_diagnostics_destination_edited({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |text| {
            record_surface_input(InputSurface::Other);
            // Detached: the existence check's answer reaches the window
            // through the sink.
            let _ = controller.lock().unwrap().set_destination(text.as_str());
            if let Some(app) = app_weak.upgrade() {
                push_diagnostics_destination(&app, &controller);
                direct_publication_scope(InputSurface::Other);
            }
        }
    });
    app.on_diagnostics_destination_cursor_moved({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |cursor_x, viewport_width| {
            record_surface_input(InputSurface::Other);
            controller
                .lock()
                .unwrap()
                .diagnostics_destination_cursor_moved(cursor_x, viewport_width);
            if let Some(app) = app_weak.upgrade() {
                push_diagnostics_destination(&app, &controller);
                direct_publication_scope(InputSurface::Other);
            }
        }
    });
    app.on_input_map_scrollbar_pointer({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |kind, y, content_y, content_height, viewport_height| {
            record_settings_input();
            let offset = controller.lock().unwrap().input_map_scrollbar_pointer(
                pointer_kind(kind),
                y,
                content_y,
                content_height,
                viewport_height,
            );
            if let (Some(offset), Some(app)) = (offset, app_weak.upgrade()) {
                app.set_input_map_viewport_y(-offset);
            }
        }
    });
    app.on_choice_list_scrollbar_pointer({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |kind, y, content_y, content_height, viewport_height| {
            record_settings_input();
            let offset = controller.lock().unwrap().choice_list_scrollbar_pointer(
                pointer_kind(kind),
                y,
                content_y,
                content_height,
                viewport_height,
            );
            if let (Some(offset), Some(app)) = (offset, app_weak.upgrade()) {
                app.set_choice_list_viewport_y(-offset);
            }
        }
    });
    // The Live stack tab's scrollbars take a press on the thumb alone.
    let live_press = || {
        let controller = controller.clone();
        move |kind, y, content_y, content_height, viewport_height| {
            record_settings_input();
            controller.lock().unwrap().live_settings_scrollbar_pointer(
                pointer_kind(kind),
                y,
                content_y,
                content_height,
                viewport_height,
            );
        }
    };
    app.on_live_settings_scrollbar_pointer(live_press());
    app.on_live_frames_scrollbar_pointer(live_press());
    app.on_live_run_scrollbar_pointer(live_press());
    let flickable_drag = |scroll_to: fn(&AppWindow, f32)| {
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |y, content_height, viewport_height| {
            record_settings_input();
            let offset = controller.lock().unwrap().flickable_scrollbar_dragged(
                y,
                content_height,
                viewport_height,
            );
            if let (Some(offset), Some(app)) = (offset, app_weak.upgrade()) {
                scroll_to(&app, -offset);
            }
        }
    };
    app.on_input_map_scrollbar_dragged(flickable_drag(AppWindow::set_input_map_viewport_y));
    app.on_live_settings_scrollbar_dragged(flickable_drag(AppWindow::set_live_settings_viewport_y));
    app.on_choice_list_scrollbar_dragged(flickable_drag(AppWindow::set_choice_list_viewport_y));
    app.on_live_frames_scrollbar_dragged(flickable_drag(AppWindow::set_live_frames_viewport_y));
    app.on_live_run_gaps_scrollbar_dragged(flickable_drag(AppWindow::set_live_run_gaps_viewport_y));
    app.on_live_run_positions_scrollbar_dragged(flickable_drag(
        AppWindow::set_live_run_positions_viewport_y,
    ));
    app.on_diagnostics_manifest_scrollbar_pointer({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |kind, y| {
            // `kind` is `ff_manifest_list.slint`'s fold of `PointerEventKind`,
            // the same convention `canvas-pointer` uses: 0 = Down, 1 = Up or
            // Cancel, 2 = Move.
            let kind = match kind {
                0 => PointerKind::Down,
                2 => PointerKind::Move,
                _ => PointerKind::Up,
            };
            record_surface_input(InputSurface::Other);
            dispatch_manifest_scroll(&controller, &app_weak, |c| {
                c.manifest_scrollbar_pointer(kind, y)
            });
        }
    });
    app.on_diagnostics_manifest_scrollbar_dragged({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |y| {
            record_surface_input(InputSurface::Other);
            dispatch_manifest_scroll(&controller, &app_weak, |c| c.manifest_scrollbar_dragged(y));
        }
    });
    app.on_diagnostics_manifest_viewport_height_changed({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |height| {
            record_layout_callback();
            dispatch_manifest_scroll(&controller, &app_weak, |c| {
                c.set_manifest_viewport_height(height)
            });
        }
    });
    app.on_diagnostics_manifest_scrolled({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |delta| {
            record_surface_input(InputSurface::Other);
            dispatch_manifest_scroll(&controller, &app_weak, |c| c.manifest_scrolled(delta));
        }
    });
    app.on_diagnostics_primary_clicked({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || {
            record_surface_input(InputSurface::Other);
            // Detached: the write's own outcome reaches the window through
            // the sink, not through this handle. Every click starts a write
            // -- a finished bundle re-derives a fresh timestamped
            // destination first, so exporting again needs no extra click.
            let _ = controller.lock().unwrap().start_bundle_write();
            if let Some(app) = app_weak.upgrade() {
                push_diagnostics_view(&app, &controller);
                direct_publication_scope(InputSurface::Other);
            }
        }
    });

    // The entry path: `open_paths`'s own sink pushes every property a load
    // raises (`ShellEvent::LoadReady` and friends); the load timer's repaint
    // feeds the canvas for whichever tab the open landed on.
    app.on_open_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        let load_timer = load_timer.clone();
        move || {
            record_surface_input(InputSurface::Other);
            open_from_picker(
                &controller,
                &canvas,
                &app_weak,
                &load_timer,
                DialogRequest::Images,
            )
        }
    });
    app.on_plus_clicked({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || dispatch(&controller, &canvas, &app_weak, AppController::select_plus)
    });
    app.on_live_range_edited({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |field, text| {
            let field = match field.as_str() {
                "start" => RangeField::Start,
                "end" => RangeField::End,
                _ => RangeField::Step,
            };
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.live_edit_range(field, text.as_str());
            });
        }
    });
    app.on_live_timing_edited({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |id, text| {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.live_edit_timing(id.as_str(), text.as_str());
            });
        }
    });
    app.on_live_second_axis_edited({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |id, text| {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.live_edit_second_axis(id.as_str(), text.as_str());
            });
        }
    });
    app.on_live_reshoot_stepped({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |delta| {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.live_step_reshoot(i64::from(delta));
            });
        }
    });
    app.on_live_align_frames_toggled({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.live_toggle_align_frames();
            });
        }
    });
    app.on_live_output_folder_edited({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |text| {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.live_set_output_folder(PathBuf::from(text.as_str()));
            });
        }
    });
    app.on_live_output_folder_requested({
        let controller = controller.clone();
        move || {
            let folder = controller.lock().unwrap().live_output_folder();
            let Some(folder) = folder else {
                return;
            };
            let controller = controller.clone();
            picker::request(DialogRequest::FolderAt(folder), move |answer| {
                if let Some(folder) = chosen_path(answer) {
                    controller.lock().unwrap().live_set_output_folder(folder);
                }
            });
        }
    });
    let rig_command = |mutate: fn(&mut AppController)| {
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch(&controller, &canvas, &app_weak, mutate);
            settle_rig_input(&app_weak, &controller);
        }
    };
    app.on_rig_menu_toggled(rig_command(AppController::toggle_rig_menu));
    app.on_jog_back_pressed(rig_command(|c| c.jog(-1)));
    app.on_jog_forward_pressed(rig_command(|c| c.jog(1)));
    app.on_jog_mode_menu_toggled(rig_command(AppController::toggle_jog_mode_menu));
    app.on_jog_start_pressed(rig_command(|c| c.press_jog_end(RangeField::Start)));
    app.on_jog_end_pressed(rig_command(|c| c.press_jog_end(RangeField::End)));
    app.on_jog_stop_pressed(rig_command(|c| c.stop_jog()));
    app.on_start_capture_requested(rig_command(AppController::start_capture));
    app.on_capture_pause_requested(rig_command(AppController::pause_capture));
    app.on_capture_resume_requested(rig_command(AppController::resume_capture));
    app.on_capture_stop_requested(rig_command(AppController::stop_capture));
    app.on_resume_list_picked({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |key| {
            dispatch(&controller, &canvas, &app_weak, |c| {
                c.resume_list_select(key.as_str())
            })
        }
    });
    app.on_resume_list_cancelled(rig_command(AppController::resume_list_cancel));
    app.on_resume_list_confirmed(rig_command(AppController::resume_list_confirm));
    app.on_series_stop_cancelled(rig_command(AppController::series_stop_cancelled));
    app.on_series_stop_confirmed(rig_command(AppController::series_stop_confirmed));
    app.on_live_close_cancelled(rig_command(AppController::live_close_cancelled));
    app.on_live_close_confirmed(rig_command(AppController::live_close_confirmed));
    app.on_jog_move_cancelled(rig_command(AppController::cancel_move));
    app.on_jog_move_confirmed(rig_command(|c| c.confirm_move(false)));
    app.on_jog_move_confirmed_for_session(rig_command(|c| c.confirm_move(true)));
    app.on_live_find_range_opened(rig_command(AppController::open_find_range));
    app.on_live_find_range_closed(rig_command(AppController::close_find_range));
    app.on_live_search_pressed({
        let search = rig_command(AppController::search);
        let stop = rig_command(AppController::stop_search);
        move |stop_shown| if stop_shown { stop() } else { search() }
    });
    app.on_live_use_range_pressed(rig_command(AppController::use_range));
    app.on_live_find_range_edited({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |field, text| {
            let field = match field.as_str() {
                "from" => SearchField::From,
                "to" => SearchField::To,
                _ => SearchField::Step,
            };
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.find_range_edit(field, text.as_str());
            });
        }
    });
    app.on_jog_fine_chosen({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |fine| dispatch(&controller, &canvas, &app_weak, |c| c.set_jog_fine(fine))
    });
    app.on_jog_mode_chosen({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |id| {
            dispatch(&controller, &canvas, &app_weak, |c| {
                c.set_jog_mode(id == "goto")
            })
        }
    });
    app.on_rig_action_pressed(rig_command(AppController::press_rig_action));
    app.on_rig_driver_confirmed(rig_command(AppController::confirm_rig_driver));
    app.on_rig_driver_declined(rig_command(AppController::decline_rig_driver));
    app.on_rig_test_pressed(rig_command(AppController::press_rig_menu_test));
    app.on_rig_test_closed(rig_command(AppController::close_rig_test));
    app.on_test_close_cancelled(rig_command(AppController::test_close_cancelled));
    app.on_test_close_confirmed(rig_command(AppController::test_close_confirmed));
    // Opening the editor closes the overlays that share its place, which a
    // rig input's own push does not show.
    let rig_open_command = |mutate: fn(&mut AppController)| {
        let command = rig_command(mutate);
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || {
            command();
            if let Some(app) = app_weak.upgrade() {
                push_overlays(&app, &controller);
            }
        }
    };
    app.on_rig_settings_requested(rig_open_command(AppController::open_rig_settings));
    app.on_rig_settings_closed(rig_command(AppController::close_rig_settings));
    app.on_rig_settings_saved(rig_command(AppController::save_rig_settings));
    app.on_rig_profile_deleted(rig_command(AppController::delete_rig_profile));
    app.on_rig_new_profile_requested(rig_open_command(AppController::open_new_rig_profile));
    app.on_rig_profile_delete_asked(rig_command(AppController::ask_rig_profile_delete));
    app.on_rig_profile_delete_cancelled(rig_command(AppController::cancel_rig_profile_delete));
    let rig_edit = {
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |mutate: &mut dyn FnMut(&mut AppController)| {
            dispatch(&controller, &canvas, &app_weak, |c| mutate(c));
            settle_rig_input(&app_weak, &controller);
        }
    };
    app.on_rig_name_edited({
        let edit = rig_edit.clone();
        move |name| edit(&mut |c| c.edit_rig_settings(|e| e.edit_name(&name)))
    });
    app.on_rig_kind_chosen({
        let edit = rig_edit.clone();
        move |column, id| {
            edit(&mut |c| {
                c.edit_rig_settings(|e| {
                    if let Some(column) = Column::named(&column) {
                        e.choose_kind(column, Some(id.as_str()));
                    }
                });
            });
        }
    });
    app.on_rig_settings_menu_toggled({
        let edit = rig_edit.clone();
        move |menu| edit(&mut |c| c.toggle_rig_settings_menu(&menu))
    });
    app.on_rig_field_edited({
        let edit = rig_edit.clone();
        move |column, id, text| {
            edit(&mut |c| {
                c.edit_rig_settings(|e| {
                    let Some(column) = Column::named(&column) else {
                        return;
                    };
                    let segmented = e
                        .fields(column)
                        .iter()
                        .any(|f| f.id() == id.as_str() && f.control() == Control::Segmented);
                    if segmented {
                        e.choose_segment(column, &id, &text);
                    } else {
                        e.edit_field(column, &id, &text);
                    }
                });
            });
        }
    });
    app.on_rig_field_removed({
        let edit = rig_edit.clone();
        move |column, id| {
            edit(&mut |c| {
                c.edit_rig_settings(|e| {
                    Column::named(&column)
                        .into_iter()
                        .for_each(|col| e.remove_field(col, &id));
                });
            });
        }
    });
    app.on_rig_folder_requested({
        let controller = controller.clone();
        let edit = rig_edit.clone();
        move |column, id| {
            let Some(column) = Column::named(&column) else {
                return;
            };
            let start = controller
                .lock()
                .unwrap()
                .rig()
                .editor()
                .and_then(|editor| editor.folder_start(column, &id));
            let Some(start) = start else {
                return;
            };
            let edit = edit.clone();
            picker::request(DialogRequest::FolderAt(start), move |answer| {
                if let Some(folder) = chosen_path(answer) {
                    edit(&mut |c| {
                        c.edit_rig_settings(|e| e.choose_folder(column, &id, &folder));
                    });
                }
            });
        }
    });
    app.on_rig_device_auto_toggled({
        let edit = rig_edit.clone();
        move |column, id, on| {
            edit(&mut |c| {
                if let Some(column) = Column::named(&column) {
                    c.toggle_rig_device_auto(column, &id, on);
                }
            });
        }
    });
    app.on_rig_device_search_pressed({
        let edit = rig_edit.clone();
        move |column, id| {
            edit(&mut |c| {
                if let Some(column) = Column::named(&column) {
                    c.press_rig_device_search(column, &id);
                }
            });
        }
    });
    app.on_device_choice_picked({
        let edit = rig_edit.clone();
        move |value| edit(&mut |c| c.select_rig_device(&value))
    });
    app.on_device_choice_cancelled(rig_command(AppController::cancel_rig_device_choice));
    app.on_device_choice_confirmed(rig_command(AppController::confirm_rig_device_choice));
    app.on_rig_row_added({
        let edit = rig_edit.clone();
        move |group| {
            edit(&mut |c| {
                c.edit_rig_settings(|e| {
                    Column::named(&group)
                        .into_iter()
                        .for_each(|col| e.add_row(col))
                });
            });
        }
    });
    app.on_rig_row_edited({
        let edit = rig_edit.clone();
        move |group, index, key, text| {
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            edit(&mut |c| {
                c.edit_rig_settings(|e| {
                    Column::named(&group)
                        .into_iter()
                        .for_each(|col| e.edit_row(col, index, &key, &text));
                });
            });
        }
    });
    app.on_rig_row_removed({
        let edit = rig_edit.clone();
        move |group, index| {
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            edit(&mut |c| {
                c.edit_rig_settings(|e| {
                    Column::named(&group)
                        .into_iter()
                        .for_each(|col| e.remove_row(col, index));
                });
            });
        }
    });
    app.on_rig_profile_chosen({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |name| {
            dispatch(&controller, &canvas, &app_weak, |controller| {
                if let Err(err) = controller.select_rig_profile(&name) {
                    tracing::warn!("capture profile {name}: {err}");
                }
            });
            settle_rig_input(&app_weak, &controller);
        }
    });
    app.on_live_stack_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch(
                &controller,
                &canvas,
                &app_weak,
                AppController::take_live_stack,
            )
        }
    });
    app.on_tab_selected({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |i| {
            dispatch(&controller, &canvas, &app_weak, |controller| {
                controller.select_project(i as usize);
            })
        }
    });
    app.on_tab_closed({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |i| {
            dispatch(&controller, &canvas, &app_weak, |controller| {
                controller.request_close(i as usize);
            })
        }
    });
    app.on_tab_scroll_left({
        let controller = controller.clone();
        move || {
            record_gallery_input();
            controller.lock().unwrap().scroll_tabs(-1)
        }
    });
    app.on_tab_scroll_right({
        let controller = controller.clone();
        move || {
            record_gallery_input();
            controller.lock().unwrap().scroll_tabs(1)
        }
    });
    app.on_tab_region_width_changed({
        let controller = controller.clone();
        move |width| {
            record_layout_callback();
            controller.lock().unwrap().set_tab_region_width(width)
        }
    });
    // A `changed` handler never fires for the initial value, so the
    // viewport's first measurement is read here once.
    controller
        .lock()
        .unwrap()
        .set_tab_region_width(app.get_tab_region_width());
    app.on_question_open_as_one({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        let load_timer = load_timer.clone();
        move || {
            record_gallery_input();
            let _ = controller
                .lock()
                .unwrap()
                .answer_question(OpenAs::OneProject);
            // The answer's decode runs on a worker, so nothing else pushes
            // `question_open` before it settles -- closed here instead.
            // When a load is already in flight, the question stays pending
            // and the next `push_projects` reopens the dialog.
            if let Some(app) = app_weak.upgrade() {
                app.set_question_open(false);
                direct_publication_scope(InputSurface::Gallery);
                repaint(&app, &controller, &canvas);
            }
            start_load_timer(
                app_weak.clone(),
                controller.clone(),
                canvas.clone(),
                &load_timer,
                Vec::new(),
            );
        }
    });
    app.on_question_open_as_many({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        let load_timer = load_timer.clone();
        move || {
            record_gallery_input();
            let _ = controller
                .lock()
                .unwrap()
                .answer_question(OpenAs::NProjects);
            if let Some(app) = app_weak.upgrade() {
                app.set_question_open(false);
                direct_publication_scope(InputSurface::Gallery);
                repaint(&app, &controller, &canvas);
            }
            start_load_timer(
                app_weak.clone(),
                controller.clone(),
                canvas.clone(),
                &load_timer,
                Vec::new(),
            );
        }
    });
    app.on_question_cancelled({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            record_gallery_input();
            controller.lock().unwrap().cancel_question();
            if let Some(app) = app_weak.upgrade() {
                app.set_question_open(false);
                direct_publication_scope(InputSurface::Gallery);
                repaint(&app, &controller, &canvas);
            }
        }
    });
    app.on_refusal_dismissed({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            record_gallery_input();
            controller.lock().unwrap().dismiss_refusal();
            close_refusal_dialog(&app_weak, &controller, &canvas);
        }
    });
    app.on_refusal_confirmed({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        let load_timer = load_timer.clone();
        move || {
            record_gallery_input();
            let action = controller.lock().unwrap().refusal_action();
            controller.lock().unwrap().dismiss_refusal();
            close_refusal_dialog(&app_weak, &controller, &canvas);
            match action {
                Some(RefusalAction::PickFolder) => open_from_picker(
                    &controller,
                    &canvas,
                    &app_weak,
                    &load_timer,
                    DialogRequest::Entry,
                ),
                Some(RefusalAction::LocateTab(id)) => {
                    locate_from_picker(&controller, move |c, folder| {
                        c.locate_frames(LocateTarget::Tab(id), folder);
                    });
                }
                Some(RefusalAction::Close) | None => {}
            }
        }
    });
    app.on_mismatch_open_anyway({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || {
            controller.lock().unwrap().open_anyway();
            if let Some(app) = app_weak.upgrade() {
                push_projects(&app, &controller);
                push_project_dialogs(&app, &controller.lock().unwrap());
            }
        }
    });
    app.on_mismatch_locate_frames({
        let controller = controller.clone();
        move || {
            locate_from_picker(&controller, |c, folder| {
                c.locate_frames(LocateTarget::Mismatch, folder);
            })
        }
    });
    app.on_mismatch_cancelled({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || {
            controller.lock().unwrap().cancel_mismatch();
            if let Some(app) = app_weak.upgrade() {
                push_project_dialogs(&app, &controller.lock().unwrap());
            }
        }
    });
    app.on_sources_missing_locate_frames({
        let controller = controller.clone();
        move || {
            locate_from_picker(&controller, |c, folder| {
                c.locate_sources_notice(folder);
            })
        }
    });
    app.on_sources_missing_closed({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move || {
            controller.lock().unwrap().close_sources_notice();
            if let Some(app) = app_weak.upgrade() {
                push_project_dialogs(&app, &controller.lock().unwrap());
            }
        }
    });
    app.on_toast_dismissed({
        let controller = controller.clone();
        let toast_timer = toast_timer.clone();
        let app_weak = app.as_weak();
        move || {
            record_surface_input(InputSurface::Other);
            controller.lock().unwrap().dismiss_visible_toast();
            if let Some(app) = app_weak.upgrade() {
                push_toast(&app, &controller, &toast_timer);
                direct_publication_scope(InputSurface::Other);
            }
        }
    });

    // The settings panel: every callback is a one-line forward,
    // `AppController` alone decides what a row's own kind, section and id
    // mean.
    app.on_settings_param_changed({
        let controller = controller.clone();
        move |section, id, fraction| {
            record_settings_input();
            controller
                .lock()
                .unwrap()
                .set_param_fraction(section.as_str(), id.as_str(), fraction);
        }
    });
    app.on_settings_param_stepped({
        let controller = controller.clone();
        move |section, id, direction| {
            record_settings_input();
            controller
                .lock()
                .unwrap()
                .step_param(section.as_str(), id.as_str(), direction);
        }
    });
    app.on_settings_param_text_edited({
        let controller = controller.clone();
        move |section, id, text| {
            record_settings_input();
            controller
                .lock()
                .unwrap()
                .set_param_text(section.as_str(), id.as_str(), text.as_str());
        }
    });
    app.on_settings_algorithm_selected({
        let controller = controller.clone();
        move |section, id| {
            record_settings_input();
            let mut controller = controller.lock().unwrap();
            if section.as_str() == "align" {
                controller.set_align_algorithm(id.as_str());
            } else {
                controller.set_fuse_algorithm(id.as_str());
            }
        }
    });
    app.on_settings_reset_all({
        let controller = controller.clone();
        move || {
            record_settings_input();
            controller.lock().unwrap().reset_all_sections()
        }
    });
    app.on_settings_menu_toggled({
        let controller = controller.clone();
        move |section, id| {
            record_settings_input();
            controller
                .lock()
                .unwrap()
                .toggle_param_menu_for(section.as_str(), id.as_str());
        }
    });
    app.on_settings_more_toggled({
        let controller = controller.clone();
        move |section| {
            record_settings_input();
            controller
                .lock()
                .unwrap()
                .toggle_section_more(section.as_str());
        }
    });
    app.on_settings_scrolled({
        let controller = controller.clone();
        move |delta| {
            record_settings_input();
            controller.lock().unwrap().scroll_settings_panel(delta)
        }
    });
    app.on_settings_scrollbar_pointer({
        let controller = controller.clone();
        move |kind, y| {
            record_settings_input();
            // `crates/ui/ui/components/ff_scrollbar.slint`'s own fold of
            // `PointerEventKind`, the same convention as `canvas.slint`'s:
            // 0 = Down, 1 = Up or Cancel, 2 = Move.
            let kind = match kind {
                0 => PointerKind::Down,
                2 => PointerKind::Move,
                _ => PointerKind::Up,
            };
            controller.lock().unwrap().scrollbar_pointer(kind, y);
        }
    });
    app.on_settings_scrollbar_dragged({
        let controller = controller.clone();
        move |y| {
            record_settings_input();
            controller.lock().unwrap().scrollbar_dragged(y)
        }
    });
    app.on_settings_viewport_height_changed({
        let controller = controller.clone();
        move |height| {
            record_layout_callback();
            controller
                .lock()
                .unwrap()
                .set_settings_viewport_height(height);
        }
    });

    // The `Images` panel's own scroll -- `FFScrollbar`'s twin wiring above.
    // The list scrolls itself; the controller mirrors the offset. A move
    // the scrollbar path already caused is not counted as a second input.
    app.on_images_viewport_scrolled({
        let controller = controller.clone();
        move |offset| {
            if controller.lock().unwrap().images_viewport_scrolled(offset) {
                record_images_input();
                direct_publication_scope(InputSurface::Images);
            }
        }
    });
    // A plain wheel over an `Images` row steps the source row, which also
    // needs a repaint; a refused wheel is the list's own scroll and gets none.
    app.on_images_frame_wheel({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |row, delta| {
            let used = controller
                .lock()
                .unwrap()
                .images_list_wheel(row as usize, delta);
            if used {
                dispatch(&controller, &canvas, &app_weak, |_| {});
            }
            used
        }
    });
    app.on_images_scrollbar_pointer({
        let controller = controller.clone();
        move |kind, y| {
            record_images_input();
            let kind = match kind {
                0 => PointerKind::Down,
                2 => PointerKind::Move,
                _ => PointerKind::Up,
            };
            controller.lock().unwrap().images_scrollbar_pointer(kind, y);
        }
    });
    app.on_images_scrollbar_dragged({
        let controller = controller.clone();
        move |y| {
            record_images_input();
            controller.lock().unwrap().images_scrollbar_dragged(y)
        }
    });
    app.on_images_viewport_height_changed({
        let controller = controller.clone();
        move |height| {
            record_layout_callback();
            controller
                .lock()
                .unwrap()
                .set_images_viewport_height(height)
        }
    });
    // The `Checkpoints` panel's own scroll and selection -- `FFScrollbar`'s
    // twin wiring above.
    app.on_checkpoint_scrolled({
        let controller = controller.clone();
        move |delta| {
            record_surface_input(InputSurface::Other);
            controller.lock().unwrap().scroll_checkpoints_panel(delta)
        }
    });
    app.on_checkpoint_scrollbar_pointer({
        let controller = controller.clone();
        move |kind, y| {
            record_surface_input(InputSurface::Other);
            let kind = match kind {
                0 => PointerKind::Down,
                2 => PointerKind::Move,
                _ => PointerKind::Up,
            };
            controller
                .lock()
                .unwrap()
                .checkpoints_scrollbar_pointer(kind, y);
        }
    });
    app.on_checkpoint_scrollbar_dragged({
        let controller = controller.clone();
        move |y| {
            record_surface_input(InputSurface::Other);
            controller.lock().unwrap().checkpoints_scrollbar_dragged(y)
        }
    });
    app.on_checkpoint_viewport_height_changed({
        let controller = controller.clone();
        move |height| {
            controller
                .lock()
                .unwrap()
                .set_checkpoints_viewport_height(height)
        }
    });
    controller
        .lock()
        .unwrap()
        .set_checkpoints_viewport_height(app.get_checkpoint_viewport_height());
    app.on_checkpoint_selected({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |i| {
            dispatch(&controller, &canvas, &app_weak, |c| {
                c.select_checkpoint_row(i as usize)
            })
        }
    });

    app.on_checkpoint_delete_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |i| {
            dispatch(&controller, &canvas, &app_weak, |c| {
                c.request_checkpoint_delete(i as usize)
            })
        }
    });
    app.on_checkpoint_delete_cancelled({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch_gallery(&controller, &canvas, &app_weak, |c| {
                c.cancel_checkpoint_delete()
            })
        }
    });
    app.on_checkpoint_delete_confirmed({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch_gallery(&controller, &canvas, &app_weak, |c| {
                c.confirm_checkpoint_delete()
            })
        }
    });

    app.on_images_add_frames_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        let toast_timer = toast_timer.clone();
        move || {
            record_images_input();
            let tab_id = active_tab_id(&controller);
            let (controller, canvas) = (controller.clone(), canvas.clone());
            let (app_weak, toast_timer) = (app_weak.clone(), toast_timer.clone());
            picker::request(DialogRequest::Frames, move |answer| {
                // The frames belong to the tab that asked for them.
                let Some(paths) = answer.filter(|_| active_tab_id(&controller) == tab_id) else {
                    return;
                };
                dispatch(&controller, &canvas, &app_weak, |controller| {
                    let _ = controller.add_frames(&paths);
                });
                if let Some(app) = app_weak.upgrade() {
                    push_toast(&app, &controller, &toast_timer);
                }
            });
        }
    });
    app.on_images_sort_menu_toggled({
        let controller = controller.clone();
        move || {
            record_images_input();
            controller.lock().unwrap().toggle_images_sort_menu()
        }
    });
    app.on_images_sort_selected({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |id| {
            record_images_input();
            let sort = match id.as_str() {
                "capture-time" => crate::images::FrameSort::CaptureTime,
                _ => crate::images::FrameSort::Name,
            };
            dispatch(&controller, &canvas, &app_weak, |controller| {
                controller.set_frame_sort(sort);
            });
        }
    });
    app.on_images_frame_excluded_toggled({
        let controller = controller.clone();
        move |i| {
            record_images_input();
            let mut controller = controller.lock().unwrap();
            if let Some(frame) = controller.image_row_frame(i as usize) {
                controller.toggle_frame_excluded(frame);
            }
        }
    });
    app.on_images_frame_selected({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |i| {
            dispatch(&controller, &canvas, &app_weak, |controller| {
                controller.select_image_row(i as usize);
            });
        }
    });
    app.on_analytics_frame_chosen({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |i| {
            let Ok(index) = usize::try_from(i) else {
                return;
            };
            dispatch(&controller, &canvas, &app_weak, |controller| {
                controller.select_analytics_frame(index);
            });
        }
    });
    app.on_images_frame_keyboard_moved({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |delta| {
            record_images_input();
            dispatch(&controller, &canvas, &app_weak, |controller| {
                controller.select_adjacent_image_row(delta);
            });
        }
    });
    app.on_images_frame_remove_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |i| {
            dispatch(&controller, &canvas, &app_weak, |controller| {
                if let Some(frame) = controller.image_row_frame(i as usize) {
                    controller.remove_frame(frame);
                }
            });
        }
    });
    app.on_frame_warning_cancelled({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch_shared(
                InputSurface::Images,
                &controller,
                &canvas,
                &app_weak,
                |controller| {
                    controller.cancel_frame_change();
                },
            );
        }
    });
    app.on_frame_warning_confirmed({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        let job_timer = job_timer.clone();
        let toast_timer = toast_timer.clone();
        move || {
            dispatch(&controller, &canvas, &app_weak, |controller| {
                controller.confirm_frame_change();
            });
            poll_if_work_pending(&app_weak, &controller, &canvas, &job_timer, &toast_timer);
        }
    });
    app.on_frame_warning_secondary_pressed({
        let controller = controller.clone();
        move || {
            let mut controller = controller.lock().unwrap();
            let copy = controller.pending_frame_change();
            if copy.as_ref().is_some_and(|c| c.keep_existing_button) {
                record_images_input();
                controller.keep_existing();
            } else if copy.is_some_and(|c| c.exclude_instead_button) {
                record_images_input();
                controller.exclude_instead();
            } else {
                record_gallery_input();
                controller.new_project_instead();
            }
        }
    });
    app.on_frame_warning_tertiary_pressed({
        let controller = controller.clone();
        move || {
            record_gallery_input();
            controller.lock().unwrap().new_project_instead();
        }
    });
    app.on_divergence_discarded({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            controller.lock().unwrap().discard_fused();
            if let Some(app) = app_weak.upgrade() {
                push_projects(&app, &controller);
                repaint(&app, &controller, &canvas);
            }
        }
    });
    app.on_divergence_kept({
        let toast_timer = toast_timer.clone();
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            controller.lock().unwrap().keep_fused();
            if let Some(app) = app_weak.upgrade() {
                push_projects(&app, &controller);
                repaint(&app, &controller, &canvas);
                push_toast(&app, &controller, &toast_timer);
            }
        }
    });
    app.on_rail_close_cancelled({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.rail_close_cancelled();
            });
        }
    });
    app.on_rail_close_confirmed({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch_gallery(
                &controller,
                &canvas,
                &app_weak,
                AppController::rail_close_confirmed,
            );
        }
    });
    app.on_close_guard_cancelled({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.close_guard_cancelled();
            });
        }
    });
    app.on_close_guard_secondary_pressed({
        let guard = GuardSave {
            controller: controller.clone(),
            canvas: canvas.clone(),
            app_weak: app.as_weak(),
            job_timer: job_timer.clone(),
            toast_timer: toast_timer.clone(),
        };
        move || {
            record_gallery_input();
            guard.clone().secondary();
        }
    });
    app.on_close_guard_confirmed({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        let job_timer = job_timer.clone();
        let toast_timer = toast_timer.clone();
        move || {
            dispatch_gallery(
                &controller,
                &canvas,
                &app_weak,
                AppController::close_guard_confirmed,
            );
            poll_if_work_pending(&app_weak, &controller, &canvas, &job_timer, &toast_timer);
        }
    });
    push_calculator(app, &controller.lock().unwrap());
    push_analytics(app, &controller.lock().unwrap());
    app.on_analytics_toggled({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.toggle_analytics();
            });
        }
    });
    app.on_calculator_toggled({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.toggle_calculator();
            });
        }
    });
    app.on_calculator_optics_chosen({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |label| {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.calculator_set_optics(label.as_str());
            });
        }
    });
    app.on_calculator_field_edited({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |slot, text| {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller
                    .calculator_edit(usize::try_from(slot).unwrap_or_default(), text.as_str());
            });
        }
    });
    app.on_calculator_apply_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch_gallery(
                &controller,
                &canvas,
                &app_weak,
                AppController::calculator_apply,
            );
        }
    });
    // The projects overlay: the tab strip's own toggle, the gallery's
    // scroll -- `FFScrollbar`'s twin wiring above -- and its cards' own
    // click-through.
    app.on_projects_overlay_toggled({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.toggle_projects_overlay();
            });
        }
    });
    // The rail's own actions: New/Open reuse the picker any other open path
    // uses; Close closes whichever tab is active, the same as `Ctrl+W` would.
    app.on_projects_new_project_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        let load_timer = load_timer.clone();
        move || {
            record_gallery_input();
            open_from_picker(
                &controller,
                &canvas,
                &app_weak,
                &load_timer,
                DialogRequest::Entry,
            )
        }
    });
    app.on_projects_open_project_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        let load_timer = load_timer.clone();
        move || {
            record_gallery_input();
            open_from_picker(
                &controller,
                &canvas,
                &app_weak,
                &load_timer,
                DialogRequest::Project,
            )
        }
    });
    app.on_projects_save_project_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        let toast_timer = toast_timer.clone();
        move || {
            record_gallery_input();
            save_active_project(&controller, &canvas, &app_weak, &toast_timer)
        }
    });
    app.on_projects_close_project_requested({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move || {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                if let Some(i) = controller.active_project() {
                    controller.request_close(i);
                }
            });
        }
    });
    app.on_projects_card_clicked({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |i| {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.select_gallery_card(i as usize);
            })
        }
    });
    app.on_projects_recent_clicked({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        let load_timer = load_timer.clone();
        move |i| {
            record_gallery_input();
            open_recent(&controller, &canvas, &app_weak, &load_timer, i as usize);
        }
    });
    app.on_projects_card_close_clicked({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_weak = app.as_weak();
        move |i| {
            dispatch_gallery(&controller, &canvas, &app_weak, |controller| {
                controller.request_close(i as usize);
            })
        }
    });
    // `Run again` re-runs that one card's own kept request off the worker
    // thread the same way `fuse-requested`/`retry-requested` do; `Locate
    // frames…` needs the folder picker, which only this event-loop-thread
    // callback can call.
    app.on_projects_card_action_clicked({
        let controller = controller.clone();
        let canvas = canvas.clone();
        let job_timer = job_timer.clone();
        let toast_timer = toast_timer.clone();
        let app_weak = app.as_weak();
        move |i| {
            let i = i as usize;
            let kind = controller.lock().unwrap().gallery_failure_kind(i);
            match kind {
                Some("sources-missing") => {
                    record_gallery_input();
                    let tab_id = controller.lock().unwrap().tab_id_at(i);
                    if let Some(tab_id) = tab_id {
                        locate_from_picker(&controller, move |c, folder| {
                            c.locate_frames(LocateTarget::Tab(tab_id), folder);
                        });
                    }
                }
                Some("failed") | Some("cancelled") => {
                    record_surface_input(InputSurface::Other);
                    let started = controller.lock().unwrap().run_gallery_action(i);
                    if started {
                        start_job_timer(
                            app_weak.clone(),
                            controller.clone(),
                            canvas.clone(),
                            job_timer.clone(),
                            toast_timer.clone(),
                        );
                    }
                }
                _ => record_direct_input(),
            }
        }
    });
    app.on_gallery_scrolled({
        let controller = controller.clone();
        move |delta| {
            record_gallery_input();
            controller.lock().unwrap().scroll_gallery(delta)
        }
    });
    app.on_gallery_scrollbar_pointer({
        let controller = controller.clone();
        move |kind, y| {
            record_gallery_input();
            let kind = match kind {
                0 => PointerKind::Down,
                2 => PointerKind::Move,
                _ => PointerKind::Up,
            };
            controller
                .lock()
                .unwrap()
                .gallery_scrollbar_pointer(kind, y);
        }
    });
    app.on_gallery_scrollbar_dragged({
        let controller = controller.clone();
        move |y| {
            record_gallery_input();
            controller.lock().unwrap().gallery_scrollbar_dragged(y)
        }
    });
    app.on_gallery_viewport_height_changed({
        let controller = controller.clone();
        move |height| {
            record_layout_callback();
            controller
                .lock()
                .unwrap()
                .set_gallery_viewport_height(height)
        }
    });
    app.on_gallery_width_changed({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        move |width| {
            record_layout_callback();
            controller.lock().unwrap().set_gallery_width(width);
            if let Some(app) = app_weak.upgrade() {
                push_projects_overlay(&app, &controller.lock().unwrap());
            }
        }
    });
    // A `changed` handler never fires for the initial value -- the
    // gallery's first measurement is read here once, the same reason
    // `tab_region_width` is (above).
    controller
        .lock()
        .unwrap()
        .set_gallery_width(app.get_gallery_width());

    app.on_images_frame_drag_pointer({
        let controller = controller.clone();
        let app_weak = app.as_weak();
        let preview_timer = preview_timer.clone();
        move |i, kind, y| {
            record_images_input();
            let kind = match kind {
                0 => PointerKind::Down,
                2 => PointerKind::Move,
                _ => PointerKind::Up,
            };
            let captured = {
                let mut controller = controller.lock().unwrap();
                if let Some(frame) = controller.image_row_frame(i as usize) {
                    controller.frame_drag_pointer(frame, kind, y);
                }
                controller.drag_capture_active()
            };
            if !captured {
                preview_timer.stop();
            } else if !preview_timer.running() {
                start_drag_autoscroll(&preview_timer, &app_weak, &controller);
            }
            if let Some(app) = app_weak.upgrade() {
                push_images_panel(&app, &controller.lock().unwrap());
            }
        }
    });

    // Whatever a worker parked before the sink existed has no wake coming.
    {
        let mut controller = controller.lock().unwrap();
        controller.settle_edit_session();
        controller.settle_origin_readers();
        controller.settle_checkpoint_render();
        controller.settle_thumbnails();
        controller.settle_export();
    }
    settle_source_previews(app, &controller);

    Installed {
        controller,
        job_timer,
        toast_timer,
        preview_timer,
    }
}

/// Starts `timer` on the frame-drag autoscroll cadence. It stops itself once
/// no drag is captured.
fn start_drag_autoscroll(
    timer: &Rc<slint::Timer>,
    app_weak: &slint::Weak<AppWindow>,
    controller: &Arc<Mutex<AppController>>,
) {
    let (timer_weak, app_weak, controller) =
        (Rc::downgrade(timer), app_weak.clone(), controller.clone());
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(30),
        move || {
            let (scrolled, captured) = {
                let _lock = measurement_scope("gui_timer_lock");
                let mut controller = controller.lock().unwrap();
                (
                    controller.advance_frame_drag_autoscroll(),
                    controller.drag_capture_active(),
                )
            };
            if scrolled && let Some(app) = app_weak.upgrade() {
                push_images_panel(&app, &controller.lock().unwrap());
            }
            if !captured && let Some(timer) = timer_weak.upgrade() {
                timer.stop();
            }
        },
    );
}

/// Applies the source-preview outcomes the worker parked, refreshes the
/// loading indicator, and pushes the images panel when a row changed.
pub fn settle_source_previews(app: &AppWindow, controller: &Arc<Mutex<AppController>>) {
    let changed = {
        let mut controller = controller.lock().unwrap();
        let changed = controller.poll_source_previews();
        if changed {
            let _ = controller.source_preview_snapshot();
        }
        push_busy(app, &controller);
        changed
    };
    if changed {
        push_images_panel(app, &controller.lock().unwrap());
    }
}

/// Pushes Resume's list of unfinished runs.
fn push_resume_list(app: &AppWindow, controller: &AppController) {
    let rows = controller.resume_list();
    let column = |pick: fn(&(String, String, String)) -> &String| {
        let cells: Vec<slint::SharedString> = rows.iter().map(|row| pick(row).into()).collect();
        slint::ModelRc::new(slint::VecModel::from(cells))
    };
    app.set_resume_list_titles(column(|row| &row.0));
    app.set_resume_list_keys(column(|row| &row.1));
    app.set_resume_list_notes(column(|row| &row.2));
    app.set_resume_list_selected(controller.resume_list_selected().into());
    app.set_resume_list_open(controller.resume_list_open());
}

/// Pushes the refusal, fingerprint-mismatch and missing-sources dialogs'
/// own state -- every place any of the three can newly show or close.
fn push_project_dialogs(app: &AppWindow, controller: &AppController) {
    match controller.mismatch_copy() {
        Some((_, body, file_name)) => {
            app.set_mismatch_context(file_name.into());
            app.set_mismatch_body(body.into());
            app.set_mismatch_open(true);
        }
        None => app.set_mismatch_open(false),
    }
    match controller.sources_notice() {
        Some((_, body, file_name)) => {
            app.set_sources_missing_context(file_name.into());
            app.set_sources_missing_body(body.into());
            app.set_sources_missing_open(true);
        }
        None => app.set_sources_missing_open(false),
    }
    app.set_refusal_title(controller.refusal_title().unwrap_or_default().into());
    app.set_refusal_body(controller.last_refusal().unwrap_or_default().into());
    let (dismiss, confirm) = match controller.refusal_action() {
        Some(RefusalAction::PickFolder) => ("Cancel", "Choose another folder…"),
        Some(RefusalAction::LocateTab(_)) => ("Cancel", "Find frames…"),
        Some(RefusalAction::Close) | None => ("Close", ""),
    };
    app.set_refusal_dismiss_label(dismiss.into());
    app.set_refusal_confirm_label(confirm.into());
}

/// Pushes the export modal's own state -- every place it can newly open,
/// change stage or close. `pub` so a test can call it directly, the same
/// reason [`push_projects`] is.
pub fn push_export_dialog(app: &AppWindow, controller: &AppController) {
    app.set_export_open(controller.export_open());
    app.set_export_context(controller.export_copy().unwrap_or_default().into());
    app.set_export_stage(controller.export_stage().into());
    app.set_export_can_locate(controller.export_can_locate());
    let lines: Vec<slint::SharedString> = controller
        .export_refusal_lines()
        .iter()
        .map(|line| line.as_str().into())
        .collect();
    app.set_export_refusal_lines(slint::ModelRc::new(slint::VecModel::from(lines)));
    if let Some(view) = controller.export_view() {
        push_export_view(app, &view);
    }
}

/// Applies one edit to the open export modal, then pushes it.
fn export_edit(
    app_weak: &slint::Weak<AppWindow>,
    controller: &Arc<Mutex<AppController>>,
    edit: impl FnOnce(&mut AppController),
) {
    edit(&mut controller.lock().unwrap());
    if let Some(app) = app_weak.upgrade() {
        push_export_dialog(&app, &controller.lock().unwrap());
    }
}

/// Pushes the export modal's format control, settings group and `Metadata`
/// switch. `pub` so the startup preview shares it.
pub fn push_export_view(app: &AppWindow, view: &crate::export_settings::ExportView) {
    let _scope = measurement_scope("gui_export_view");
    app.set_export_format_segments(retained_strings(
        Some(app.get_export_format_segments()),
        &view.segments,
    ));
    app.set_export_format_selected(view.selected.as_str().into());
    app.set_export_settings_heading(view.heading.as_str().into());
    app.set_export_settings_note(view.note.as_str().into());
    let existing = app.get_export_rows();
    let rows: Vec<ExportRowView> = view
        .rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let live = existing.row_data(i);
            ExportRowView {
                id: row.id.as_str().into(),
                label: row.label.as_str().into(),
                value_text: row.value_text.as_str().into(),
                fraction: row.fraction,
                choices: retained_strings(live.as_ref().map(|r| r.choices.clone()), &row.choices),
                choice_ids: retained_strings(live.map(|r| r.choice_ids), &row.choice_ids),
                selected: row.selected.as_str().into(),
                open: row.menu_open,
            }
        })
        .collect();
    let updates = sync_rows(existing, rows, |model| app.set_export_rows(model));
    record_timing(TimingCounter::RowUpdates, updates as u64);
    app.set_export_open_menu(
        view.rows
            .iter()
            .find(|row| row.menu_open)
            .map_or("", |row| row.id.as_str())
            .into(),
    );
    app.set_export_slider_group(view.slider_group);
    app.set_export_metadata_on(view.metadata);
}

/// Performs one [`ShellEvent`] against the window.
fn perform(app: &AppWindow, controller: &Arc<Mutex<AppController>>, event: ShellEvent) {
    let _publication = model_publication_scope(&event);
    match event {
        // `minimized`/`maximized` are native-window state, reached through
        // the runtime `Window` API rather than as generated root-property
        // accessors (`i-slint-core` 1.19.1's `Window` runtime API).
        ShellEvent::WindowMinimizeRequested => app.window().set_minimized(true),
        ShellEvent::WindowMaximizeToggled(maximized) => {
            app.window().set_maximized(maximized);
            // `AppWindow::window-maximized` is a plain `in` property, not the
            // builtin (shadowable) `Window.maximized`: native window state
            // needs `app.window()` while chrome state the shell *draws
            // from* needs a custom property. This is
            // what the maximize glyph binding (`crates/ui/ui/shell/tab_strip.slint`)
            // reads to swap `square.svg` for `copy.svg`.
            app.set_window_maximized(maximized);
        }
        ShellEvent::WindowCloseRequested => {
            let _ = app.window().hide();
        }
        ShellEvent::WindowChrome {
            target: WindowTarget::Comparison,
            intent,
        } => perform_comparison_chrome(intent),
        ShellEvent::WindowChrome {
            target: WindowTarget::Main,
            ..
        } => unreachable!("main chrome uses its stateful shell events"),
        ShellEvent::ModeChanged(shell_mode) => {
            let mode = match shell_mode {
                ShellMode::Stacking => "stacking",
                ShellMode::Editor => "editor",
            };
            app.set_mode(mode.into());
            if shell_mode == ShellMode::Editor {
                push_editor_toolbar(app, &controller.lock().unwrap());
            }
            // The legend replaces the ordinary `Images` list only in editor
            // mode -- the list's own shape follows the mode switch.
            let controller = controller.lock().unwrap();
            push_images_panel(app, &controller);
            push_analytics_selection(app, &controller);
        }
        ShellEvent::DockTabSelected(tab) => {
            let tab = match tab {
                DockTab::Images => "images",
                DockTab::Settings => "settings",
            };
            app.set_dock_tab(tab.into());
        }
        // Every place the export modal opens, changes stage or closes.
        ShellEvent::CheckpointExportRequested => {
            push_export_dialog(app, &controller.lock().unwrap());
        }
        ShellEvent::DetachedWindowCloseRequested => hide_comparison(),
        ShellEvent::PaneUndockRequested(_) | ShellEvent::PaneDocked(_) => {}
        // A no-op here: the viewport mutation already happened synchronously
        // inside `AppController::emit_action` before this event was raised,
        // and the repaint it needs runs on the callback path (`repaint`,
        // above), not through the sink -- `perform` runs off a
        // `Send + Sync` closure that can hold neither an `Rc` nor the GPU
        // state `CanvasRenderer` needs.
        ShellEvent::Input(_) => {}
        // A write's outcome updates the controller's own state first -- the
        // thread that produced it holds no lock on `self` -- then rebuilds
        // the view the same way every other diagnostics mutation does.
        ShellEvent::DiagnosticsWriteFinished(status) => {
            controller.lock().unwrap().finish_bundle_write(status);
            push_diagnostics_view(app, controller);
        }
        // A scan's outcome updates the controller's stored manifest first,
        // the same way a write's outcome does above, then rebuilds the view
        // -- the one place `diagnostics_view` stops reporting `loading`.
        ShellEvent::DiagnosticsScanFinished { generation, scan } => {
            controller
                .lock()
                .unwrap()
                .finish_manifest_scan(generation, scan);
            push_diagnostics_view(app, controller);
        }
        ShellEvent::DiagnosticsDestinationChecked { generation, exists } => {
            controller
                .lock()
                .unwrap()
                .finish_destination_check(generation, exists);
            push_diagnostics_destination(app, controller);
        }
        ShellEvent::UpdateChecked(outcome) => {
            controller.lock().unwrap().finish_update_check(outcome);
            refresh_toast(app, controller);
        }
        ShellEvent::UpdateCheckedNow(outcome) => {
            controller.lock().unwrap().finish_check_now(outcome);
            push_update_controls_view(app, controller);
        }
        // The three entry-path events. `EntryRefused`'s
        // message is already rendered by `AppController::refuse`, never
        // formatted here.
        ShellEvent::ProjectsChanged => {
            push_projects(app, controller);
            push_project_dialogs(app, &controller.lock().unwrap());
            push_analytics(app, &controller.lock().unwrap());
            refresh_toast(app, controller);
        }
        ShellEvent::TabScrollChanged => push_tab_scroll(app, &controller.lock().unwrap()),
        ShellEvent::QuestionRaised(question) => push_question(app, &question),
        ShellEvent::MismatchRaised => push_project_dialogs(app, &controller.lock().unwrap()),
        ShellEvent::EntryRefused(_) => {
            app.set_refusal_open(true);
            push_project_dialogs(app, &controller.lock().unwrap());
        }
        ShellEvent::SettingsChanged => push_settings_panel(app, &controller.lock().unwrap()),
        ShellEvent::SettingsScrolled => {
            push_settings_scroll(app, &controller.lock().unwrap().scrolled_settings_panel());
        }
        ShellEvent::JobChanged => {
            let controller = controller.lock().unwrap();
            push_job(app, &controller.job_view());
            push_resume_list(app, &controller);
            // A tab's own run mark changes at the same moments: it starts,
            // queues, is promoted, or settles.
            push_tab_rows(app, &controller);
            // A run starting or ending is also the moment the images/settings
            // panels' own whole-panel disable must flip -- neither panel
            // otherwise re-reads `job_running()` on its own.
            push_settings_panel(app, &controller);
            push_images_panel(app, &controller);
            push_projects_overlay(app, &controller);
            push_divergence(app, &controller);
        }
        ShellEvent::ImagesChanged => {
            let controller = controller.lock().unwrap();
            push_images_panel(app, &controller);
            push_analytics_selection(app, &controller);
        }
        ShellEvent::ImagesScrolled => {
            let controller = controller.lock().unwrap();
            push_images_panel(app, &controller);
        }
        ShellEvent::CheckpointsChanged => {
            let mut controller = controller.lock().unwrap();
            push_checkpoint_panel(app, &mut controller);
            app.set_projects_save_enabled(controller.save_enabled());
            push_images_panel(app, &controller);
            push_analytics_selection(app, &controller);
        }
        ShellEvent::EditorChanged => {
            let controller = controller.lock().unwrap();
            push_editor_toolbar(app, &controller);
            app.set_projects_save_enabled(controller.save_enabled());
        }
        ShellEvent::OverlayChanged | ShellEvent::AnalyticsChanged => push_overlays(app, controller),
        ShellEvent::CalculatorChanged => {
            refresh_toast(app, controller);
            let controller = controller.lock().unwrap();
            push_calculator(app, &controller);
            push_analytics(app, &controller);
        }
        // Wait before shot shows in the open calculator too.
        ShellEvent::LiveStackChanged => push_calculator(app, &controller.lock().unwrap()),
        ShellEvent::GalleryScrolled => {
            app.set_gallery_scroll_y(controller.lock().unwrap().gallery_scroll_y());
        }
        // A background load's own three events (`AppController::open_paths`).
        // The indicator's threshold and fade are the Slint region's own
        // state, driven by `load-active` alone -- it shows no other part of
        // a load's progress, so a tick has nothing to push.
        ShellEvent::LoadStarted => push_busy(app, &controller.lock().unwrap()),
        ShellEvent::LoadProgress { .. } => {}
        ShellEvent::LoadReady => {
            let outcome = controller.lock().unwrap().settle_open();
            // Pushed synchronously, in the same step `load-active` clears --
            // `settle_open`'s own sink push (`ProjectsChanged` and friends)
            // only lands a turn later, which would render an empty-state
            // frame in between.
            match outcome {
                Some(OpenOutcome::Opened(_)) => push_projects(app, controller),
                Some(OpenOutcome::Question(question, _)) => {
                    push_question(app, &question);
                    push_brush_cursor(app, &controller.lock().unwrap());
                }
                // A fingerprint mismatch opens no tab: `pending_mismatch`
                // carries what the mismatch dialog needs.
                Some(OpenOutcome::Mismatch(_)) => {
                    let controller = controller.lock().unwrap();
                    push_project_dialogs(app, &controller);
                    push_brush_cursor(app, &controller);
                }
                Some(OpenOutcome::Refused(_)) => {
                    app.set_refusal_open(true);
                    let controller = controller.lock().unwrap();
                    push_project_dialogs(app, &controller);
                    push_brush_cursor(app, &controller);
                }
                None => {}
            }
            push_busy(app, &controller.lock().unwrap());
        }
        // A save worker's result is ready; the handler installed with the
        // window settles it, since only it reaches the canvas and the toast.
        ShellEvent::SaveReady => {
            if let Some(handler) = SAVE_HANDLER.with(|slot| slot.borrow().clone()) {
                handler();
            }
        }
        // A region-render worker parked its regions; the handler installed with
        // the window settles them and repaints.
        ShellEvent::RegionRenderReady => {
            if let Some(handler) = REGION_RENDER_HANDLER.with(|slot| slot.borrow().clone()) {
                handler();
            }
        }
        // A checkpoint-render, edit-session or origin-readers worker parked its
        // result; the handler installed with the window settles it and
        // repaints.
        ShellEvent::EditSessionReady
        | ShellEvent::OriginReadersReady
        | ShellEvent::CheckpointRenderReady => {
            if let Some(handler) = COMPLETION_HANDLER.with(|slot| slot.borrow().clone()) {
                handler(event);
            }
        }
        // The settle emits `OverlayChanged` itself, which pushes the cards.
        ShellEvent::ThumbnailsReady => {
            let _settle = measurement_scope("gui_thumbnail_settle");
            controller.lock().unwrap().settle_thumbnails();
        }
        ShellEvent::ExportReady => {
            let _settle = measurement_scope("gui_export_settle");
            controller.lock().unwrap().settle_export();
            push_export_dialog(app, &controller.lock().unwrap());
        }
        ShellEvent::SourcePreviewsReady => settle_source_previews(app, controller),
        ShellEvent::AnalyticsReady => {
            let mut controller = controller.lock().unwrap();
            controller.settle_analytics();
            push_analytics(app, &controller);
        }
        // An import scan (`AppController::add_frames`) is ready to settle.
        // Never touches the canvas: an add either stages a question or
        // appends frames, neither of which the sink's own `Send + Sync`
        // path can repaint through anyway.
        ShellEvent::ImportReady => {
            let mut controller = controller.lock().unwrap();
            controller.settle_import();
            push_images_panel(app, &controller);
        }
        // A `Find frames…` verification (`AppController::locate_frames`)
        // is ready to settle -- relocates the target's frames, or raises
        // the refusal dialog through `settle_locate`'s own
        // `refuse_message`, which raises its own `EntryRefused` event.
        ShellEvent::LocateReady => {
            let mut controller = controller.lock().unwrap();
            controller.settle_locate();
            push_projects_overlay(app, &controller);
            push_project_dialogs(app, &controller);
            // A refused export waiting on this same verification may
            // have just been retried (`AppController::retry_export`).
            push_export_dialog(app, &controller);
        }
    }
}

#[cfg(test)]
mod tests {
    use slint::ComponentHandle as _;
    use std::cell::RefCell;
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    use crate::diagnostics::{enable_trace_accounting, timing_snapshot};

    use super::{
        AppController, DockTab, PaneSource, ProjectTabView, ShellEvent, ShellMode, WindowTarget,
        finish_input_trace, model_publication_scope, record_frame_rendered, record_gallery_input,
        record_images_input, record_settings_input, record_surface_input,
    };
    use crate::diagnostics::{
        InputSurface, finish_input_batches, record_coalesced_input, record_destroyed_window,
        record_input, take_published_input,
    };

    #[test]
    fn window_stop_key_reads_the_key_text_slint_gives() {
        use super::winit::keyboard::{Key, NamedKey};
        let character = |c: &str| Key::Character(c.into());
        for (key, text, expected) in [
            (Key::Named(NamedKey::F8), None, "\u{f70b}"),
            (Key::Named(NamedKey::Escape), Some("\u{1b}"), "\u{1b}"),
            (Key::Named(NamedKey::ArrowLeft), None, "\u{f702}"),
            (Key::Named(NamedKey::ArrowRight), None, "\u{f703}"),
            (character("p"), Some("p"), "p"),
            (character("P"), Some("P"), "P"),
            (character("\u{e9}"), None, "\u{e9}"),
            (Key::Named(NamedKey::Space), Some(" "), " "),
            (Key::Named(NamedKey::F5), None, ""),
            (Key::Named(NamedKey::Tab), Some("\t"), "\t"),
        ] {
            assert_eq!(super::slint_key_text(&key, text), expected, "{key:?}");
        }
    }

    #[test]
    fn source_preview_cache_releases_expired_images_on_an_empty_publication() {
        use std::sync::Arc;

        let pixels = Arc::new(crate::source_previews::PreviewPixels {
            width: 1,
            height: 1,
            rgba: vec![0, 0, 0, 255],
        });
        let first = super::source_preview_image(Some(&pixels));
        let second = super::source_preview_image(Some(&pixels));
        assert_eq!(
            first, second,
            "unchanged pixels reuse one Slint image handle"
        );
        assert_eq!(
            super::SOURCE_PREVIEW_IMAGES.with(|cache| cache.borrow().len()),
            1
        );
        drop(pixels);

        let _ = super::source_preview_image(None);

        assert!(super::SOURCE_PREVIEW_IMAGES.with(|cache| cache.borrow().is_empty()));
    }

    /// Syncs `(key, value)` rows into a model of the values; returns the update count.
    fn keyed_sync(model: &mut slint::ModelRc<u32>, rows: &[(u32, u32)]) -> usize {
        super::sync_keyed_rows(model.clone(), rows.to_vec(), |fresh| *model = fresh)
    }

    fn values(model: &slint::ModelRc<u32>) -> Vec<u32> {
        use slint::Model as _;
        model.iter().collect()
    }

    #[test]
    fn keyed_rows_update_only_the_rows_that_left_or_changed() {
        let rows: Vec<(u32, u32)> = (0..6).map(|key| (key, key * 10)).collect();
        let mut model = slint::ModelRc::default();
        assert_eq!(keyed_sync(&mut model, &rows), 6, "the first fill");
        let installed = model.clone();
        assert_eq!(keyed_sync(&mut model, &rows), 0, "an unchanged list");

        let mut fewer = rows.clone();
        fewer.remove(2);
        assert_eq!(keyed_sync(&mut model, &fewer), 1, "a middle row left");
        assert!(model == installed, "a row leaving keeps the model");
        assert_eq!(values(&model), [0, 10, 30, 40, 50]);

        fewer[3].1 = 99;
        assert_eq!(keyed_sync(&mut model, &fewer), 1, "one row changed");
        assert!(model == installed, "a changed row keeps the model");
        assert_eq!(values(&model), [0, 10, 30, 99, 50]);
    }

    #[test]
    fn keyed_rows_follow_any_new_list() {
        let list =
            |keys: &[u32]| -> Vec<(u32, u32)> { keys.iter().map(|&key| (key, key * 10)).collect() };
        let mut model = slint::ModelRc::default();
        keyed_sync(&mut model, &list(&[0, 1, 2, 3, 4, 5]));
        let installed = model.clone();

        let steps: [(&[u32], Option<usize>); 4] = [
            (&[1, 2, 9, 3, 4], Some(3)),
            (&[4, 3, 9, 2, 1], None),
            (&[7, 8], None),
            (&[], None),
        ];
        for (keys, updates) in steps {
            let rows = list(keys);
            let count = keyed_sync(&mut model, &rows);
            if let Some(updates) = updates {
                assert_eq!(
                    count, updates,
                    "{keys:?}: a removal, an insertion, a removal"
                );
            }
            assert_eq!(
                values(&model),
                keys.iter().map(|k| k * 10).collect::<Vec<_>>()
            );
            assert_eq!(keyed_sync(&mut model, &rows), 0, "{keys:?} again");
            assert!(model == installed, "{keys:?}: the model is kept");
        }
    }

    #[test]
    fn image_is_set_only_when_it_changes() {
        let sets = |current: &slint::Image, new: &slint::Image| {
            let mut called = false;
            let reported = super::set_image_if_changed(current, new.clone(), |_| called = true);
            assert_eq!(reported, called, "the result says whether `set` ran");
            called
        };
        let preview = |rgba: u8| {
            Arc::new(crate::source_previews::PreviewPixels {
                width: 1,
                height: 1,
                rgba: vec![rgba, 0, 0, 255],
            })
        };
        let (first, second) = (preview(1), preview(2));
        let (cached, other) = (
            super::source_preview_image(Some(&first)),
            super::source_preview_image(Some(&second)),
        );
        let empty = slint::Image::default();

        assert!(!sets(&empty, &slint::Image::default()), "two empty images");
        assert!(
            !sets(&cached, &super::source_preview_image(Some(&first))),
            "the same cached embedded image"
        );
        assert!(sets(&cached, &other), "another embedded image");
        assert!(sets(&empty, &cached), "empty to an image");
        assert!(sets(&cached, &empty), "an image to empty");

        let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
            return;
        };
        let image = |width, height| {
            let texture =
                focusforge_gpu::display::DisplayTexture::new(shared.device(), width, height);
            slint::Image::try_from(texture.texture().clone()).expect("the texture imports")
        };
        let wide = image(3, 5);
        assert!(!sets(&wide, &wide.clone()), "two clones of one texture");
        assert!(
            sets(&wide, &image(3, 5)),
            "another texture of the same size"
        );
        assert!(sets(&wide, &image(4, 4)), "a texture of another size");
        assert!(sets(&empty, &wide), "empty to a texture");
        assert!(sets(&wide, &empty), "a texture to empty");
    }

    #[test]
    fn window_pointer_events_are_stamped_and_coalesced() {
        use super::stamp_pointer;
        use std::time::{Duration, Instant};

        const CHILD: &str = "FOCUSFORGE_GUI_POINTER_STAMP_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(
                std::env::current_exe().expect("the test binary has a path"),
            )
            .args([
                "--exact",
                "bridge::tests::window_pointer_events_are_stamped_and_coalesced",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .status()
            .expect("the isolated accounting test starts");
            assert!(
                status.success(),
                "the isolated accounting test passes: {status}"
            );
            return;
        }

        let base = Instant::now();
        let at = |ms: u64| base + Duration::from_millis(ms);
        let mut last = None;
        stamp_pointer(&mut last, at(0), false);
        assert!(
            timing_snapshot().is_none(),
            "a pointer stamp records nothing while accounting is off"
        );

        enable_trace_accounting();
        let admitted = || timing_snapshot().expect("accounting is on").gui_admitted;
        let mut last = None;
        let start = admitted();
        for step in 0..30 {
            stamp_pointer(&mut last, at(10 * step), true);
        }
        assert_eq!(
            admitted() - start,
            3,
            "30 moves over 290 ms, one per 100 ms"
        );

        let start = admitted();
        stamp_pointer(&mut last, at(299), true);
        assert_eq!(admitted() - start, 0, "99 ms after the last stamp");
        stamp_pointer(&mut last, at(300), true);
        assert_eq!(admitted() - start, 1, "100 ms after the last stamp");
        stamp_pointer(&mut last, at(301), false);
        assert_eq!(
            admitted() - start,
            2,
            "an uncoalesced event right after a stamp"
        );
    }

    #[test]
    fn controller_events_publish_matching_batches_and_finish_flushes_pending_input() {
        const CHILD: &str = "FOCUSFORGE_GUI_INPUT_TRACE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(
                std::env::current_exe().expect("the test binary has a path"),
            )
            .args([
                "--exact",
                "bridge::tests::controller_events_publish_matching_batches_and_finish_flushes_pending_input",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .status()
            .expect("the isolated accounting test starts");
            assert!(
                status.success(),
                "the isolated accounting test passes: {status}"
            );
            return;
        }

        assert!(timing_snapshot().is_none());
        record_frame_rendered();
        assert!(
            timing_snapshot().is_none(),
            "a frame stamp records nothing while accounting is off"
        );
        assert_eq!(record_input(InputSurface::Settings), 0);
        record_coalesced_input(InputSurface::Settings);
        record_images_input();
        record_settings_input();
        record_images_input();
        record_gallery_input();
        assert_eq!(take_published_input(InputSurface::Settings), None);
        assert_eq!(record_destroyed_window(), [None, None, None, None, None]);
        assert_eq!(finish_input_batches(), [None, None, None, None, None]);

        enable_trace_accounting();
        let _ = finish_input_batches();
        let before = timing_snapshot().expect("trace accounting is enabled");

        record_frame_rendered();
        let stamped = timing_snapshot().expect("accounting stays on");
        assert_eq!(
            stamped.gui_admitted,
            before.gui_admitted + 1,
            "one frame stamp admits exactly one span"
        );
        assert_eq!(stamped.admitted, before.admitted);
        assert_ne!(record_input(InputSurface::Canvas), 0);
        record_coalesced_input(InputSurface::Canvas);
        record_coalesced_input(InputSurface::Canvas);
        let burst = take_published_input(InputSurface::Canvas).expect("the first canvas drain");
        assert_eq!((burst.count, burst.coalesced), (1, 2));
        assert_ne!(record_input(InputSurface::Canvas), 0);
        record_coalesced_input(InputSurface::Canvas);
        let pending = finish_input_batches()[0].expect("the terminal canvas drain");
        assert_eq!((pending.count, pending.coalesced), (1, 1));

        let events = Arc::new(Mutex::new(Vec::new()));
        record_images_input();
        assert!(
            model_publication_scope(&ShellEvent::ImagesChanged).is_some(),
            "an Images callback must drain when its Images update is published"
        );
        let mut controller = AppController::new();
        controller.set_sink(Arc::new({
            let events = events.clone();
            move |event| {
                assert!(model_publication_scope(&event).is_some());
                events.lock().unwrap().push(event);
            }
        }));
        record_surface_input(InputSurface::Other);
        controller.select_dock_tab(DockTab::Images);
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &[ShellEvent::DockTabSelected(DockTab::Images)]
        );
        assert_eq!(finish_input_batches(), [None, None, None, None, None]);

        record_settings_input();
        record_images_input();
        record_gallery_input();
        assert!(model_publication_scope(&ShellEvent::SettingsChanged).is_some());
        assert_eq!(
            finish_input_batches(),
            [
                None,
                None,
                Some(crate::diagnostics::InputBatch {
                    first: 6,
                    last: 6,
                    count: 1,
                    coalesced: 0,
                    incomplete: false,
                    publication: 0,
                }),
                Some(crate::diagnostics::InputBatch {
                    first: 7,
                    last: 7,
                    count: 1,
                    coalesced: 0,
                    incomplete: false,
                    publication: 0,
                }),
                None,
            ]
        );

        record_gallery_input();
        finish_input_trace();
        assert_eq!(finish_input_batches(), [None, None, None, None, None]);
        let after = timing_snapshot().expect("trace accounting remains enabled");
        assert_eq!(after.gui_admitted, before.gui_admitted + 11);
        assert_eq!(after.admitted, before.admitted);
    }

    /// Drives the real generated Images callbacks through an installed,
    /// headless window, so a misrouted callback (e.g. to `Other`) fails it.
    #[test]
    fn images_callbacks_invoked_through_the_real_window_record_the_images_surface() {
        const CHILD: &str = "FOCUSFORGE_GUI_IMAGES_CALLBACK_TRACE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(
                std::env::current_exe().expect("the test binary has a path"),
            )
            .args([
                "--exact",
                "bridge::tests::images_callbacks_invoked_through_the_real_window_record_the_images_surface",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .status()
            .expect("the isolated callback-routing test starts");
            assert!(
                status.success(),
                "the isolated callback-routing test passes: {status}"
            );
            return;
        }

        i_slint_backend_testing::init_no_event_loop();
        enable_trace_accounting();

        let app = super::AppWindow::new().unwrap();
        let mut opened = AppController::new();
        let frames = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/mantis-512/frames");
        if let Some(load) = opened.open_paths(&[frames]) {
            load.join().expect("the load worker did not panic");
        }
        opened.settle_open().expect("the fixture load settles");
        opened.set_images_viewport_height(crate::images::ROW_HEIGHT);
        let controller = Arc::new(Mutex::new(opened));
        let canvas = std::rc::Rc::new(std::cell::RefCell::new(super::Canvas::default()));
        let _installed = super::install(
            &app,
            controller.clone(),
            canvas,
            std::rc::Rc::new(std::cell::RefCell::new(None)),
        );

        app.invoke_images_frame_excluded_toggled(0);
        app.invoke_frame_warning_cancelled();

        let batches = finish_input_batches();
        let images = batches[2].expect("both real callbacks must record under the Images surface");
        assert_eq!(images.count, 2);
        assert!(
            batches[0].is_none()
                && batches[1].is_none()
                && batches[3].is_none()
                && batches[4].is_none(),
            "neither callback may be recorded under any other surface: {batches:?}"
        );

        // A list scroll that moved is one Images input, published at once;
        // the offset the controller already holds is no input at all.
        app.invoke_images_viewport_scrolled(crate::images::ROW_HEIGHT);
        app.invoke_images_viewport_scrolled(crate::images::ROW_HEIGHT);
        app.invoke_images_frame_excluded_toggled(0);
        let batches = finish_input_batches();
        let toggle = batches[2].expect("the toggle records under the Images surface");
        assert_eq!(
            (toggle.count, toggle.first),
            (1, images.last + 2),
            "exactly one input between the two toggles: {batches:?}"
        );
        assert!(
            batches[0].is_none()
                && batches[1].is_none()
                && batches[3].is_none()
                && batches[4].is_none(),
            "the scroll records under no other surface: {batches:?}"
        );
    }

    /// Drives the three real checkpoint-list scroll callbacks through an
    /// installed, headless window: each is one `Other` input, and the list
    /// has nothing to scroll, so none is drained by a publication.
    #[test]
    fn checkpoint_scroll_callbacks_invoked_through_the_real_window_record_an_input() {
        const CHILD: &str = "FOCUSFORGE_GUI_CHECKPOINT_SCROLL_TRACE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(
                std::env::current_exe().expect("the test binary has a path"),
            )
            .args([
                "--exact",
                "bridge::tests::checkpoint_scroll_callbacks_invoked_through_the_real_window_record_an_input",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .status()
            .expect("the isolated callback-routing test starts");
            assert!(
                status.success(),
                "the isolated callback-routing test passes: {status}"
            );
            return;
        }

        i_slint_backend_testing::init_no_event_loop();
        enable_trace_accounting();

        let app = super::AppWindow::new().unwrap();
        let mut opened = AppController::new();
        let frames = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/mantis-512/frames");
        if let Some(load) = opened.open_paths(&[frames]) {
            load.join().expect("the load worker did not panic");
        }
        opened.settle_open().expect("the fixture load settles");
        let controller = Arc::new(Mutex::new(opened));
        let canvas = std::rc::Rc::new(std::cell::RefCell::new(super::Canvas::default()));
        let _installed = super::install(
            &app,
            controller.clone(),
            canvas,
            std::rc::Rc::new(std::cell::RefCell::new(None)),
        );
        let _ = finish_input_batches();

        app.invoke_checkpoint_scrolled(40.0);
        app.invoke_checkpoint_scrollbar_pointer(0, 5.0);
        app.invoke_checkpoint_scrollbar_dragged(9.0);

        let batches = finish_input_batches();
        let other = batches[4].expect("every checkpoint scroll callback records an Other input");
        assert_eq!(other.count, 3);
        assert!(
            batches[..4].iter().all(Option::is_none),
            "no checkpoint scroll callback records under another surface: {batches:?}"
        );
    }

    /// Re-runs the named test alone in a child process and reports `true`
    /// when the caller is the parent and has nothing left to do. The window
    /// tests install the testing backend, and the other tests here assert on
    /// process-wide trace accounting that a stray input would disturb.
    fn runs_in_child(name: &str) -> bool {
        const CHILD: &str = "FOCUSFORGE_GUI_WINDOW_DRAG_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return false;
        }
        let status = std::process::Command::new(
            std::env::current_exe().expect("the test binary has a path"),
        )
        .args(["--exact", name, "--test-threads=1"])
        .env(CHILD, "1")
        .status()
        .expect("the isolated window test starts");
        assert!(
            status.success(),
            "the isolated window test passes: {status}"
        );
        true
    }

    /// The element's `(x, y, width, height)` in window coordinates.
    fn rect_of(root: &impl slint::ComponentHandle, id: &str) -> (f32, f32, f32, f32) {
        let element = i_slint_backend_testing::ElementQuery::from_root(root)
            .match_id(id)
            .find_first()
            .unwrap_or_else(|| panic!("no element matched id {id:?}"));
        let (position, size) = (element.absolute_position(), element.size());
        (position.x, position.y, size.width, size.height)
    }

    fn centre_of(root: &impl slint::ComponentHandle, id: &str) -> (f32, f32) {
        let (x, y, w, h) = rect_of(root, id);
        (x + w / 2.0, y + h / 2.0)
    }

    /// One press, a move with the button held and the release. `at_press` is
    /// what the hook must hold by the time the press returns; the move and
    /// the release must add nothing.
    fn press_cycle(
        window: &slint::Window,
        calls: &Mutex<Vec<WindowTarget>>,
        at: (f32, f32),
        button: slint::platform::PointerEventButton,
        at_press: &[WindowTarget],
    ) {
        use slint::platform::WindowEvent;
        let position = slint::LogicalPosition::new(at.0, at.1);
        let before = calls.lock().unwrap().len();
        window.dispatch_event(WindowEvent::PointerMoved { position });
        assert_eq!(calls.lock().unwrap().len(), before, "a move at {at:?}");
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        assert_eq!(
            calls.lock().unwrap()[before..],
            *at_press,
            "{button:?} press at {at:?}"
        );
        window.dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(at.0 + 7.0, at.1),
        });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        assert_eq!(
            calls.lock().unwrap().len() - before,
            at_press.len(),
            "{button:?} move and release at {at:?}"
        );
    }

    /// An installed bridge on the testing backend, with a counting hook to
    /// swap in for the bridge's own.
    struct DragRig {
        app: super::AppWindow,
        controller: Arc<Mutex<AppController>>,
        canvas: Rc<RefCell<super::Canvas>>,
        calls: Arc<Mutex<Vec<WindowTarget>>>,
        _installed: super::Installed,
    }

    impl DragRig {
        fn new() -> Self {
            i_slint_backend_testing::init_no_event_loop();
            let app = super::AppWindow::new().unwrap();
            let controller = Arc::new(Mutex::new(AppController::new()));
            let canvas = Rc::new(RefCell::new(super::Canvas::default()));
            let installed = super::install(
                &app,
                controller.clone(),
                canvas.clone(),
                Rc::new(RefCell::new(None)),
            );
            // No event loop runs here, so a sink that drops events replaces
            // the one that defers them.
            controller.lock().unwrap().set_sink(Arc::new(|_| {}));
            Self {
                app,
                controller,
                canvas,
                calls: Arc::new(Mutex::new(Vec::new())),
                _installed: installed,
            }
        }

        fn count_calls(&self) {
            let calls = self.calls.clone();
            self.controller
                .lock()
                .unwrap()
                .set_native_drag(Arc::new(move |target| calls.lock().unwrap().push(target)));
        }

        fn shell_state(&self) -> (bool, ShellMode, Option<PaneSource>) {
            let controller = self.controller.lock().unwrap();
            (
                controller.maximized(),
                controller.mode(),
                controller.detached_pane(),
            )
        }
    }

    #[test]
    fn window_drag_starts_once_per_left_press_on_the_tab_strip() {
        use slint::platform::PointerEventButton::{Left, Middle, Right};

        const NAME: &str = "bridge::tests::window_drag_starts_once_per_left_press_on_the_tab_strip";
        if runs_in_child(NAME) {
            return;
        }
        let rig = DragRig::new();
        let window = rig.app.window();
        window.set_size(slint::PhysicalSize::new(1440, 900));
        // The empty strip between the "+" box and the window controls.
        let empty = || {
            let (x, y, w, h) = rect_of(&rig.app, "FFTabStrip::plus-button");
            let (glyphs_x, ..) = rect_of(&rig.app, "FFTabStrip::window-glyphs");
            ((x + w + glyphs_x) / 2.0, y + h / 2.0)
        };

        // The bridge's own hook finds no native window on the testing
        // backend and leaves the shell as it was.
        let state = rig.shell_state();
        press_cycle(window, &Mutex::new(Vec::new()), empty(), Left, &[]);
        assert_eq!(rig.shell_state(), state);

        rig.count_calls();
        for (width, height) in [(1440, 900), (1024, 700)] {
            window.set_size(slint::PhysicalSize::new(width, height));
            press_cycle(window, &rig.calls, empty(), Left, &[WindowTarget::Main]);
            press_cycle(window, &rig.calls, empty(), Right, &[]);
            press_cycle(window, &rig.calls, empty(), Middle, &[]);
        }

        rig.app.set_project_tabs(
            Rc::new(slint::VecModel::from(vec![ProjectTabView {
                title: "tab".into(),
                unsaved: false,
                selected: true,
                run_mark_icon: "".into(),
                leading_icon: "".into(),
                badge: "".into(),
                badge_live: false,
            }]))
            .into(),
        );
        for id in [
            "FFTabStrip::tab-instance",
            "FFTabStrip::projects-button",
            "FFTabStrip::window-minimize",
        ] {
            press_cycle(window, &rig.calls, centre_of(&rig.app, id), Left, &[]);
        }
        assert_eq!(rig.calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn window_drag_starts_once_per_left_press_on_the_comparison_bar() {
        use slint::platform::PointerEventButton::{Left, Middle, Right};

        const NAME: &str =
            "bridge::tests::window_drag_starts_once_per_left_press_on_the_comparison_bar";
        if runs_in_child(NAME) {
            return;
        }
        let rig = DragRig::new();
        let frames = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames");
        {
            let mut controller = rig.controller.lock().unwrap();
            if let Some(load) = controller.open_paths(&[frames]) {
                load.join().expect("the load worker did not panic");
            }
            controller.settle_open().expect("the fixture load settles");
            controller.undock_requested(PaneSource::Frame);
        }
        super::open_comparison(&rig.app, PaneSource::Frame, &rig.controller, &rig.canvas)
            .expect("the detached window opens on the testing backend");
        let detached = super::COMPARISON_WINDOW
            .with(|slot| slot.borrow().as_ref().cloned())
            .expect("the detached window is kept");
        let window = detached.window();
        // The bar's title area, left of its three controls.
        let title = || centre_of(&*detached, "FFWindowBar::drag-area");

        let state = rig.shell_state();
        press_cycle(window, &Mutex::new(Vec::new()), title(), Left, &[]);
        assert_eq!(rig.shell_state(), state);

        rig.count_calls();
        for (width, height) in [(820, 600), (600, 400)] {
            window.set_size(slint::PhysicalSize::new(width, height));
            press_cycle(
                window,
                &rig.calls,
                title(),
                Left,
                &[WindowTarget::Comparison],
            );
            press_cycle(window, &rig.calls, title(), Right, &[]);
            press_cycle(window, &rig.calls, title(), Middle, &[]);
            for id in ["FFWindowBar::minimize", "FFWindowBar::maximize"] {
                press_cycle(window, &rig.calls, centre_of(&*detached, id), Left, &[]);
            }
        }
        super::hide_comparison();
    }

    #[test]
    fn detached_pane_keeps_unchanged_message_lines() {
        use slint::Model as _;

        const NAME: &str = "bridge::tests::detached_pane_keeps_unchanged_message_lines";
        if runs_in_child(NAME) {
            return;
        }
        let rig = DragRig::new();
        let frames = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-64/frames");
        {
            let mut controller = rig.controller.lock().unwrap();
            if let Some(load) = controller.open_paths(&[frames]) {
                load.join().expect("the load worker did not panic");
            }
            controller.settle_open().expect("the fixture load settles");
            controller.undock_requested(PaneSource::Composite);
        }
        super::open_comparison(
            &rig.app,
            PaneSource::Composite,
            &rig.controller,
            &rig.canvas,
        )
        .expect("the detached window opens on the testing backend");
        let window = super::COMPARISON_WINDOW
            .with(|slot| slot.borrow().as_ref().cloned())
            .expect("the detached window is kept");
        let repaint = || super::repaint(&rig.app, &rig.controller, &rig.canvas);

        repaint();
        let (lines, tiles) = (window.get_message_lines(), window.get_stage_tiles());
        repaint();
        assert!(
            window.get_message_lines() == lines,
            "unchanged lines keep their model"
        );
        assert!(
            window.get_stage_tiles() == tiles,
            "unchanged stage tiles keep their model"
        );

        let stale = slint::ModelRc::new(slint::VecModel::from(vec!["stale".into()]));
        window.set_message_lines(stale.clone());
        repaint();
        assert!(
            window.get_message_lines() != stale && window.get_message_lines().row_count() == 0,
            "other lines replace the model"
        );
        super::hide_comparison();
    }

    #[test]
    fn detached_window_shows_the_live_stack_card_and_docks_back() {
        use i_slint_backend_testing::{ElementHandle, ElementQuery};
        use slint::platform::{PointerEventButton, WindowEvent};

        const NAME: &str =
            "bridge::tests::detached_window_shows_the_live_stack_card_and_docks_back";
        if runs_in_child(NAME) {
            return;
        }
        let rig = DragRig::new();
        let frames = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-64/frames");
        {
            let mut controller = rig.controller.lock().unwrap();
            if let Some(load) = controller.open_paths(&[frames]) {
                load.join().expect("the load worker did not panic");
            }
            controller.settle_open().expect("the fixture load settles");
        }
        let repaint = || super::repaint(&rig.app, &rig.controller, &rig.canvas);
        for pane in [PaneSource::Frame, PaneSource::Composite] {
            rig.controller.lock().unwrap().take_live_stack();
            match pane {
                PaneSource::Frame => rig.app.invoke_frame_undock_requested(),
                PaneSource::Composite => rig.app.invoke_composite_undock_requested(),
            }
            let window = super::COMPARISON_WINDOW
                .with(|slot| slot.borrow().as_ref().cloned())
                .expect("the detached window is kept");
            window
                .window()
                .set_size(slint::LogicalSize::new(820.0, 600.0));
            let shows_card = || {
                ElementHandle::find_by_accessible_label(&*window, "No frames yet")
                    .next()
                    .is_some()
            };
            let dock_controls = || {
                ElementQuery::from_root(&*window)
                    .match_id("FFPane::pane-undock")
                    .find_all()
                    .len()
            };

            assert!(shows_card(), "{pane:?}: on the Live stack tab");
            assert_eq!(dock_controls(), 1, "{pane:?}: without a project");

            rig.controller.lock().unwrap().select_project(0);
            repaint();
            assert!(!shows_card(), "{pane:?}: on a project tab");

            rig.controller.lock().unwrap().take_live_stack();
            repaint();
            assert!(shows_card(), "{pane:?}: back on the Live stack tab");

            let (x, y) = centre_of(&*window, "FFPane::pane-undock");
            let position = slint::LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            for event in [
                WindowEvent::PointerMoved { position },
                WindowEvent::PointerPressed { position, button },
                WindowEvent::PointerReleased { position, button },
            ] {
                window.window().dispatch_event(event);
            }
            assert_eq!(rig.controller.lock().unwrap().detached_pane(), None);
            assert!(
                super::COMPARISON_WINDOW.with(|slot| slot.borrow().is_none()),
                "{pane:?}: docking drops the window and its card"
            );
        }
    }

    #[test]
    fn detached_window_follows_reduced_motion() {
        const NAME: &str = "bridge::tests::detached_window_follows_reduced_motion";
        if runs_in_child(NAME) {
            return;
        }
        let rig = DragRig::new();
        let frames = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames");
        {
            let mut controller = rig.controller.lock().unwrap();
            if let Some(load) = controller.open_paths(&[frames]) {
                load.join().expect("the load worker did not panic");
            }
            controller.settle_open().expect("the fixture load settles");
            controller.undock_requested(PaneSource::Frame);
            controller.set_reduce_motion(true);
        }
        super::open_comparison(&rig.app, PaneSource::Frame, &rig.controller, &rig.canvas)
            .expect("the detached window opens on the testing backend");
        let detached = super::COMPARISON_WINDOW
            .with(|slot| slot.borrow().as_ref().cloned())
            .expect("the detached window is kept");
        let fade = || {
            detached
                .global::<super::comparison::Theme>()
                .get_motion_fast()
        };
        assert!(
            detached
                .global::<super::comparison::Theme>()
                .get_reduce_motion(),
            "a window opened under reduced motion starts with it"
        );
        assert_eq!(fade(), 0);

        rig.app.invoke_appearance_reduce_motion_toggled(false);
        assert!(
            !detached
                .global::<super::comparison::Theme>()
                .get_reduce_motion()
        );
        assert_eq!(fade(), 150);

        rig.app.invoke_appearance_reduce_motion_toggled(true);
        assert!(
            detached
                .global::<super::comparison::Theme>()
                .get_reduce_motion()
        );
        assert!(rig.app.global::<super::Theme>().get_reduce_motion());
        assert!(rig.controller.lock().unwrap().reduce_motion());
        super::hide_comparison();
    }

    /// The editor's footer over a rig that a stand-in capture holds (an idle
    /// run control, no worker behind it): the refusal of a rename reaches the
    /// view as a notice, not as a failure.
    #[test]
    fn rig_editor_footer_shows_why_a_rename_is_refused_while_a_capture_holds_the_rig() {
        const NAME: &str = "bridge::tests::rig_editor_footer_shows_why_a_rename_is_refused_while_a_capture_holds_the_rig";
        if runs_in_child(NAME) {
            return;
        }
        i_slint_backend_testing::init_no_event_loop();
        let app = super::AppWindow::new().unwrap();
        let config = tempfile::tempdir().expect("temporary folder");
        let stored = focusforge_capture::profile::Profile {
            backend: "nonesuch".to_string(),
            backend_settings: toml::Table::new(),
            trigger: None,
            frames: None,
            mechanics: focusforge_core::params::ParamValues::new(),
        };
        let dir = focusforge_capture_backends::rig::profile_dir(Some(config.path()))
            .expect("a configuration folder is given");
        focusforge_capture::profile::save(&dir, "p", &stored).expect("the profile saves");
        let mut controller =
            AppController::with_capture_config_dir(Some(config.path().to_path_buf()));
        controller.select_rig_profile("p").expect("p loads");
        controller.open_rig_settings();
        controller.hold_idle_rig_capture_for_test();

        super::push_rig(&app, &controller);
        let untouched = app.get_rig_editor();
        assert_eq!((untouched.footer.as_str(), untouched.can_save), ("", true));

        controller.edit_rig_settings(|editor| editor.edit_name("renamed"));
        super::push_rig(&app, &controller);
        let renamed = app.get_rig_editor();
        let reason = controller
            .rig()
            .save_refusal()
            .expect("a rename is refused during a capture");
        assert!(reason.starts_with("Capture running."), "{reason}");
        assert_eq!(renamed.footer.as_str(), reason);
        assert!(!renamed.footer_failed, "a refusal is no save failure");
        assert!(!renamed.can_save);
    }

    /// Choosing a saved profile in the popover shows it in the header at
    /// once, without another input to trigger a push.
    #[test]
    fn choosing_a_rig_profile_updates_the_header_immediately() {
        const NAME: &str = "bridge::tests::choosing_a_rig_profile_updates_the_header_immediately";
        if runs_in_child(NAME) {
            return;
        }
        i_slint_backend_testing::init_no_event_loop();
        let app = super::AppWindow::new().unwrap();
        let config = tempfile::tempdir().expect("temporary folder");
        let stored = focusforge_capture::profile::Profile {
            backend: "nonesuch".to_string(),
            backend_settings: toml::Table::new(),
            trigger: None,
            frames: None,
            mechanics: focusforge_core::params::ParamValues::new(),
        };
        let dir = focusforge_capture_backends::rig::profile_dir(Some(config.path()))
            .expect("a configuration folder is given");
        for name in ["first", "second"] {
            focusforge_capture::profile::save(&dir, name, &stored).expect("the profile saves");
        }
        let controller = Arc::new(Mutex::new(AppController::with_capture_config_dir(Some(
            config.path().to_path_buf(),
        ))));
        let canvas = Rc::new(RefCell::new(super::Canvas::default()));
        let _installed = super::install(
            &app,
            controller.clone(),
            canvas,
            Rc::new(RefCell::new(None)),
        );
        controller.lock().unwrap().set_sink(Arc::new(|_| {}));

        app.invoke_rig_profile_chosen("first".into());
        assert_eq!(app.get_rig().name.as_str(), "first");
        app.invoke_rig_profile_chosen("second".into());
        assert_eq!(app.get_rig().name.as_str(), "second");
        assert!(!app.get_rig().menu_open, "choosing closes the popover");
    }

    /// Opening the Rig settings overlay closes every other overlay, and the
    /// view shows them closed without another input.
    #[test]
    fn opening_the_rig_settings_overlay_closes_the_other_overlays() {
        const NAME: &str =
            "bridge::tests::opening_the_rig_settings_overlay_closes_the_other_overlays";
        if runs_in_child(NAME) {
            return;
        }
        i_slint_backend_testing::init_no_event_loop();
        let app = super::AppWindow::new().unwrap();
        let config = tempfile::tempdir().expect("temporary folder");
        let stored = focusforge_capture::profile::Profile {
            backend: "nonesuch".to_string(),
            backend_settings: toml::Table::new(),
            trigger: None,
            frames: None,
            mechanics: focusforge_core::params::ParamValues::new(),
        };
        let dir = focusforge_capture_backends::rig::profile_dir(Some(config.path()))
            .expect("a configuration folder is given");
        focusforge_capture::profile::save(&dir, "first", &stored).expect("the profile saves");
        let controller = Arc::new(Mutex::new(AppController::with_capture_config_dir(Some(
            config.path().to_path_buf(),
        ))));
        let canvas = Rc::new(RefCell::new(super::Canvas::default()));
        let _installed = super::install(
            &app,
            controller.clone(),
            canvas,
            Rc::new(RefCell::new(None)),
        );
        controller.lock().unwrap().set_sink(Arc::new(|_| {}));
        app.invoke_rig_profile_chosen("first".into());

        type Open = fn(&mut AppController);
        let openers: [(&str, Open); 4] = [
            ("calculator", |c| c.toggle_calculator()),
            ("analytics", |c| {
                c.toggle_analytics();
            }),
            ("projects", |c| c.toggle_projects_overlay()),
            ("notification center", |c| c.open_center()),
        ];
        for (overlay, open) in openers {
            {
                let mut controller = controller.lock().unwrap();
                open(&mut controller);
                super::push_calculator(&app, &controller);
                super::push_analytics(&app, &controller);
                super::push_projects_overlay(&app, &controller);
            }
            let shown = (
                app.get_calculator_open(),
                app.get_analytics_open(),
                app.get_projects_overlay_open(),
                controller.lock().unwrap().notification_center_open(),
            );
            assert_ne!(shown, (false, false, false, false), "{overlay} opens");

            app.invoke_rig_settings_requested();

            assert!(app.get_rig_editor().open, "the editor opens over {overlay}");
            assert!(!app.get_calculator_open(), "{overlay}: calculator");
            assert!(!app.get_analytics_open(), "{overlay}: analytics");
            assert!(!app.get_projects_overlay_open(), "{overlay}: projects");
            assert!(
                !controller.lock().unwrap().notification_center_open(),
                "{overlay}: notification center"
            );
            app.invoke_rig_settings_closed();
        }
    }

    /// Choosing another profile in the popover while the editor is open makes
    /// the editor show the chosen profile, a saved one or a new one.
    #[test]
    fn choosing_a_rig_profile_while_the_editor_is_open_shows_it_in_the_editor() {
        const NAME: &str =
            "bridge::tests::choosing_a_rig_profile_while_the_editor_is_open_shows_it_in_the_editor";
        if runs_in_child(NAME) {
            return;
        }
        i_slint_backend_testing::init_no_event_loop();
        let app = super::AppWindow::new().unwrap();
        let config = tempfile::tempdir().expect("temporary folder");
        let stored = focusforge_capture::profile::Profile {
            backend: "nonesuch".to_string(),
            backend_settings: toml::Table::new(),
            trigger: None,
            frames: None,
            mechanics: focusforge_core::params::ParamValues::new(),
        };
        let dir = focusforge_capture_backends::rig::profile_dir(Some(config.path()))
            .expect("a configuration folder is given");
        for name in ["first", "second"] {
            focusforge_capture::profile::save(&dir, name, &stored).expect("the profile saves");
        }
        let controller = Arc::new(Mutex::new(AppController::with_capture_config_dir(Some(
            config.path().to_path_buf(),
        ))));
        let canvas = Rc::new(RefCell::new(super::Canvas::default()));
        let _installed = super::install(
            &app,
            controller.clone(),
            canvas,
            Rc::new(RefCell::new(None)),
        );
        controller.lock().unwrap().set_sink(Arc::new(|_| {}));

        app.invoke_rig_profile_chosen("first".into());
        app.invoke_rig_settings_requested();
        assert_eq!(app.get_rig_editor().name.as_str(), "first");

        // An unsaved edit is discarded, as Cancel discards it.
        app.invoke_rig_name_edited("edited".into());
        assert_eq!(app.get_rig_editor().name.as_str(), "edited");
        app.invoke_rig_profile_chosen("second".into());
        let shown = app.get_rig_editor();
        assert!(
            shown.open && !shown.new,
            "the editor stays open on a saved profile"
        );
        assert_eq!(shown.name.as_str(), "second");
        assert_eq!(app.get_rig().name.as_str(), "second");

        // A new profile's draft is replaced the same way.
        app.invoke_rig_new_profile_requested();
        assert!(app.get_rig_editor().new);
        app.invoke_rig_profile_chosen("first".into());
        let shown = app.get_rig_editor();
        assert!(
            shown.open && !shown.new,
            "the draft gives way to the chosen profile"
        );
        assert_eq!(shown.name.as_str(), "first");
    }
}
