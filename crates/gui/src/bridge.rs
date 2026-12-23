// SPDX-License-Identifier: GPL-3.0-only

//! The Slint side of the seam, and the only file in this crate that names
//! `winit`. Owns the `AppController`, installs its observer sink, wires
//! every `Shell` and `AppWindow` callback as a one-line forward, and performs
//! each `ShellEvent` against the window.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use focusforge_capture::reshoot::RESHOOT_PARAMS;
use slint::ComponentHandle;
use slint::Model as _;
use slint::winit_030::{CustomApplicationHandler, EventResult, WinitWindowAccessor, winit};
use winit::event_loop::ActiveEventLoop;
#[cfg(target_os = "linux")]
use winit::platform::x11::ActiveEventLoopExtX11;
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
    AppController, ChromeKey, DockTab, FolderDialogKind, FolderRowView, FramePane,
    GroupingQuestion, GuardSecondary, JobView, LabelMark, LocateTarget, OpenAs, OpenOutcome,
    OverlayMode, RefusalAction, SaveAsk, SettingsSection, ShellEvent, ShellMode, ShortcutNotice,
    StorageFolder, WindowChromeIntent, WindowTarget,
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
use crate::function_registry::FunctionId;
use crate::gpu_canvas::{CanvasRenderer, InstallResult};
use crate::images::LIVE_ROW_HEIGHT;
use crate::input_map::{
    Action, Button, FIXED_SHORTCUTS, Modifiers, Pinch, Platform, PointerKind, cap_text,
    chord_separator, key_caps,
};
use crate::job;
use crate::live_stack::{self, CardRow, RangeField};
use crate::notifications::Kind;
use crate::overlay::{Thumbnail, grouping_body};
use crate::param_texts;
use crate::picker::{self, DialogAnswer, DialogRequest};
use crate::rig::{Column, Control, RigEditor, split_unit};
use crate::settings_panel::{HeadingState, PanelModel, RowKind, SettingsRow};
use crate::texts::{self, Text, TextKey};
use crate::viewport::{PaneDraw, PaneRect};
#[cfg(windows)]
use crate::win_touchpad::Touchpad;
#[cfg(target_os = "linux")]
use crate::x11_pinch;
use focusforge_ui::{
    AboutState, AnalyticsRowView, AppWindow, CalculatorFieldView,
    CheckpointEntryView as GeneratedCheckpointEntry, CheckpointStickyView, ExportRowView,
    FFManifestRow, FlyoutRow as GeneratedFlyoutRow, FolderFieldState, FunctionChipView, GapTag,
    ImageRowView as GeneratedImageRow, JogBarView, LiveFindRange, LiveInfo, LiveRangeField,
    LiveRunCard, LiveSettings, LiveTimingRow, LiveTurntable, LiveTurntableField,
    NotificationRowView, OverlapSegmentView, PerformanceCap, PerformanceState,
    ProjectCardView as GeneratedProjectCard, ProjectTabView, RecentRowView as GeneratedRecentRow,
    RigColumnView, RigEditorView, RigFieldView, RigProfileRow, RigSettingRowView, RigTestView,
    RigView, RunSummaryGap, RunSummaryLine, RunSummaryRow, SearchGroupView, SearchRowView,
    SectionHeadView, SettingsRow as GeneratedSettingsRow, Shell, StorageState, SummaryCell,
    TestStepView, Theme, UpdateControlsState,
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
    frame_refusal: Vec<Text>,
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
    pub fn frame_refusal(&self) -> &[Text] {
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
    /// checkpoint's render, a refusal of an unrenderable checkpoint, a
    /// result's preview while its render loads, or nothing while it renders
    /// without one. A checkpoint that cannot be rendered, or whose render
    /// fails to open, is refused as the checkpoint `label` names.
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
                    Some(FramePane::Refused) => {
                        self.refuse_frame(job::checkpoint_refusal_lines(label))
                    }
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
    pub fn refuse_frame(&mut self, lines: Vec<Text>) {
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
                    &prepared.weights,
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

thread_local! {
    /// The canvas of the installed window, for event-loop work that cannot
    /// capture it.
    static WINDOW_CANVAS: RefCell<Option<Rc<RefCell<Canvas>>>> = const { RefCell::new(None) };
    /// The one optional detached pane. The source textures stay in `Canvas`;
    /// this window only binds the matching image on the shared device.
    static COMPARISON_WINDOW: RefCell<Option<Rc<ComparisonWindow>>> = const { RefCell::new(None) };
}

fn window_canvas() -> Option<Rc<RefCell<Canvas>>> {
    WINDOW_CANVAS.with(|slot| slot.borrow().clone())
}

/// Installs the region renders a worker parked, then repaints when any landed.
fn settle_region_renders(
    app: &AppWindow,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
) {
    let installed = {
        let _settle = measurement_scope("gui_region_render_settle");
        controller.lock().unwrap().install_parked_region_renders()
    };
    // A tick the repaint already settled leaves nothing to show.
    if installed {
        repaint(app, controller, canvas);
    }
}

/// Repaints, then refreshes the Live stack tab's shots.
fn show_live_preview(
    app: &AppWindow,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
) {
    repaint(app, controller, canvas);
    push_live_frames(app, &controller.lock().unwrap());
}

/// Settles the checkpoint render, edit session or origin readers `event`
/// names, then repaints.
fn settle_completion(
    app: &AppWindow,
    controller: &Arc<Mutex<AppController>>,
    canvas: &Rc<RefCell<Canvas>>,
    event: &ShellEvent,
) {
    {
        let mut controller = controller.lock().unwrap();
        match event {
            ShellEvent::EditSessionReady => {
                let _settle = measurement_scope("gui_session_settle");
                controller.settle_edit_session();
            }
            ShellEvent::FocusPeakingReady => {
                let _settle = measurement_scope("gui_peaking_settle");
                controller.settle_focus_peaking();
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
    repaint(app, controller, canvas);
}

/// Shows the loading indicator while a load or a save is running, or a
/// settled open still waits on its first frame or visible previews, worded
/// for a save whenever one is.
pub fn push_busy(app: &AppWindow, controller: &AppController) {
    let saving = controller.save_in_flight();
    let caption = if saving {
        TextKey::SavingCaption
    } else {
        TextKey::LoadingCaption
    };
    app.global::<Shell>().set_load_caption(word(app, caption));
    app.global::<Shell>()
        .set_load_active(controller.load_in_flight() || saving || controller.opening_pending());
}

/// The words of a text that takes no values.
fn word(app: &AppWindow, key: TextKey) -> slint::SharedString {
    crate::texts::render(app, &Text::new(key)).into()
}

/// The caps of one chord, worded in the selected language.
fn render_caps(app: &AppWindow, caps: &[String]) -> Vec<String> {
    caps.iter()
        .map(|cap| crate::texts::render(app, &cap_text(cap)))
        .collect()
}

fn caps_model(app: &AppWindow, caps: &[String]) -> slint::ModelRc<slint::SharedString> {
    let caps: Vec<slint::SharedString> =
        render_caps(app, caps).into_iter().map(Into::into).collect();
    Rc::new(slint::VecModel::from(caps)).into()
}

/// The line under a row whose rebind did not apply.
fn shortcut_message(app: &AppWindow, notice: &ShortcutNotice) -> String {
    match notice {
        ShortcutNotice::Refused(text) => crate::texts::render(app, text),
        ShortcutNotice::Taken { caps, holder } => {
            let chord = render_caps(app, caps).join(chord_separator(Platform::current()));
            let taken = Text::new(TextKey::ShortcutTaken)
                .value(chord)
                .value(word(app, *holder).as_str());
            crate::texts::render(app, &taken)
        }
    }
}

/// Hands each control with a shortcut the caps its tooltip shows.
fn push_control_shortcuts(app: &AppWindow, controller: &AppController) {
    let caps = |action| caps_model(app, &controller.action_key_caps(action));
    let shell = app.global::<Shell>();
    shell.set_undo_shortcut(caps(Action::Undo));
    shell.set_redo_shortcut(caps(Action::Redo));
    shell.set_jog_back_shortcut(caps(Action::JogBack));
    shell.set_jog_forward_shortcut(caps(Action::JogForward));
    shell.set_jog_back_fine_shortcut(caps(Action::JogBackFine));
    shell.set_jog_forward_fine_shortcut(caps(Action::JogForwardFine));
    shell.set_jog_stop_shortcut(caps(Action::StopMotion));
    shell.set_overlay_shortcut(caps(Action::ToggleOverlay));
    shell.set_overlay_mode_shortcut(caps(Action::CycleOverlayMode));
    // The rail writes a chord with a space, on a Mac with nothing between.
    let separator = match Platform::current() {
        Platform::Mac => "",
        Platform::Other => " ",
    };
    let rail: Vec<slint::SharedString> = FIXED_SHORTCUTS[..4]
        .iter()
        .map(|(trigger, _)| render_caps(app, &key_caps(trigger)).join(separator).into())
        .collect();
    shell.set_project_shortcuts(Rc::new(slint::VecModel::from(rail)).into());
}

/// Fills the Input tab's shortcut list: its area blocks, its provenance line and the
/// lines naming a refused `[input]` table. Every control's tooltip shortcut
/// follows the same table.
pub fn push_input_map_view(app: &AppWindow, controller: &AppController) {
    push_control_shortcuts(app, controller);
    let listening = controller.shortcut_listening();
    let pending = controller.shortcut_pending();
    let notice = controller
        .shortcut_notice()
        .map(|(row, notice)| (row, shortcut_message(app, notice)));
    let chord = |caps: Vec<String>| crate::ShortcutChord {
        caps: caps_model(app, &caps),
    };
    let areas: Vec<crate::ShortcutArea> = controller
        .shortcut_areas()
        .into_iter()
        .map(|area| {
            let rows: Vec<crate::ShortcutRow> = area
                .rows
                .into_iter()
                .map(|r| {
                    let chords: Vec<crate::ShortcutChord> =
                        r.chords.into_iter().map(chord).collect();
                    let binding = r.binding.filter(|_| r.editable);
                    let pending_caps = pending
                        .as_ref()
                        .filter(|(row, _)| Some(*row) == binding)
                        .map(|(_, caps)| caps.clone());
                    let (state, message) = match binding {
                        None => ("read-only", ""),
                        Some(i) if listening == Some(i) => ("listening", ""),
                        Some(_) if pending_caps.is_some() => ("pending", ""),
                        Some(i) => match &notice {
                            Some((row, message)) if *row == i => ("refused", message.as_str()),
                            _ => ("idle", ""),
                        },
                    };
                    let (chords, previous) = match pending_caps {
                        Some(caps) => (vec![chord(caps)], chords),
                        None => (chords, Vec::new()),
                    };
                    crate::ShortcutRow {
                        label: word(app, r.label),
                        chords: Rc::new(slint::VecModel::from(chords)).into(),
                        previous: Rc::new(slint::VecModel::from(previous)).into(),
                        binding: binding.map_or(-1, |i| i as i32),
                        state: state.into(),
                        message: message.into(),
                    }
                })
                .collect();
            crate::ShortcutArea {
                heading: word(app, area.heading),
                rows: Rc::new(slint::VecModel::from(rows)).into(),
            }
        })
        .collect();
    app.global::<Shell>()
        .set_shortcut_areas(Rc::new(slint::VecModel::from(areas)).into());
    app.global::<Shell>()
        .set_shortcut_listening(listening.is_some() || pending.is_some());
    let (source, problems) = controller.input_source();
    app.global::<Shell>()
        .set_input_source(crate::texts::render(app, &source).into());
    let problems: Vec<slint::SharedString> = problems
        .iter()
        .map(|problem| crate::texts::render(app, problem).into())
        .collect();
    app.global::<Shell>()
        .set_input_problems(Rc::new(slint::VecModel::from(problems)).into());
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
        app,
        app.global::<Shell>().get_frame_message_lines(),
        canvas.borrow().frame_refusal(),
    ) {
        app.global::<Shell>().set_frame_message_lines(lines);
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
            set_image_if_changed(&app.global::<Shell>().get_frame_source(), image, |image| {
                app.global::<Shell>().set_frame_source(image)
            });
            app.global::<Shell>().set_frame_image_x(dst.0);
            app.global::<Shell>().set_frame_image_y(dst.1);
            app.global::<Shell>().set_frame_image_w(dst.2);
            app.global::<Shell>().set_frame_image_h(dst.3);
            app.global::<Shell>().set_frame_crop_x(draw.crop.0);
            app.global::<Shell>().set_frame_crop_y(draw.crop.1);
            app.global::<Shell>().set_frame_crop_w(draw.crop.2);
            app.global::<Shell>().set_frame_crop_h(draw.crop.3);
            app.global::<Shell>().set_pixelated(draw.pixelated);
        }
        None => {
            set_image_if_changed(
                &app.global::<Shell>().get_frame_source(),
                slint::Image::default(),
                |image| app.global::<Shell>().set_frame_source(image),
            );
            app.global::<Shell>().set_frame_image_x(0.0);
            app.global::<Shell>().set_frame_image_y(0.0);
            app.global::<Shell>().set_frame_image_w(0.0);
            app.global::<Shell>().set_frame_image_h(0.0);
            app.global::<Shell>().set_frame_crop_x(0.0);
            app.global::<Shell>().set_frame_crop_y(0.0);
            app.global::<Shell>().set_frame_crop_w(0.0);
            app.global::<Shell>().set_frame_crop_h(0.0);
        }
    }

    // The backdrop shows wherever it exists, whether or not the exact
    // texture does; only a pane with neither is cleared.
    let (backdrop, rect) = frame_draw
        .and_then(|draw| canvas.frame_backdrop_placement(&draw))
        .unwrap_or_default();
    set_image_if_changed(
        &app.global::<Shell>().get_frame_backdrop(),
        backdrop,
        |image| app.global::<Shell>().set_frame_backdrop(image),
    );
    app.global::<Shell>().set_frame_backdrop_x(rect.0);
    app.global::<Shell>().set_frame_backdrop_y(rect.1);
    app.global::<Shell>().set_frame_backdrop_w(rect.2);
    app.global::<Shell>().set_frame_backdrop_h(rect.3);
    let (backdrop, rect) = plane_draw
        .and_then(|draw| renderer?.backdrop_placement(Pane::Composite, &draw))
        .unwrap_or_default();
    set_image_if_changed(&app.global::<Shell>().get_backdrop(), backdrop, |image| {
        app.global::<Shell>().set_backdrop(image)
    });
    app.global::<Shell>().set_backdrop_x(rect.0);
    app.global::<Shell>().set_backdrop_y(rect.1);
    app.global::<Shell>().set_backdrop_w(rect.2);
    app.global::<Shell>().set_backdrop_h(rect.3);

    let planes = plane_draw.and_then(|draw| {
        let placed = renderer?.placement(Pane::Composite, &draw)?;
        Some((draw, placed))
    });
    match planes {
        Some((draw, (image, dst))) => {
            set_image_if_changed(
                &app.global::<Shell>().get_composite_source(),
                image,
                |image| app.global::<Shell>().set_composite_source(image),
            );
            app.global::<Shell>().set_image_x(dst.0);
            app.global::<Shell>().set_image_y(dst.1);
            app.global::<Shell>().set_image_w(dst.2);
            app.global::<Shell>().set_image_h(dst.3);
            app.global::<Shell>().set_crop_x(draw.crop.0);
            app.global::<Shell>().set_crop_y(draw.crop.1);
            app.global::<Shell>().set_crop_w(draw.crop.2);
            app.global::<Shell>().set_crop_h(draw.crop.3);
            app.global::<Shell>().set_pixelated(draw.pixelated);
        }
        None => {
            set_image_if_changed(
                &app.global::<Shell>().get_composite_source(),
                slint::Image::default(),
                |image| app.global::<Shell>().set_composite_source(image),
            );
            app.global::<Shell>().set_image_x(0.0);
            app.global::<Shell>().set_image_y(0.0);
            app.global::<Shell>().set_image_w(0.0);
            app.global::<Shell>().set_image_h(0.0);
            app.global::<Shell>().set_crop_x(0.0);
            app.global::<Shell>().set_crop_y(0.0);
            app.global::<Shell>().set_crop_w(0.0);
            app.global::<Shell>().set_crop_h(0.0);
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

/// Feeds one trackpad gesture event into the view it lies over, in `target`'s
/// window.
pub fn trackpad_pinched(app: &AppWindow, target: WindowTarget, pinch: Pinch) {
    let comparison = match target {
        WindowTarget::Main => None,
        WindowTarget::Comparison => {
            let Some(open) = COMPARISON_WINDOW.with(|slot| slot.borrow().clone()) else {
                return;
            };
            Some(open)
        }
    };
    let (hovered, window, origin) = match &comparison {
        None => (
            app.get_canvas_pane_hovered(),
            app.window(),
            (app.get_canvas_x(), app.get_canvas_y()),
        ),
        Some(open) => (
            open.get_pane_hovered(),
            open.window(),
            (open.get_pane_x(), open.get_pane_y()),
        ),
    };
    // The reverse of `pointer_kind`. A gesture starts only over the image: a
    // start elsewhere goes in as an end, so no start left by a gesture whose
    // end never arrived takes its updates. Updates and ends need no check.
    let kind = match pinch.kind {
        PointerKind::Down if hovered => 0,
        PointerKind::Down | PointerKind::Up => 1,
        PointerKind::Move => 2,
    };
    let scale_factor = window.scale_factor();
    let x = pinch.x / scale_factor - origin.0;
    let y = pinch.y / scale_factor - origin.1;
    match &comparison {
        None => {
            app.global::<Shell>()
                .invoke_canvas_pinched(kind, pinch.scale, x, y, pinch.dx, pinch.dy)
        }
        Some(open) => open.invoke_pane_pinched(kind, pinch.scale, x, y, pinch.dx, pinch.dy),
    }
}

/// Whether a touchpad contact over the window `window` names is the image's:
/// the pointer is over it and nothing blocks the canvas. With it, that
/// window's scale factor. `None` once the window is closed.
#[cfg(windows)]
pub(crate) fn touchpad_view(app: &AppWindow, window: u64) -> Option<(bool, f32)> {
    let (hovered, scale_factor) = match window_target(app, window)? {
        WindowTarget::Main => (app.get_canvas_pane_hovered(), app.window().scale_factor()),
        WindowTarget::Comparison => COMPARISON_WINDOW.with(|slot| {
            let open = slot.try_borrow().ok()?;
            let open = open.as_ref()?;
            Some((open.get_pane_hovered(), open.window().scale_factor()))
        })?,
    };
    // The window procedure asks this, so the answer is read from the window:
    // the controller's lock may be held by the code that sent the message.
    Some((hovered && !app.get_canvas_blocked(), scale_factor))
}

/// The open window whose window system id is `window`.
#[cfg(any(target_os = "linux", windows))]
fn window_target(app: &AppWindow, window: u64) -> Option<WindowTarget> {
    let named = |open: &slint::Window| {
        open.with_winit_window(|native| u64::from(native.id())) == Some(window)
    };
    if named(app.window()) {
        return Some(WindowTarget::Main);
    }
    COMPARISON_WINDOW
        .with(|slot| slot.try_borrow().ok().and_then(|open| open.clone()))
        .filter(|open| named(open.window()))
        .map(|_| WindowTarget::Comparison)
}

/// Feeds `pinch` to the open window it names.
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn deliver_pinch(app: &AppWindow, pinch: Pinch) {
    if let Some(target) = window_target(app, pinch.window) {
        trackpad_pinched(app, target, pinch);
    }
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
            pane_label_text(
                &texts::render_line(app, &controller.frame_pane_line()),
                label_mark,
            ),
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
                window.set_bar_title(word(app, TextKey::BarTitleFrame));
                if let Some(lines) =
                    changed_lines(app, window.get_message_lines(), canvas.frame_refusal())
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
                window.set_bar_title(word(app, TextKey::BarTitleComposite));
                if let Some(lines) = changed_lines(app, window.get_message_lines(), &messages) {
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
    app.global::<Shell>()
        .set_frame_label_icon(matches!(mark, Some(LabelMark::Icon(_))));
    app.global::<Shell>()
        .set_frame_label_swatch(matches!(mark, Some(LabelMark::Swatch(_))));
    app.global::<Shell>()
        .set_frame_label_icon_color(label_mark_color(mark));
}

/// A fresh model of `lines` worded, or `None` when `current` already shows
/// them: a pane's message lines are replaced only on a change, since a fresh
/// model re-mounts every line.
fn changed_lines(
    app: &AppWindow,
    current: slint::ModelRc<slint::SharedString>,
    lines: &[Text],
) -> Option<slint::ModelRc<slint::SharedString>> {
    let lines: Vec<slint::SharedString> = lines
        .iter()
        .map(|line| crate::texts::render(app, line).into())
        .collect();
    if current.iter().eq(lines.iter().cloned()) {
        return None;
    }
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
        controller.ensure_focus_peaking();
        let live = controller.live_stack_selected();
        let live_planes = live.then(|| controller.live_planes()).flatten();
        let lines = controller.composite_message_lines();
        (feed, loaded, live, live_planes, lines)
    };
    if let Some(lines) = changed_lines(
        app,
        app.global::<Shell>().get_composite_message_lines(),
        &message_lines,
    ) {
        app.global::<Shell>().set_composite_message_lines(lines);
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
            texts::render_line(app, &controller.frame_pane_line()),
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

    app.global::<Shell>().set_zoom_readout(readout.into());
    app.global::<Shell>().set_project_loaded(project_loaded);
    app.global::<Shell>()
        .set_frame_label(pane_label_text(&frame_label, frame_label_mark).into());
    set_frame_label_mark(app, frame_label_mark);
    if let Some(lines) = changed_lines(
        app,
        app.global::<Shell>().get_frame_message_lines(),
        canvas.borrow().frame_refusal(),
    ) {
        app.global::<Shell>().set_frame_message_lines(lines);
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
    set_image_if_changed(
        &app.global::<Shell>().get_cursor_preview(),
        image,
        |image| app.global::<Shell>().set_cursor_preview(image),
    );
    app.global::<Shell>().set_cursor_preview_x(x);
    app.global::<Shell>().set_cursor_preview_y(y);
    app.global::<Shell>().set_cursor_preview_width(width);
    app.global::<Shell>().set_cursor_preview_height(height);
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
        | ShellEvent::FocusPeakingReady
        | ShellEvent::CheckpointRenderReady
        | ShellEvent::ThumbnailsReady
        | ShellEvent::ExportReady
        | ShellEvent::CheckpointsChanged => InputSurface::Other,
        ShellEvent::ProjectsChanged
        | ShellEvent::TabScrollChanged
        | ShellEvent::QuestionRaised(_)
        | ShellEvent::EntryRefused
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
        app.global::<Shell>().set_refusal_open(false);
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

/// Closes the input scopes a destroyed window left open.
fn record_window_destroyed() {
    for batch in record_destroyed_window().into_iter().flatten() {
        terminal_input_scope("gui_input_window_destroyed", batch);
    }
}

/// What a window callback reaches: the controller, the canvas it repaints and
/// the main window.
#[derive(Clone)]
struct Context {
    controller: Arc<Mutex<AppController>>,
    canvas: Rc<RefCell<Canvas>>,
    app: slint::Weak<AppWindow>,
}

/// Registers `$handler` on `$target`, handing it its own clone of `$ctx`.
macro_rules! forward {
    ($target:ident.$register:ident, $ctx:ident, $handler:expr) => {{
        let $ctx = $ctx.clone();
        $target.$register($handler);
    }};
}

/// Runs `act` (which opens the settings modal on a section and returns its
/// open state), then pushes the settings views the way the other openers do.
fn open_settings_from_notification(ctx: &Context, act: impl FnOnce(&mut AppController) -> bool) {
    record_settings_input();
    let (open, section) = {
        let mut controller = ctx.lock();
        let open = act(&mut controller);
        (open, controller.settings_section())
    };
    if let Some(app) = ctx.app.upgrade() {
        app.global::<Shell>().set_settings_open(open);
        app.global::<Shell>()
            .set_settings_section(section.slug().into());
        push_performance_view(&app, &ctx.controller);
        push_storage_view(&app, &ctx.controller);
        refresh_toast(&app, &ctx.controller);
        direct_publication_scope(InputSurface::Settings);
        repaint(&app, &ctx.controller, &ctx.canvas);
    }
}

impl Context {
    fn lock(&self) -> MutexGuard<'_, AppController> {
        self.controller.lock().unwrap()
    }

    /// Locks `controller`, runs `mutate` against it, then repaints if the
    /// window is still alive.
    fn dispatch(&self, mutate: impl FnOnce(&mut AppController)) {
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
        mutate(&mut self.lock());
        if let Some(app) = self.app.upgrade() {
            repaint(&app, &self.controller, &self.canvas);
        } else {
            record_window_destroyed();
        }
    }

    fn dispatch_gallery(&self, mutate: impl FnOnce(&mut AppController)) {
        self.dispatch_shared(InputSurface::Gallery, mutate);
    }

    /// [`Context::dispatch`] for a callback whose input belongs to `surface` as well as
    /// the canvas it repaints.
    fn dispatch_shared(&self, surface: InputSurface, mutate: impl FnOnce(&mut AppController)) {
        record_shared_surface_input(surface, InputSurface::Canvas);
        mutate(&mut self.lock());
        if let Some(app) = self.app.upgrade() {
            repaint(&app, &self.controller, &self.canvas);
        } else {
            record_window_destroyed();
        }
    }

    /// [`Context::dispatch`] for pointer events: `mutate` runs at once, the repaint is
    /// deferred to one zero-delay timer, so every pointer event delivered before
    /// it fires shares one repaint and a drag costs one per event-loop turn.
    /// `mutate` returns whether the event changed anything a repaint shows; one
    /// that did not schedules none, and its input closes on its own unless a
    /// repaint is already pending to carry it.
    fn dispatch_coalesced(
        &self,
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
        let changed = mutate(&mut self.lock());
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
        let (ctx, gate) = (self.clone(), gate.clone());
        slint::Timer::single_shot(Duration::ZERO, move || {
            if gate.take()
                && let Some(app) = ctx.app.upgrade()
            {
                repaint(&app, &ctx.controller, &ctx.canvas);
            } else {
                record_window_destroyed();
            }
        });
    }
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
    app.global::<Shell>().set_detached_pane(detached.into());
    app.global::<Shell>()
        .set_canvas_undock_enabled(detached.is_empty());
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
    let ctx = Context {
        controller: controller.clone(),
        canvas: canvas.clone(),
        app: app.as_weak(),
    };
    forward!(window.on_dock_requested, ctx, move || {
        if let Some(app) = ctx.app.upgrade() {
            dock_comparison(&app, pane, &ctx.controller, &ctx.canvas);
        }
    });
    forward!(
        window.on_window_drag_pointer,
        ctx,
        move |pointer_button, down| {
            if down {
                record_direct_input();
            }
            ctx.lock()
                .window_drag_pointer(WindowTarget::Comparison, button(pointer_button), down);
        }
    );
    forward!(window.on_window_minimize_requested, ctx, move || {
        ctx.lock()
            .window_chrome(WindowTarget::Comparison, WindowChromeIntent::Minimize);
    });
    forward!(window.on_window_maximize_toggled, ctx, move || {
        ctx.lock()
            .window_chrome(WindowTarget::Comparison, WindowChromeIntent::ToggleMaximize);
    });
    forward!(window.on_window_close_requested, ctx, move || {
        if let Some(app) = ctx.app.upgrade() {
            dock_comparison(&app, pane, &ctx.controller, &ctx.canvas);
        }
    });
    let slint_window = window.window();
    forward!(slint_window.on_close_requested, ctx, move || {
        if let Some(app) = ctx.app.upgrade() {
            dock_comparison(&app, pane, &ctx.controller, &ctx.canvas);
        }
        slint::CloseRequestResponse::HideWindow
    });
    let ready = Rc::new(Cell::new(false));
    install_comparison_input(&window, pane, ctx, ready.clone());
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

#[cfg(feature = "test-hooks")]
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
    ctx: Context,
    ready: Rc<Cell<bool>>,
) {
    let gate = Rc::new(RepaintGate::default());
    forward!(window.on_pane_hover_changed, ctx, move || {
        if let Some(app) = ctx.app.upgrade() {
            repaint(&app, &ctx.controller, &ctx.canvas);
        }
    });
    forward!(
        window.on_pane_key_pressed,
        ctx,
        move |text, ctrl, shift, alt| {
            if let Some(app) = ctx.app.upgrade() {
                app.invoke_canvas_key_pressed(text, ctrl, shift, alt);
            }
        }
    );
    forward!(
        window.on_pane_key_released,
        ctx,
        move |text, ctrl, shift, alt| {
            if let Some(app) = ctx.app.upgrade() {
                app.invoke_canvas_key_released(text, ctrl, shift, alt);
            }
        }
    );
    forward!(window.on_pane_focus_changed, ctx, move || {
        if let Some(app) = ctx.app.upgrade() {
            app.global::<Shell>().invoke_canvas_focus_changed();
        }
    });
    window.on_pane_scrolled({
        let ctx = ctx.clone();
        let gate = gate.clone();
        move |delta_x, delta_y, x, y, ctrl, shift, alt| {
            ctx.dispatch_coalesced(&gate, |controller| {
                let mods = modifiers(controller, ctrl, shift, alt);
                controller.wheel_for_pane(pane, delta_x, delta_y, x, y, mods);
                true
            });
        }
    });
    window.on_pane_pinched({
        let ctx = ctx.clone();
        let gate = gate.clone();
        move |kind, factor, x, y, dx, dy| {
            ctx.dispatch_coalesced(&gate, |controller| {
                controller.pinch_for_pane(pane, pointer_kind(kind), factor, x, y, (dx, dy))
            });
        }
    });
    window.on_pane_pointer({
        let ctx = ctx.clone();
        let gate = gate.clone();
        move |btn, kind, x, y, ctrl, shift, alt| {
            ctx.dispatch_coalesced(&gate, |controller| {
                let mods = modifiers(controller, ctrl, shift, alt);
                let kind = pointer_kind(kind);
                controller.pointer_for_pane(pane, kind, button(btn), x, y, mods)
            });
        }
    });
    window.on_pane_dragged({
        let ctx = ctx.clone();
        let gate = gate.clone();
        move |x, y| {
            ctx.dispatch_coalesced(&gate, |controller| {
                controller.pointer_moved_for_pane(pane, x, y);
                true
            });
        }
    });
    window.on_pane_resized({
        let ctx = ctx.clone();
        let window_weak = window.as_weak();
        move || {
            if !ready.get() {
                return;
            }
            if let (Some(app), Some(window)) = (ctx.app.upgrade(), window_weak.upgrade()) {
                update_detached_geometry(&app, &window, &ctx.controller);
                repaint(&app, &ctx.controller, &ctx.canvas);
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
        app.global::<Shell>()
            .set_diagnostics_manifest_scroll_offset(offset);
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
            value: texts::render(app, &entry.value).into(),
            not_redacted: entry.not_redacted,
        })
        .collect();
    app.global::<Shell>()
        .set_diagnostics_rows(Rc::new(slint::VecModel::from(rows)).into());
    app.global::<Shell>()
        .set_diagnostics_note(optional_words(app, view.note.as_ref()));
    app.global::<Shell>()
        .set_diagnostics_include_minidumps(view.include_minidumps);
    app.global::<Shell>().set_diagnostics_loading(view.loading);
    app.global::<Shell>()
        .set_diagnostics_manifest_scroll_offset(view.manifest_scroll_offset);
    app.global::<Shell>()
        .set_diagnostics_manifest_content_height(view.manifest_content_height);
    set_diagnostics_destination_fields(app, &view);
}

/// Pushes the destination field and the footer it drives, leaving the
/// manifest rows model in place: a keystroke changes nothing else.
fn push_diagnostics_destination(app: &AppWindow, controller: &Arc<Mutex<AppController>>) {
    let view = controller.lock().unwrap().diagnostics_view();
    set_diagnostics_destination_fields(app, &view);
}

fn set_diagnostics_destination_fields(app: &AppWindow, view: &DiagnosticsView) {
    app.global::<Shell>()
        .set_diagnostics_destination(view.destination.as_str().into());
    let status = match view.status {
        DiagnosticsStatus::Idle => "idle",
        DiagnosticsStatus::ExistingFile => "existing-file",
        DiagnosticsStatus::Writing => "writing",
        DiagnosticsStatus::Written => "written",
        DiagnosticsStatus::Failed => "failed",
    };
    app.global::<Shell>().set_diagnostics_status(status.into());
    app.global::<Shell>()
        .set_diagnostics_message(texts::render(app, &view.message).into());
    app.global::<Shell>()
        .set_diagnostics_primary_label(texts::render(app, &view.primary_label).into());
    app.global::<Shell>().set_diagnostics_busy(view.busy);
}

/// Rebuilds the Performance tab's whole view from the controller and pushes
/// it into the window. The view is built under the controller lock and
/// pushed after the guard drops.
pub fn push_performance_view(app: &AppWindow, controller: &Arc<Mutex<AppController>>) {
    let view = controller.lock().unwrap().performance_view();
    let cap = |field: &crate::performance_settings::CapField| PerformanceCap {
        text: field.text.as_str().into(),
        placeholder: crate::texts::render(app, &field.placeholder).into(),
        unit: field.unit.label().into(),
        invalid: field.invalid,
        enabled: field.enabled,
        limit: crate::texts::render(app, &field.limit).into(),
        unit_open: field.unit_open,
    };
    app.global::<Shell>().set_performance(PerformanceState {
        gpu: view.gpu,
        gpu_enabled: view.gpu_enabled,
        backend: crate::texts::render(app, &view.backend).into(),
        host_cap: cap(&view.host_cap),
        vram_cap: cap(&view.vram_cap),
        note: crate::texts::render(app, &view.note).into(),
    });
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

/// Pushes whether each Appearance list is open.
fn push_appearance_lists(app: &AppWindow, controller: &AppController) {
    let shell = app.global::<Shell>();
    shell.set_appearance_menu_open(controller.appearance_menu_open());
    shell.set_appearance_language_menu_open(controller.appearance_language_menu_open());
}

/// Rebuilds the Storage tab's whole view from the controller and pushes it
/// into the window. The view is built under the controller lock and pushed
/// after the guard drops.
pub fn push_storage_view(app: &AppWindow, controller: &Arc<Mutex<AppController>>) {
    let view = controller.lock().unwrap().storage_view();
    let field = |row: &FolderRowView| FolderFieldState {
        text: row.folder.clone().into(),
        status: texts::render(app, &row.status).into(),
        status_tone: row.tone.as_str().into(),
        pending: row.pending,
        reset: row.reset,
    };
    app.global::<Shell>().set_storage(StorageState {
        settings: field(view.row(StorageFolder::Settings)),
        logs: field(view.row(StorageFolder::Logs)),
        crashes: field(view.row(StorageFolder::Crashes)),
        working: field(view.row(StorageFolder::Working)),
        clear_enabled: view.clear_enabled,
        status: texts::render(app, &view.status).into(),
        status_tone: view.status_tone.as_str().into(),
    });
    let shell = app.global::<Shell>();
    shell.set_folder_change_row(
        view.dialog
            .as_ref()
            .map_or("", |dialog| match dialog.kind {
                FolderDialogKind::Working => StorageFolder::Working.id(),
                FolderDialogKind::Logs => StorageFolder::Logs.id(),
                FolderDialogKind::Crashes => StorageFolder::Crashes.id(),
                FolderDialogKind::SettingsMove | FolderDialogKind::SettingsExisting => {
                    StorageFolder::Settings.id()
                }
            })
            .into(),
    );
    if let Some(dialog) = view.dialog {
        let body: Vec<String> = dialog
            .body
            .iter()
            .map(|part| texts::render(app, part))
            .collect();
        shell.set_folder_change_existing(dialog.kind == FolderDialogKind::SettingsExisting);
        shell.set_folder_change_context(dialog.context.into());
        shell.set_folder_change_body(body.join("\n\n").into());
        shell.set_folder_change_info(texts::render(app, &dialog.info).into());
    }
}

/// Pushes the Storage tab's view after a folder input.
fn push_storage_after_input(ctx: &Context) {
    record_surface_input(InputSurface::Other);
    if let Some(app) = ctx.app.upgrade() {
        push_storage_view(&app, &ctx.controller);
        direct_publication_scope(InputSurface::Other);
    }
}

/// Rebuilds the About tab's update controls from the controller and pushes
/// them into the window.
pub fn push_update_controls_view(app: &AppWindow, controller: &Arc<Mutex<AppController>>) {
    let view = controller.lock().unwrap().update_controls_view();
    app.global::<Shell>()
        .set_update_controls(UpdateControlsState {
            check_on_start: view.check_on_start,
            check_enabled: view.check_enabled,
            checking: view.checking,
            status: texts::render(app, &view.status).into(),
            status_tone: view.status_tone.as_str().into(),
            result_text: texts::render(app, &view.result_text).into(),
            skip_enabled: view.skip_enabled,
            failure: texts::render(app, &view.failure).into(),
            save_error: texts::render(app, &view.save_error).into(),
        });
}

/// Pushes the About tab's view into the window: the build's version and
/// repository, the repository shown without its scheme.
pub fn push_about_view(app: &AppWindow) {
    let repository = env!("CARGO_PKG_REPOSITORY");
    app.global::<Shell>().set_about(AboutState {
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
    app.global::<Shell>()
        .set_show_empty_state(controller.plus_selected());
    app.global::<Shell>()
        .set_live_stack_selected(controller.live_stack_selected());
    // The open calculator shows Wait before shot only on the Live stack tab.
    push_calculator(app, &controller);
    // The grouping question closes itself here rather than in its own
    // answer handler -- answering opens a project, which raises this same
    // `ProjectsChanged` push, so the dialog only needs to track whether a
    // question is still pending.
    app.global::<Shell>()
        .set_question_open(controller.pending_question().is_some());
    let merge = controller.merge_confirmation();
    app.global::<Shell>().set_merge_open(merge.is_some());
    if let Some(copy) = merge {
        let word = |text: &Text| crate::texts::render(app, text);
        app.global::<Shell>()
            .set_merge_title(word(&copy.title).into());
        app.global::<Shell>()
            .set_merge_body(word(&copy.worded_body(word)).into());
    }
    match controller
        .pending_close()
        .or_else(|| controller.pending_quit_copy())
        .or_else(|| controller.pending_restore_copy())
        .or_else(|| controller.pending_fuse_copy())
    {
        Some(copy) => {
            let context = copy.worded_context(|name| crate::texts::render(app, name));
            let words = |text| crate::texts::render(app, text).into();
            app.global::<Shell>()
                .set_close_guard_title(words(&copy.title));
            app.global::<Shell>()
                .set_close_guard_context(words(&context));
            app.global::<Shell>()
                .set_close_guard_body(crate::texts::render_phrases(app, &copy.body).into());
            app.global::<Shell>()
                .set_close_guard_secondary_label(words(&copy.secondary_label));
            app.global::<Shell>()
                .set_close_guard_confirm_label(words(&copy.confirm_label));
            let tooltip = |key| crate::texts::button_tooltip(app, Some(key));
            app.global::<Shell>()
                .set_close_guard_secondary_tooltip(tooltip(copy.secondary_label.key));
            app.global::<Shell>()
                .set_close_guard_confirm_tooltip(tooltip(copy.confirm_label.key));
            app.global::<Shell>().set_close_guard_open(true);
        }
        None => app.global::<Shell>().set_close_guard_open(false),
    }
    app.global::<Shell>()
        .set_rail_close_open(controller.rail_close_open());
    app.global::<Shell>()
        .set_live_close_open(controller.live_close_open());
    app.global::<Shell>()
        .set_series_stop_open(controller.series_stop_open());
    push_resume_list(app, &controller);
    match controller.pending_checkpoint_delete_copy() {
        Some((context, body)) => {
            app.global::<Shell>()
                .set_checkpoint_delete_context(crate::texts::render_line(app, &context).into());
            app.global::<Shell>()
                .set_checkpoint_delete_body(optional_words(app, body.as_ref()));
            app.global::<Shell>().set_checkpoint_delete_open(true);
        }
        None => app.global::<Shell>().set_checkpoint_delete_open(false),
    }
    // The dock's own gate for the tab row, the settings panel and the
    // "No project open." note (`crates/ui/ui/shell/dock.slint`) -- otherwise stuck at
    // whatever a canvas gesture (`repaint`, above) last set it to, since a
    // tab switch or close never fires one of its own.
    app.global::<Shell>()
        .set_project_loaded(controller.active_project().is_some());
    app.global::<Shell>()
        .set_composite_ready(controller.composite_ready());
    push_overlay_controls(app, &controller);
    app.global::<Shell>()
        .set_plus_selected(controller.plus_selected());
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
    app.global::<Shell>().set_toolbar_would_queue(would_queue);
    let tabs: Vec<ProjectTabView> = rows
        .into_iter()
        .map(|t| ProjectTabView {
            title: t
                .title_key
                .map_or_else(|| t.title.into(), |key| word(app, key)),
            unsaved: t.unsaved,
            selected: t.selected,
            run_mark_icon: t.run_mark_icon.into(),
            leading_icon: t.leading_icon.into(),
            badge: t.badge.into(),
            badge_live: t.badge_live,
        })
        .collect();
    let updates = sync_rows(app.global::<Shell>().get_project_tabs(), tabs, |model| {
        app.global::<Shell>().set_project_tabs(model)
    });
    record_timing(TimingCounter::RowUpdates, updates as u64);
}

/// Pushes the tab strip's scroll offset, overflow layout and two arrow
/// flags -- the one place `ShellEvent::TabScrollChanged` is performed.
fn push_tab_scroll(app: &AppWindow, controller: &AppController) {
    app.global::<Shell>()
        .set_tab_scroll_x(controller.tab_scroll_x());
    app.global::<Shell>()
        .set_tabs_overflow(controller.tabs_overflow());
    app.global::<Shell>()
        .set_can_scroll_left(controller.can_scroll_left());
    app.global::<Shell>()
        .set_can_scroll_right(controller.can_scroll_right());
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

/// Pushes the center's record count and its rows, newest first.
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
            let mut message = crate::texts::render(app, &n.message);
            if let Some(detail) = &n.detail {
                message = format!("{message}\n{detail}");
            }
            NotificationRowView {
                id: i32::try_from(n.id).unwrap_or(i32::MAX),
                kind: kind_word(n.kind).into(),
                title: crate::texts::render(app, &n.title).into(),
                context: crate::texts::render_line(app, &crate::notifications::context_parts(n))
                    .into(),
                time: n.at.as_str().into(),
                new: n.new,
                message: message.into(),
                selected: is_selected,
                expanded: is_selected && expanded,
                crash_state: crash_state.into(),
                crash_error: crash_error.into(),
                action: n.action.map_or("", |a| a.id()).into(),
            }
        })
        .collect();
    app.global::<Shell>()
        .set_notification_count(i32::try_from(records.len()).unwrap_or(i32::MAX));
    // Newer records go in at the top, so each row keeps its record and no
    // row animates from another record's height.
    let shown = app.global::<Shell>().get_notification_rows();
    if let Some(model) = shown
        .as_any()
        .downcast_ref::<slint::VecModel<NotificationRowView>>()
        && let Some(top) = model.row_data(0).map(|row| row.id)
    {
        let newer = rows.iter().take_while(|row| row.id > top).count();
        for row in rows[..newer].iter().rev() {
            model.insert(0, row.clone());
        }
    }
    sync_rows(shown, rows, |model| {
        app.global::<Shell>().set_notification_rows(model)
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
        let shown = controller.visible_toast().map(|n| {
            // The toast's button, as `FFToast.action` names it.
            let action = match (n.action, &n.url, &n.crash) {
                (Some(action), ..) => action.id(),
                (None, Some(_), _) => "download",
                (None, None, Some(_)) => "diagnostics",
                (None, None, None) => "",
            };
            let context = crate::notifications::context_line(n);
            (n.id, kind_word(n.kind), n.title.clone(), context, action)
        });
        let wait = controller
            .toast_deadline()
            .map(|deadline| deadline.saturating_duration_since(now));
        (shown, wait, banners)
    };
    if !banners.is_empty() {
        let banners = banners
            .iter()
            .map(|banner| crate::texts::render_banner(app, banner))
            .collect();
        crate::native_notify::spawn(banners);
    }
    match shown {
        Some((id, kind, title, context, action)) => {
            app.global::<Shell>()
                .set_toast_id(i32::try_from(id).unwrap_or(i32::MAX));
            app.global::<Shell>().set_toast_kind(kind.into());
            app.global::<Shell>()
                .set_toast_title(crate::texts::render(app, &title).into());
            app.global::<Shell>()
                .set_toast_context(crate::texts::render_line(app, &context).into());
            app.global::<Shell>().set_toast_action(action.into());
            app.global::<Shell>().set_toast_open(true);
        }
        None => app.global::<Shell>().set_toast_open(false),
    }
    {
        let controller = lock_job_tick(controller);
        app.global::<Shell>().set_notifications_unread(
            i32::try_from(controller.unread_notifications()).unwrap_or(i32::MAX),
        );
        let center_open = controller.notification_center_open();
        app.global::<Shell>()
            .set_notification_center_open(center_open);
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
    app.global::<Shell>()
        .set_toolbar_run_state(view.toolbar_run_state.as_str().into());
    app.global::<Shell>()
        .set_stage_word(texts::render(app, &view.stage_word).into());
    app.global::<Shell>()
        .set_step_text(texts::render(app, &view.step_text).into());
    app.global::<Shell>().set_bar_fraction(view.fraction);
    app.global::<Shell>()
        .set_bar_tone(view.bar_tone.as_str().into());
    app.global::<Shell>().set_fuse_enabled(view.fuse_enabled);
    app.global::<Shell>()
        .set_capture_error(optional_words(app, view.capture_error.as_ref()));
    app.global::<Shell>()
        .set_capture_resume_reason(optional_words(app, view.resume_reason.as_ref()));
}

/// `text` worded; empty without one.
fn optional_words(app: &AppWindow, text: Option<&Text>) -> slint::SharedString {
    text.map(|text| texts::render(app, text))
        .unwrap_or_default()
        .into()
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
    card: (String, &'static str),
    visible: bool,
    mosaic_fading: bool,
    source: slint::Image,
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
        t.set_stage_card_title(p.card.0.as_str().into());
        t.set_stage_card_body(p.card.1.into());
        t.set_stage_visible(p.visible);
        t.set_stage_mosaic_fading(p.mosaic_fading);
        set_image_if_changed(&t.get_stage_source(), p.source.clone(), |image| t.set_stage_source(image));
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
fn stage_props(app: &AppWindow, controller: &AppController) -> StageProps {
    let mut props = StageProps {
        label: texts::render(app, &Text::new(TextKey::PaneComposite)),
        ..StageProps::default()
    };
    match controller.stage_view(Instant::now()) {
        Some(job::StageView::Picture(stage)) => {
            if let Some(draw) = controller.plane_draw() {
                props.label = truncate_pane_label(&texts::render(app, &stage.label));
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
                props.rect = (x, y, w, h);
                props.mosaic_fading = stage.fading;
                props.visible = true;
            }
        }
        Some(job::StageView::Placeholder { title, body }) => {
            props.card = (texts::render(app, &Text::new(title)), body);
        }
        None => {}
    }
    props
}

/// Pushes the live run's stage view and the Composite pane's label to the
/// docked window and, while the Composite pane is detached, to its window.
pub fn push_stage_view(app: &AppWindow, controller: &AppController) {
    let _push = measurement_scope("gui_stage_view_push");
    let props = stage_props(app, controller);
    app.global::<Shell>()
        .set_composite_label(props.label.as_str().into());
    apply_stage!(app.global::<Shell>(), props, focusforge_ui::StageTile);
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

#[cfg(feature = "test-hooks")]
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
        // Checked before the push: the tick that finds the landing finished
        // drops it, clears it from the pane and may stop the timer.
        let landing_pending = lock_job_tick(&controller).landing_pending(Instant::now());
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
            if app.global::<Shell>().get_settings_open() {
                let section = app.global::<Shell>().get_settings_section();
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
            && !landing_pending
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
                || previous.position_text != row.position_text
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

/// `row` with its own words, label, choices and shown choice in the selected
/// language, the parameter texts looked up by schema and id. A picker's
/// choices are algorithm names.
fn word_row(app: &AppWindow, row: &SettingsRow) -> SettingsRow {
    let mut row = row.clone();
    if let Some(words) = &row.words {
        let words = texts::render(app, words);
        if row.kind == RowKind::Error {
            row.value_text = words;
        } else {
            row.label = words;
        }
    }
    if row.kind == RowKind::Picker {
        for (name, id) in row.choices.iter_mut().zip(&row.choice_ids) {
            *name = texts::method_name(app, id, name).into();
        }
        row.value_text = texts::method_name(app, &row.selected, &row.value_text).into();
    } else if !row.schema.is_empty() {
        row.label = texts::param_label(app, &row.schema, &row.id, &row.label).into();
        row.help = texts::param_help(app, &row.schema, &row.id, &row.help).into();
        // A value text that names a choice reads like it.
        let shown = row.choices.iter().position(|c| *c == row.value_text);
        for (name, variant) in row.choices.iter_mut().zip(&row.choice_ids) {
            *name = texts::choice_label(app, &row.schema, &row.id, variant, name).into();
        }
        if let Some(at) = shown {
            row.value_text = row.choices[at].clone();
        }
    }
    row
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
    let existing = app.global::<Shell>().get_settings_rows();
    let rows: Vec<GeneratedSettingsRow> = panel
        .rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let live = existing.row_data(i);
            let row = word_row(app, row);
            GeneratedSettingsRow {
                kind: row_kind_str(row.kind).into(),
                section: row.section.clone().into(),
                id: row.id.clone().into(),
                label: row.label.clone().into(),
                help: row.help.clone().into(),
                value_text: row.value_text.clone().into(),
                fraction: row.fraction,
                choices: retained_strings(live.as_ref().map(|r| r.choices.clone()), &row.choices),
                choice_ids: retained_strings(live.map(|r| r.choice_ids), &row.choice_ids),
                selected: row.selected.clone().into(),
                selected_index: row
                    .choice_ids
                    .iter()
                    .position(|id| *id == row.selected)
                    .unwrap_or_default() as i32,
                menu_open: row.menu_open,
                heading_state: heading_state_str(row.heading_state).into(),
                top: row.top,
                disabled: row.disabled,
                nested: row.nested,
                extent: row.extent,
            }
        })
        .collect();
    let updates = sync_rows(existing, rows, |model| {
        app.global::<Shell>().set_settings_rows(model)
    });
    record_timing(TimingCounter::RowUpdates, updates as u64);
    app.global::<Shell>()
        .set_settings_content_height(panel.content_height);
    push_settings_scroll(app, &panel);
    app.global::<Shell>()
        .set_settings_enabled(!controller.job_running() && controller.active_project().is_some());
}

/// Pushes the settings panel's scroll offset and sticky heading alone -- the
/// one place `ShellEvent::SettingsScrolled` is performed. Rows sit in content
/// space, so a scroll moves no row.
pub fn push_settings_scroll(app: &AppWindow, panel: &PanelModel) {
    app.global::<Shell>().set_settings_scroll_y(panel.scroll_y);
    let sticky = panel.sticky.map(|i| &panel.rows[i]);
    app.global::<Shell>().set_settings_sticky(SectionHeadView {
        visible: sticky.is_some(),
        section: sticky
            .map(|r| r.section.as_str())
            .unwrap_or_default()
            .into(),
        label: optional_words(app, sticky.and_then(|r| r.words.as_ref())),
        provenance: sticky
            .map(|r| heading_state_str(r.heading_state))
            .unwrap_or("default")
            .into(),
        push: panel.sticky_push,
    });
}

/// Characters of a name the dock's name column holds: about 142 px in the
/// list and large views, 162 px in the image list, at roughly 6.5 px a
/// character.
fn image_row_name_max_chars(presentation: SourcePresentation) -> usize {
    match presentation {
        SourcePresentation::List | SourcePresentation::Large => 21,
        SourcePresentation::ImageList => 24,
    }
}

/// Characters of a name the Analytics row's 112 px name column holds.
const ANALYTICS_NAME_MAX_CHARS: usize = 16;

/// Shows the chosen window language and whether it still needs a restart.
pub fn push_language_row(app: &AppWindow, controller: &AppController) {
    let shell = app.global::<Shell>();
    // The menu lists the languages in their declaration order.
    shell.set_appearance_language_index(controller.language() as i32);
    shell.set_appearance_language_restart(controller.language_restart_pending());
}

/// Pushes the `Images` panel's whole state -- [`push_settings_panel`]'s
/// twin.
pub fn push_images_panel(app: &AppWindow, controller: &AppController) {
    let _scope = measurement_scope("gui_image_rows");
    prune_source_preview_images();
    app.global::<Shell>()
        .set_editor_enabled(controller.editor_enabled());
    let panel = controller.images_panel();
    let visible_rows = controller.visible_image_rows(&panel);
    let published = controller.published_image_rows(&panel);
    let name_max = image_row_name_max_chars(controller.source_presentation());
    let word = |text: Text| texts::render(app, &text);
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
                method: texts::method_name(
                    app,
                    &row.method,
                    &crate::checkpoints::algorithm_label(&row.method),
                ),
                strokes: if row.strokes > 0 {
                    let count = word(Text::new(TextKey::ImagesStrokes).count(row.strokes));
                    format!("\u{b7} {count}").into()
                } else {
                    slint::SharedString::new()
                },
                badges: slint::ModelRc::new(slint::VecModel::from(
                    row.badges
                        .iter()
                        .map(|&badge| word(Text::new(badge)).into())
                        .collect::<Vec<slint::SharedString>>(),
                )),
                collapsed: row.collapsed,
                warning: slint::SharedString::new(),
                top: row.top,
                height: row.height,
                index: index as i32,
                chip: slint::Color::from_rgb_u8(row.chip[0], row.chip[1], row.chip[2]),
                name: match row.kind {
                    crate::images::RowKind::Frame => truncate_tail(&row.name, name_max),
                    crate::images::RowKind::Checkpoint => row.name.clone(),
                    crate::images::RowKind::ResultsHeading => {
                        word(Text::new(TextKey::ImagesResultsHeading))
                    }
                    crate::images::RowKind::FramesHeading => word(Text::new(TextKey::Frames)),
                    crate::images::RowKind::Hidden => {
                        let reasons: Vec<_> = row.reasons.iter().cloned().map(word).collect();
                        let hidden = row.reasons.iter().map(|r| r.count as usize).sum();
                        word(
                            Text::new(TextKey::ImagesHidden)
                                .value(reasons.join(", "))
                                .count(hidden),
                        )
                    }
                }
                .into(),
                full_name: if frame {
                    row.name.clone()
                } else {
                    String::new()
                }
                .into(),
                time_text: row.trailing_text.clone().into(),
                position_text: row
                    .frame
                    .map(|index| {
                        let position = (index + 1).to_string();
                        word(Text::new(TextKey::ImagesFramePosition).value(position))
                    })
                    .unwrap_or_default()
                    .into(),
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
    let updates = sync_image_rows(app.global::<Shell>().get_images_rows(), rows, |model| {
        app.global::<Shell>().set_images_rows(model)
    });
    controller.set_published_preview_bytes(native_preview_bytes);
    record_timing(TimingCounter::RowUpdates, updates as u64);
    app.global::<Shell>()
        .set_images_content_height(panel.content_height());
    app.global::<Shell>()
        .set_images_list_viewport_y(-controller.images_scroll_y_in(panel.content_height()));
    app.global::<Shell>()
        .set_images_header_count(panel.header_count.to_string().into());
    app.global::<Shell>().set_images_header_note(
        panel
            .header_excluded
            .map(|excluded| word(Text::new(TextKey::ImagesExcluded).count(excluded)))
            .unwrap_or_default()
            .into(),
    );
    let sort = match controller.frame_sort() {
        Some(crate::images::FrameSort::Name) => "name",
        Some(crate::images::FrameSort::CaptureTime) => "capture-time",
        None => "",
    };
    app.global::<Shell>().set_images_sort(sort.into());
    app.global::<Shell>()
        .set_images_sort_menu_open(controller.images_sort_menu_open());
    app.global::<Shell>()
        .set_images_dragging_row(controller.dragging_row().map_or(-1, |i| i as i32));
    app.global::<Shell>()
        .set_images_drag_offset(controller.drag_offset());
    app.global::<Shell>()
        .set_images_drag_capture_active(controller.drag_capture_active());
    app.global::<Shell>()
        .set_images_drag_target_row(controller.drag_target_row().map_or(-1, |i| i as i32));
    app.global::<Shell>()
        .set_images_enabled(!controller.job_running());
    app.global::<Shell>()
        .set_images_presentation(controller.source_presentation().slug().into());

    match controller.pending_frame_change() {
        Some(copy) => {
            let words = |text: &Text| slint::SharedString::from(crate::texts::render(app, text));
            app.global::<Shell>().set_frame_warning_open(true);
            app.global::<Shell>()
                .set_frame_warning_title(words(&copy.title));
            app.global::<Shell>()
                .set_frame_warning_body(words(&copy.body));
            app.global::<Shell>()
                .set_frame_warning_secondary_label(optional_words(
                    app,
                    copy.secondary_label().as_ref(),
                ));
            app.global::<Shell>()
                .set_frame_warning_tertiary_label(optional_words(
                    app,
                    copy.tertiary_label().as_ref(),
                ));
            app.global::<Shell>()
                .set_frame_warning_info(optional_words(app, copy.info.as_ref()));
            app.global::<Shell>()
                .set_frame_warning_confirm_label(words(&copy.confirm_label));
            let tooltip = |key| crate::texts::button_tooltip(app, key);
            app.global::<Shell>()
                .set_frame_warning_confirm_tooltip(tooltip(Some(copy.confirm_label.key)));
            app.global::<Shell>()
                .set_frame_warning_secondary_tooltip(tooltip(
                    copy.secondary_label().map(|label| label.key),
                ));
            app.global::<Shell>()
                .set_frame_warning_tertiary_tooltip(tooltip(
                    copy.tertiary_label().map(|label| label.key),
                ));
        }
        None => app.global::<Shell>().set_frame_warning_open(false),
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
    app.global::<Shell>()
        .set_checkpoints_folded(controller.checkpoints_folded());
    app.global::<Shell>()
        .set_checkpoint_export_enabled(controller.export_enabled());
    app.global::<Shell>()
        .set_can_save_checkpoint(controller.brush_toolbar_view().can_save_checkpoint);
    let panel = controller.checkpoints_panel();
    app.global::<Shell>()
        .set_checkpoint_count(i32::try_from(panel.row_count).unwrap_or(i32::MAX));
    let flash = controller.take_checkpoint_flash();
    // The fresh mark is part of a row's key: a row that loses it to a newer
    // row gets a new delegate, so its tint stops as the new row's starts.
    let rows: Vec<_> = panel
        .entries
        .iter()
        .map(|entry| {
            let label = entry
                .separator_label
                .as_ref()
                .map(|label| crate::texts::render(app, label));
            let id = entry.id.clone().or_else(|| label.clone());
            let key = (id, entry.fresh);
            let row = GeneratedCheckpointEntry {
                kind: if label.is_some() {
                    "separator".into()
                } else {
                    "row".into()
                },
                label: label.unwrap_or_default().into(),
                algorithm: crate::texts::render(app, &entry.algorithm).into(),
                time_text: entry.time_text.clone().into(),
                top: entry.top,
                selected: entry.selected,
                flash: flash.is_some() && entry.fresh == flash,
                deletable: panel.row_count > 1,
                chip: entry.colour.map_or_else(Default::default, |[r, g, b]| {
                    slint::Color::from_rgb_u8(r, g, b)
                }),
            };
            (key, row)
        })
        .collect();
    let updates = sync_keyed_rows(app.global::<Shell>().get_checkpoint_rows(), rows, |model| {
        app.global::<Shell>().set_checkpoint_rows(model)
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
    app.global::<Shell>()
        .set_checkpoint_sticky(sticky.map_or_else(CheckpointStickyView::default, |entry| {
            CheckpointStickyView {
                label: entry
                    .separator_label
                    .as_ref()
                    .map(|label| crate::texts::render(app, label))
                    .unwrap_or_default()
                    .into(),
                y: entry.next_separator_top.map_or(0.0, |next| {
                    (next - scroll_y - crate::checkpoints::SEPARATOR_HEIGHT).min(0.0)
                }),
                shown: true,
            }
        }));
    app.global::<Shell>()
        .set_checkpoint_content_height(panel.content_height);
    app.global::<Shell>()
        .set_checkpoint_scroll_y(panel.scroll_y);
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
            label: word(app, chip.label),
            icon: chip.icon.map(function_icon).unwrap_or_default(),
            show_dot: chip.dot_diameter.is_some(),
            dot_diameter: chip.dot_diameter.unwrap_or_default(),
            dot_color: chip
                .dot_color
                .map_or_else(slint::Color::default, |[r, g, b]| {
                    slint::Color::from_rgb_u8(r, g, b)
                }),
            value_text: match (chip.value_choice, chip.value_text) {
                (Some((setting, variant)), Some(english)) => texts::choice_label(
                    app,
                    &param_texts::function(&chip.id.to_string()),
                    setting,
                    &variant,
                    &english,
                ),
                (_, english) => english.unwrap_or_default().into(),
            },
            active: chip.active,
            muted: chip.muted,
            open: chip.open,
            temporary: chip.temporary,
        })
        .collect();
    sync_rows(app.global::<Shell>().get_function_chips(), chips, |model| {
        app.global::<Shell>().set_function_chips(model)
    });
    push_function_flyout(app, controller);
    push_function_search(app, controller);
    let view = controller.brush_toolbar_view();
    app.global::<Shell>().set_can_undo(view.can_undo);
    app.global::<Shell>().set_can_redo(view.can_redo);
    app.global::<Shell>()
        .set_can_save_checkpoint(view.can_save_checkpoint);
    push_overlay_controls(app, controller);
}

/// Pushes the function search: whether it is available and open, its rows
/// grouped under upper-case headings, and the line shown when a query matches
/// nothing.
fn push_function_search(app: &AppWindow, controller: &AppController) {
    let available = controller.function_search_available();
    if app.global::<Shell>().get_function_search_available() != available {
        app.global::<Shell>()
            .set_function_search_available(available);
        push_input_map_view(app, controller);
    }
    app.global::<Shell>()
        .set_function_search_key_caps(caps_model(app, &controller.function_search_key_caps()));
    app.global::<Shell>()
        .set_function_search_open(controller.function_search_open());
    let groups = controller.function_search_groups();
    let query = controller.function_search_query().trim();
    let empty_text = if groups.is_empty() && !query.is_empty() {
        let no_match = Text::new(TextKey::FunctionSearchNoMatch).value(query);
        crate::texts::render(app, &no_match)
    } else {
        String::new()
    };
    app.global::<Shell>()
        .set_function_search_empty_text(empty_text.into());
    app.global::<Shell>().set_function_search_footer_text(
        crate::texts::render(app, &controller.function_search_footer()).into(),
    );
    let groups = groups
        .into_iter()
        .map(|group| SearchGroupView {
            label: word(app, group.label),
            rows: Rc::new(slint::VecModel::from(
                group
                    .rows
                    .into_iter()
                    .map(|row| SearchRowView {
                        id: row.id.to_string().into(),
                        label: word(app, row.label),
                        icon: row.icon.map(function_icon).unwrap_or_default(),
                        show_dot: row.dot_diameter.is_some(),
                        dot_diameter: row.dot_diameter.unwrap_or_default(),
                        key_caps: caps_model(app, &row.key_caps),
                        reason: row.reason.map(|key| word(app, key)).unwrap_or_default(),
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
    sync_rows(
        app.global::<Shell>().get_function_search_groups(),
        groups,
        |model| app.global::<Shell>().set_function_search_groups(model),
    );
}

/// Pushes the open function flyout. When none is open the last content stays,
/// for the flyout to fold back with. The rows go through `sync_rows` so a
/// slider being dragged keeps its element.
fn push_function_flyout(app: &AppWindow, controller: &AppController) {
    let flyout = controller.open_flyout();
    app.global::<Shell>()
        .set_function_flyout_open(flyout.is_some());
    let Some(flyout) = flyout else {
        return;
    };
    app.global::<Shell>()
        .set_flyout_title(word(app, flyout.title));
    app.global::<Shell>()
        .set_flyout_key_caps(caps_model(app, &flyout.key_caps));
    app.global::<Shell>()
        .set_flyout_how_to(flyout.how_to.map(|key| word(app, key)).unwrap_or_default());
    app.global::<Shell>()
        .set_flyout_notice_reason(flyout.notice.map(|key| word(app, key)).unwrap_or_default());
    app.global::<Shell>().set_flyout_locked(flyout.locked);
    let schema = flyout.schema;
    let rows = flyout
        .rows
        .into_iter()
        .map(|row| {
            let choices: Vec<slint::SharedString> = row
                .choices
                .iter()
                .zip(&row.choice_ids)
                .map(|(name, variant)| texts::choice_label(app, &schema, &row.id, variant, name))
                .collect();
            let chosen = row.choice_ids.iter().position(|v| *v == row.selected);
            let value_text = match chosen {
                Some(at) => choices[at].clone(),
                None => row.value_text.into(),
            };
            let choice_ids: Vec<slint::SharedString> =
                row.choice_ids.into_iter().map(Into::into).collect();
            GeneratedFlyoutRow {
                kind: row.kind.into(),
                label: texts::param_label(app, &schema, &row.id, &row.label),
                help: texts::param_help(app, &schema, &row.id, &row.help),
                id: row.id.into(),
                value_text,
                fraction: row.fraction,
                choices: slint::ModelRc::new(slint::VecModel::from(choices)),
                choice_ids: slint::ModelRc::new(slint::VecModel::from(choice_ids)),
                selected: row.selected.into(),
                on: row.on,
            }
        })
        .collect();
    sync_rows(app.global::<Shell>().get_flyout_rows(), rows, |model| {
        app.global::<Shell>().set_flyout_rows(model)
    });
}

/// Pushes the bottom bar's overlay controls: mode, state, opacity readout and
/// whether the active tab has a fuse to draw over.
fn push_overlay_controls(app: &AppWindow, controller: &AppController) {
    let overlay = controller.overlay_view();
    app.global::<Shell>()
        .set_overlay_mode_label(word(app, overlay.mode.label()));
    app.global::<Shell>()
        .set_overlay_mode_id(overlay.mode.id().into());
    app.global::<Shell>()
        .set_overlay_mode_menu_open(overlay.menu_open);
    sync_rows(
        app.global::<Shell>().get_overlay_mode_choices(),
        OverlayMode::ALL
            .map(|mode| word(app, mode.label()))
            .to_vec(),
        |model| app.global::<Shell>().set_overlay_mode_choices(model),
    );
    sync_rows(
        app.global::<Shell>().get_overlay_mode_ids(),
        OverlayMode::ALL
            .map(|mode| slint::SharedString::from(mode.id()))
            .to_vec(),
        |model| app.global::<Shell>().set_overlay_mode_ids(model),
    );
    app.global::<Shell>()
        .set_overlay_available(controller.overlay_available());
    app.global::<Shell>().set_overlay_on(overlay.on);
    app.global::<Shell>().set_overlay_fraction(overlay.opacity);
    app.global::<Shell>()
        .set_overlay_text(format!("{:.0}%", overlay.opacity * 100.0).into());
}

/// Repaints the window when `changed`, with no controller lock held.
fn repaint_if(ctx: &Context, changed: bool) {
    if changed && let Some(app) = ctx.app.upgrade() {
        repaint(&app, &ctx.controller, &ctx.canvas);
    }
}

/// Stamps the repaint that turns the pipette cursor on or off in the trace.
fn stamp_cursor_picking(shown: bool, now: bool) {
    if shown != now {
        let _scope =
            measurement_scope_with_fields("gui_cursor_picking", u64::from(now), 0, 1, 0, false, 0);
    }
}

/// Pushes the brush cursor overlay's own view -- every repaint, since its
/// extent also depends on the active tab's current zoom, which
/// [`push_editor_toolbar`]'s own `EditorChanged` trigger does not cover.
fn push_brush_cursor(app: &AppWindow, controller: &AppController) {
    let shown = app.global::<Shell>().get_cursor_picking();
    let Some(view) = controller.brush_cursor_view() else {
        stamp_cursor_picking(shown, false);
        app.global::<Shell>().set_cursor_extent(0.0);
        app.global::<Shell>().set_cursor_visible(false);
        return;
    };
    stamp_cursor_picking(shown, view.picking);
    app.global::<Shell>().set_cursor_extent(view.extent);
    app.global::<Shell>()
        .set_cursor_ring_commands(view.ring_commands.into());
    app.global::<Shell>()
        .set_cursor_core_commands(view.core_commands.into());
    app.global::<Shell>().set_cursor_picking(view.picking);
    app.global::<Shell>()
        .set_cursor_mode_tag(view.mode_tag.into());
    app.global::<Shell>().set_cursor_tag_origin(view.tag_origin);
    app.global::<Shell>()
        .set_cursor_checkpoint_source(view.checkpoint_colour.is_some());
    app.global::<Shell>()
        .set_cursor_pick_color(slint::Color::from_rgb_u8(
            view.pick_color[0],
            view.pick_color[1],
            view.pick_color[2],
        ));
    app.global::<Shell>()
        .set_cursor_visible(cursor_hovered(app));
    app.global::<Shell>()
        .set_cursor_frame_x(view.frame_position.0);
    app.global::<Shell>()
        .set_cursor_frame_y(view.frame_position.1);
    app.global::<Shell>()
        .set_cursor_composite_x(view.composite_position.0);
    app.global::<Shell>()
        .set_cursor_composite_y(view.composite_position.1);
}

/// Opens the Keep/Discard dialog while the active tab holds a parked run,
/// naming its unaligned frames; closes it otherwise.
fn push_divergence(app: &AppWindow, controller: &AppController) {
    match controller.pending_divergence() {
        Some(names) => {
            app.global::<Shell>().set_divergence_body(
                crate::texts::render(app, &job::divergence_body(names)).into(),
            );
            app.global::<Shell>().set_divergence_open(true);
        }
        None => app.global::<Shell>().set_divergence_open(false),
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

/// Pushes the Live stack tab's settings, its Next run rows and the toolbar's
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
            label: texts::param_label(app, param_texts::CAPTURE_SEQUENCER, id, &field.label),
            text: field.text.as_str().into(),
            error: optional_words(app, field.error.as_ref()),
        })
        .collect();
    let summary: Vec<RunSummaryRow> = view
        .summary
        .iter()
        .map(|(label, value)| RunSummaryRow {
            label: texts::render(app, label).into(),
            value: texts::render(app, value).into(),
            ..RunSummaryRow::default()
        })
        .collect();
    app.global::<Shell>().set_live_info(LiveInfo {
        position: view.info.position.as_str().into(),
        chip: optional_words(app, view.info.chip.as_ref()),
        connected: view.info.connected,
        frames: view.info.frames.as_str().into(),
        duration: view.info.duration.as_str().into(),
        depth_range: view.info.depth_range.as_str().into(),
        plan_error: optional_words(app, view.info.plan_error.as_ref()),
    });
    // The rows are updated in place: a fresh model would drop the focused field.
    let shown = app.global::<Shell>().get_live_settings();
    app.global::<Shell>().set_live_settings(LiveSettings {
        start: range(&view.start),
        end: range(&view.end),
        step: range(&view.step),
        step_caption: optional_words(app, view.step_caption.as_ref()),
        find_range: LiveFindRange {
            available: view.find_range.available,
            refusal: optional_words(app, view.find_range.refusal.as_ref()),
            open: view.find_range.open,
            state: view.find_range.state.into(),
            from: range(&view.find_range.from),
            to: range(&view.find_range.to),
            step: range(&view.find_range.step),
            search_enabled: view.find_range.search_enabled,
            swept: optional_words(app, view.find_range.swept.as_ref()),
            fraction: view.find_range.fraction,
            subject: optional_words(app, view.find_range.subject.as_ref()),
            proposal: view.find_range.proposal.as_str().into(),
            error: optional_words(app, view.find_range.error.as_ref()),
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
                            label: texts::param_label(
                                app,
                                param_texts::CAPTURE_SECOND_AXIS,
                                &f.id,
                                &f.label,
                            ),
                            text: f.text.as_str().into(),
                            invalid: f.invalid,
                        })
                };
                LiveTurntable {
                    shown: true,
                    caption: texts::render(app, &t.caption).into(),
                    unit: t.unit.as_str().into(),
                    start: field(0),
                    step: field(1),
                    count: field(2),
                    stacks_at: t.stacks_at.as_str().into(),
                    error: optional_words(app, t.error.as_ref()),
                }
            }),
        timing: synced(shown.timing, timing),
        reshoot_label: texts::param_label(
            app,
            param_texts::CAPTURE_RESHOOT,
            &RESHOOT_PARAMS[0].id,
            &view.reshoot_label,
        ),
        reshoot_text: view.reshoot_passes.to_string().into(),
        reshoot_can_decrement: view.reshoot_can_decrement,
        reshoot_can_increment: view.reshoot_can_increment,
        align_frames: view.align_frames,
        output_folder: view.output_folder.as_str().into(),
        output_folder_invalid: view.output_folder_refusal.is_some(),
        output_folder_note: if view.output_folder_missing {
            word(app, TextKey::CreatedAtStart)
        } else {
            slint::SharedString::new()
        },
        summary: synced(shown.summary, summary),
    });
}

/// Pushes the card of the running or ended capture.
fn push_live_run_card(app: &AppWindow, controller: &AppController) {
    let card = controller.live_run_card().unwrap_or_default();
    let shown = app.global::<Shell>().get_live_run_card();
    // A list with another number of rows starts at its first one.
    if card.rows.len() != shown.gaps.row_count() {
        app.global::<Shell>().set_live_run_gaps_viewport_y(0.0);
    }
    if card.positions.len() != shown.positions.row_count() {
        app.global::<Shell>().set_live_run_positions_viewport_y(0.0);
    }
    let words = |text: &Text| -> slint::SharedString { texts::render(app, text).into() };
    let paragraphs = |texts: Vec<Text>| -> Vec<RunSummaryLine> {
        let muted = |text: &Text| RunSummaryLine {
            text: words(text),
            muted: true,
        };
        texts.iter().map(muted).collect()
    };
    let rows: Vec<RunSummaryGap> = card
        .rows
        .into_iter()
        .map(|row| match row {
            CardRow::Heading(heading) | CardRow::Note(heading) => RunSummaryGap {
                heading: words(&heading),
                ..RunSummaryGap::default()
            },
            CardRow::Gap { flag, range } => RunSummaryGap {
                tag: gap_tag(flag),
                range: words(&range),
                ..RunSummaryGap::default()
            },
        })
        .collect();
    app.global::<Shell>().set_live_run_card(LiveRunCard {
        heading: optional_words(app, card.heading.as_ref()),
        status_icon: card.icon.into(),
        title: optional_words(app, card.title.as_ref()),
        quiet_title: card.progress,
        lines: synced(shown.lines, paragraphs(card.lines)),
        positions: synced(shown.positions, card.positions.iter().map(words).collect()),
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
    app.global::<Shell>()
        .set_live_next_run_shown(controller.live_next_run_shown());
    let list = controller.live_frame_list();
    // A shorter list is a new one: it starts at its top and follows its end.
    if list.rows.len() < app.global::<Shell>().get_live_frames().row_count() {
        app.global::<Shell>().set_live_frames_viewport_y(0.0);
        app.global::<Shell>().set_live_frames_at_end(true);
    }
    let color = |[red, green, blue]: [u8; 3]| slint::Color::from_rgb_u8(red, green, blue);
    let name_max = image_row_name_max_chars(SourcePresentation::List);
    let rows: Vec<GeneratedImageRow> = list
        .rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let name = texts::render(app, &row.name);
            GeneratedImageRow {
                kind: "frame".into(),
                index: index as i32,
                top: index as f32 * LIVE_ROW_HEIGHT,
                height: LIVE_ROW_HEIGHT,
                chip: color(row.color),
                name: truncate_tail(&name, name_max).into(),
                full_name: name.into(),
                time_text: row.rail.as_str().into(),
                warning: optional_words(app, row.warning.as_ref()),
                ..GeneratedImageRow::default()
            }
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
    app.global::<Shell>()
        .set_live_frames_content_height(rows.len() as f32 * LIVE_ROW_HEIGHT);
    app.global::<Shell>()
        .set_live_frames(synced(app.global::<Shell>().get_live_frames(), rows));
    app.global::<Shell>()
        .set_live_frame_flags(Rc::new(slint::VecModel::from(flags)).into());
    app.global::<Shell>()
        .set_live_frames_count(texts::render(app, &list.count).into());
    app.global::<Shell>()
        .set_live_frames_note(optional_words(app, list.note.as_ref()));
}

/// Pushes the Live stack tab's jog bar and the rail message beside it.
fn push_jog_bar(app: &AppWindow, controller: &AppController) {
    let view = controller.jog_bar_view();
    let (message, tone) = view.message();
    app.global::<Shell>()
        .set_rail_message(optional_words(app, message));
    app.global::<Shell>().set_rail_tone(tone.into());
    app.global::<Shell>().set_jog_bar(JogBarView {
        idle: view.idle,
        sweeping: view.sweeping,
        moving: view.moving,
        coarse_label: optional_words(app, view.coarse_label.as_ref()),
        fine_label: optional_words(app, view.fine_label.as_ref()),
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
    app.global::<Shell>().set_rig(RigView {
        dot: view.dot.into(),
        name: texts::render(app, &view.name).into(),
        status: texts::render(app, &view.status).into(),
        failed: view.failed,
        action: texts::render(app, &view.action).into(),
        action_enabled: view.action_enabled,
        menu_open: controller.rig_menu_open(),
        chosen: view.chosen,
        connected: view.connected,
        backend: view.backend.as_str().into(),
        error_title: texts::render(app, &view.error_title).into(),
        error_message: view.error_message.as_str().into(),
        profiles: Rc::new(slint::VecModel::from(profiles)).into(),
        test_enabled: view.test_enabled,
        can_create: view.can_create,
        locked: view.locked,
        driver_open: view.driver.is_some(),
        driver_path: view.driver.as_deref().unwrap_or_default().into(),
    });
    let test = controller.rig().shown_test();
    let steps: Vec<TestStepView> = test
        .map(crate::rig::TestRun::rows)
        .unwrap_or_default()
        .into_iter()
        .map(|row| TestStepView {
            state: row.state.into(),
            name: texts::render(app, &row.name).into(),
            detail: texts::render(app, &row.detail).into(),
        })
        .collect();
    app.global::<Shell>().set_rig_test(RigTestView {
        open: test.is_some(),
        running: test.is_some_and(crate::rig::TestRun::running),
        steps: Rc::new(slint::VecModel::from(steps)).into(),
        outcome: test
            .map(|test| texts::render(app, &test.verdict()))
            .unwrap_or_default()
            .into(),
        outcome_tone: test.map_or("", crate::rig::TestRun::outcome_tone).into(),
        refusal: test
            .and_then(|t| t.refusal.as_deref())
            .unwrap_or_default()
            .into(),
    });
    app.global::<Shell>()
        .set_test_close_open(controller.test_close_open());
    push_rig_editor(app, controller, &view);
}

/// Pushes what the Live stack panes hold: which has a picture, why no preview
/// runs, and where the composite's picture ends.
fn push_live_panes(app: &AppWindow, controller: &AppController) {
    let draw = controller.plane_draw();
    app.global::<Shell>().set_live_frame_ready(
        controller.live_frame().is_some() && controller.frame_draw().is_some(),
    );
    app.global::<Shell>()
        .set_live_composite_ready(controller.live_planes().is_some());
    app.global::<Shell>()
        .set_live_preview_reason(optional_words(
            app,
            controller.live_preview_reason().as_ref(),
        ));
    app.global::<Shell>()
        .set_live_preview_stopped(controller.live_preview_stopped());
    app.global::<Shell>()
        .set_live_preview_aligned(controller.live_preview_aligned());
    COMPARISON_WINDOW.with(|slot| {
        if let Some(window) = slot.borrow().as_ref() {
            window.set_live_preview_reason(app.global::<Shell>().get_live_preview_reason());
        }
    });
    app.global::<Shell>()
        .set_live_image_bottom(draw.map_or(0.0, |draw| draw.crop.1 + draw.crop.3));
    push_gap_marks(app, &controller.live_gap_marks());
}

/// Sets `marks` on both windows; each shows them while it holds the Composite.
fn push_gap_marks(app: &AppWindow, marks: &live_stack::GapMarks) {
    let words: Vec<slint::SharedString> = marks
        .labels
        .iter()
        .map(|label| texts::render(app, &label.words).into())
        .collect();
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
                .zip(&words)
                .map(|(label, text)| $($module)::+::GapLabelMark {
                    anchor: cell(&label.anchor),
                    top: label.top,
                    number: label.number.to_string().into(),
                    text: text.clone(),
                })
                .collect();
            $window.set_live_gap_cells(Rc::new(slint::VecModel::from(cells)).into());
            $window.set_live_gap_labels(Rc::new(slint::VecModel::from(labels)).into());
        }};
    }
    set!(app.global::<Shell>(), focusforge_ui);
    COMPARISON_WINDOW.with(|slot| {
        if let Some(window) = slot.borrow().as_ref() {
            set!(window, comparison);
        }
    });
}

/// Pushes the Rig settings overlay over the chosen profile's connection.
fn push_rig_editor(app: &AppWindow, controller: &AppController, rig: &crate::rig::RigHeaderView) {
    app.global::<Shell>()
        .set_start_capture_reason(optional_words(
            app,
            controller.start_capture_reason().as_ref(),
        ));
    push_device_choice(app, controller);
    let Some(editor) = controller.rig().editor() else {
        app.global::<Shell>()
            .set_rig_editor(RigEditorView::default());
        return;
    };
    let model = |items: Vec<slint::SharedString>| -> slint::ModelRc<slint::SharedString> {
        Rc::new(slint::VecModel::from(items)).into()
    };
    let word = |text: &Text| slint::SharedString::from(texts::render(app, text));
    let keyed = |key| word(&Text::new(key));
    // The rows are updated in place: a fresh model would drop the focused field.
    let shown = app.global::<Shell>().get_rig_editor();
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
                        slint::SharedString::new()
                    } else {
                        word(&editor.heading(column, field.group))
                    };
                    group = Some(field.group);
                    let schema = editor.schema_of(column, field);
                    let english = field.english_label();
                    let (label, unit) = split_unit(
                        &texts::param_label(app, &schema, field.id(), english),
                        english,
                    );
                    let segments = field.segments();
                    let session = controller.rig();
                    let auto = field.auto() == Some(true);
                    let searching = session.device_searching(column, field.id());
                    let (note, note_failed) = session
                        .device_line(column, field.id())
                        .map(|(note, failed)| (word(&note), failed))
                        .unwrap_or_default();
                    RigFieldView {
                        id: field.id().into(),
                        heading,
                        label: label.into(),
                        unit: unit.into(),
                        text: if auto {
                            word(&field.automatic_text())
                        } else {
                            field.text.as_str().into()
                        },
                        error: optional_words(app, field.error.as_ref()),
                        required: field.required(),
                        control: match field.control() {
                            Control::Segmented => "enum",
                            Control::Toggle => "toggle",
                            Control::Field => "field",
                        }
                        .into(),
                        selected: field.text.as_str().into(),
                        segments: model(
                            segments
                                .iter()
                                .map(|(id, english)| {
                                    texts::choice_label(app, &schema, field.id(), id, english)
                                })
                                .collect(),
                        ),
                        segment_ids: model(
                            segments.iter().map(|(id, _)| id.as_str().into()).collect(),
                        ),
                        on: field.text == "true",
                        removable: field.removable,
                        folder: field.folder(),
                        has_auto: field.auto().is_some(),
                        auto,
                        note,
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
                title: keyed(match column {
                    Column::Rail => TextKey::Rail,
                    Column::Trigger => TextKey::Trigger,
                    Column::Frames => TextKey::RigEditorFrames,
                }),
                number: (i + 1).to_string().into(),
                badge: match (enabled, missing) {
                    (false, _) => "waiting",
                    (true, true) => "missing",
                    (true, false) => "filled",
                }
                .into(),
                enabled,
                kind: editor.kind(column).unwrap_or_default().into(),
                kind_label: word(&editor.kind_name(column)),
                placeholder: if column == Column::Rail && editor.kind(column).is_none() {
                    keyed(TextKey::RigChooseRail)
                } else {
                    "".into()
                },
                choices: model(kinds.iter().map(|(_, name)| word(name)).collect()),
                choice_ids: model(kinds.iter().map(|(id, _)| id.as_str().into()).collect()),
                error: optional_words(app, editor.kind_error(column)),
                linked_note: if column == Column::Frames && editor.linked() {
                    keyed(TextKey::RigSameAsTrigger)
                } else {
                    "".into()
                },
                hint: match (enabled, column) {
                    (true, _) | (false, Column::Rail) => "".into(),
                    (false, Column::Trigger) => keyed(TextKey::RigTriggerHint),
                    (false, Column::Frames) => keyed(TextKey::RigFramesHint),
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
        (Some(error), ..) => (word(&error), true),
        (None, Some(refusal), _) => (word(&refusal), false),
        (None, None, fill_in) => (optional_words(app, fill_in.as_ref()), false),
    };
    app.global::<Shell>().set_rig_editor(RigEditorView {
        open: true,
        new: editor.is_new(),
        title: keyed(if editor.is_new() {
            TextKey::RigNewProfile
        } else {
            TextKey::RigEditProfile
        }),
        name: editor.name.as_str().into(),
        name_error: optional_words(app, editor.name_error.as_ref()),
        test_enabled: rig.test_enabled,
        columns: synced(shown.columns, columns),
        open_menu: controller.rig_settings_menu().into(),
        can_save: controller.rig().editor_can_save(),
        delete_enabled: !rig.locked,
        footer,
        footer_failed,
        delete_asked: controller.rig_delete_asked(),
    });
}

/// The title, key and note columns of a pick-a-row dialog's `rows`.
fn columns(rows: &[(String, String, String)]) -> [slint::ModelRc<slint::SharedString>; 3] {
    let column = |pick: fn(&(String, String, String)) -> &String| {
        let cells: Vec<slint::SharedString> = rows.iter().map(|row| pick(row).into()).collect();
        slint::ModelRc::new(slint::VecModel::from(cells))
    };
    [
        column(|row| &row.0),
        column(|row| &row.1),
        column(|row| &row.2),
    ]
}

/// Pushes the "Choose a device" dialog over a pressed search's answer.
fn push_device_choice(app: &AppWindow, controller: &AppController) {
    let choice = controller.rig().device_choice();
    let rows: Vec<(String, String, String)> = choice
        .map(crate::rig::DeviceChoice::rows)
        .unwrap_or_default()
        .into_iter()
        .map(|(title, key, note)| (title, key, texts::render(app, &note)))
        .collect();
    let [titles, keys, notes] = columns(&rows);
    app.global::<Shell>().set_device_choice_titles(titles);
    app.global::<Shell>().set_device_choice_keys(keys);
    app.global::<Shell>().set_device_choice_notes(notes);
    app.global::<Shell>()
        .set_device_choice_selected(choice.map_or("", |choice| choice.selected.as_str()).into());
    app.global::<Shell>()
        .set_device_choice_open(choice.is_some());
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
                && let Some(app) = app_weak.upgrade()
                && let Some(canvas) = window_canvas()
            {
                show_live_preview(&app, &controller, &canvas);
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
    // Every parameter label and choice of `view` in the selected language. A
    // caption drops its unit after the lookup.
    let word_calculator = |app: &AppWindow, mut view: crate::calculator::CalculatorView| {
        for (field, key) in view.fields.iter_mut().zip(&view.field_params) {
            if let (Some(field), Some((schema, id))) = (field, key) {
                field.label = texts::param_label(app, schema, id, &field.label).into();
                field.help = texts::param_help(app, schema, id, &field.help).into();
            }
        }
        for ((shown, _), (schema, id)) in view.entered.iter_mut().zip(&view.entered_params) {
            *shown = crate::calculator::caption(&texts::param_label(app, schema, id, shown));
        }
        let schema = param_texts::STEP_PLAN;
        // With a lens, the first calculated cell is the aperture the plan
        // derives.
        if !view.objective
            && let Some((na, _)) = view.calculated.first_mut()
        {
            let english = texts::render(app, na);
            let worded = texts::param_label(app, schema, "na", &english);
            *na = Text::plain(crate::calculator::caption(&worded));
        }
        // The optics value is the first entered cell.
        if let Some((_, value)) = view.entered.first_mut() {
            *value = if view.objective {
                texts::render(app, &Text::new(TextKey::OpticsObjectiveValue))
            } else {
                texts::param_label(app, schema, "aperture", value).into()
            };
        }
        view.optics_help = texts::param_help(app, schema, "optics", &view.optics_help).into();
        for (name, variant) in view.optics_labels.iter_mut().zip(&view.optics_ids) {
            *name = texts::choice_label(app, schema, "optics", variant, name).into();
        }
        view
    };
    // Opening emits `CalculatorChanged`, which pushes the whole view, so a
    // closed calculator needs nothing beyond its open flag.
    let open = controller.calculator_open();
    app.global::<Shell>().set_calculator_open(open);
    app.global::<Shell>()
        .set_start_capture_reason(optional_words(
            app,
            controller.start_capture_reason().as_ref(),
        ));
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
    let view = word_calculator(app, controller.calculator_view());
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
                help: field.help.into(),
                text: field.text.into(),
                error: optional_words(app, field.error.as_ref()),
                shown: true,
            },
            None => CalculatorFieldView::default(),
        })
        .collect();
    app.global::<Shell>()
        .set_calculator_objective(view.objective);
    let labels: Vec<slint::SharedString> = view.optics_labels.into_iter().map(Into::into).collect();
    let ids: Vec<slint::SharedString> = view.optics_ids.into_iter().map(Into::into).collect();
    let updates = sync_rows(
        app.global::<Shell>().get_calculator_optics_labels(),
        labels,
        |model| app.global::<Shell>().set_calculator_optics_labels(model),
    ) + sync_rows(
        app.global::<Shell>().get_calculator_optics_ids(),
        ids,
        |model| app.global::<Shell>().set_calculator_optics_ids(model),
    ) + sync_rows(
        app.global::<Shell>().get_calculator_fields(),
        fields,
        |model| app.global::<Shell>().set_calculator_fields(model),
    ) + sync_rows(
        app.global::<Shell>().get_calculator_entered(),
        cells(view.entered),
        |model| app.global::<Shell>().set_calculator_entered(model),
    ) + sync_rows(
        app.global::<Shell>().get_calculator_calculated(),
        cells(
            view.calculated
                .into_iter()
                .map(|(caption, value)| (crate::texts::render(app, &caption), value))
                .collect(),
        ),
        |model| app.global::<Shell>().set_calculator_calculated(model),
    );
    record_timing(TimingCounter::RowUpdates, updates as u64);
    app.global::<Shell>()
        .set_calculator_optics_selected(view.optics_selected.into());
    app.global::<Shell>()
        .set_calculator_optics_help(view.optics_help.into());
    app.global::<Shell>().set_calculator_step(view.step.into());
    app.global::<Shell>()
        .set_calculator_depth_of_field(view.depth_of_field.into());
    app.global::<Shell>()
        .set_calculator_frames(view.frames.into());
    app.global::<Shell>()
        .set_calculator_duration(view.duration.into());
    app.global::<Shell>()
        .set_calculator_planes(i32::try_from(view.planes).unwrap_or(i32::MAX));
    app.global::<Shell>().set_calculator_overlap(view.overlap);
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
    app.global::<Shell>()
        .set_analytics_open(controller.analytics_open());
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
                tooltip: segment
                    .tooltip
                    .each_ref()
                    .map(|line| crate::texts::render(app, line))
                    .join("\n")
                    .into(),
            })
            .collect()
    };
    let boundary_tooltips = |rows: &[crate::analytics::AnalyticsRow]| -> Vec<slint::SharedString> {
        rows.iter()
            .enumerate()
            .map(|(i, row)| {
                let name = truncate_tail(&row.name, ANALYTICS_NAME_MAX_CHARS);
                let text = Text::new(TextKey::AnalyticsImage)
                    .value((i + 1).to_string())
                    .value(name);
                crate::texts::render(app, &text).into()
            })
            .collect()
    };
    let mut proposal = String::new();
    let (state, rows, segments, tooltips, error) = match controller.analytics_view() {
        AnalyticsView::Waiting => ("waiting", Vec::new(), Vec::new(), Vec::new(), ""),
        AnalyticsView::NoSweep => ("no-sweep", Vec::new(), Vec::new(), Vec::new(), ""),
        AnalyticsView::Capture(rows, line) => {
            proposal = crate::texts::render(app, line);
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
    app.global::<Shell>().set_analytics_state(state.into());
    app.global::<Shell>().set_analytics_error(error.into());
    app.global::<Shell>()
        .set_analytics_proposal(proposal.into());
    sync_rows(app.global::<Shell>().get_analytics_rows(), rows, |model| {
        app.global::<Shell>().set_analytics_rows(model);
    });
    sync_rows(
        app.global::<Shell>().get_analytics_segments(),
        segments,
        |model| {
            app.global::<Shell>().set_analytics_segments(model);
        },
    );
    sync_rows(
        app.global::<Shell>().get_analytics_boundary_tooltips(),
        tooltips,
        |model| {
            app.global::<Shell>().set_analytics_boundary_tooltips(model);
        },
    );
    push_analytics_selection(app, controller);
}

/// Pushes the frame the Analytics overlay marks, `-1` for none, without
/// touching its rows or segments.
fn push_analytics_selection(app: &AppWindow, controller: &AppController) {
    let selected = controller
        .analytics_selected_frame()
        .map_or(-1, |index| i32::try_from(index).unwrap_or(i32::MAX));
    app.global::<Shell>().set_analytics_selected_frame(selected);
}

/// Pushes the projects overlay's whole state -- the one place
/// `ShellEvent::OverlayChanged` is performed. A closed overlay publishes
/// only that it is closed; opening it pushes again. Cards and Recent rows
/// go through `sync_rows`, and each picture keeps its handle until its
/// thumbnail is replaced or its card leaves.
pub fn push_projects_overlay(app: &AppWindow, controller: &AppController) {
    let _scope = measurement_scope("gui_projects_overlay");
    let open = controller.projects_overlay_open();
    app.global::<Shell>().set_projects_overlay_open(open);
    if !open {
        return;
    }
    app.global::<Shell>()
        .set_projects_save_enabled(controller.save_enabled());
    app.global::<Shell>()
        .set_gallery_heading(texts::render(app, &controller.gallery_heading()).into());
    app.global::<Shell>()
        .set_gallery_count_text(controller.gallery_count_text().into());
    app.global::<Shell>()
        .set_gallery_note(optional_words(app, controller.gallery_note().as_ref()));
    app.global::<Shell>()
        .set_gallery_notice(optional_words(app, controller.split_notice()));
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
                meta_text: texts::render_line(app, &c.meta_text).into(),
                badge_text: c.badge.into(),
                badge_unsure: c.unsure,
                time_span: c.time_span.into(),
                headline: optional_words(app, c.headline.as_ref()),
                stage: optional_words(app, c.stage.as_ref()),
                reason: optional_words(app, c.reason.as_ref()),
                action_label: optional_words(app, c.action_label.as_ref()),
                has_picture: c.picture.is_some(),
                picture,
                x: c.x,
                y: c.y,
            }
        })
        .collect();
    PICTURES.set(pictures);
    let updates = sync_rows(app.global::<Shell>().get_project_cards(), cards, |model| {
        app.global::<Shell>().set_project_cards(model)
    });
    record_timing(TimingCounter::RowUpdates, updates as u64);
    app.global::<Shell>()
        .set_gallery_content_height(controller.gallery_content_height_px());
    app.global::<Shell>()
        .set_gallery_scroll_y(controller.gallery_scroll_y());
    let card_index = |card: Option<usize>| card.map_or(-1, |i| i as i32);
    app.global::<Shell>()
        .set_gallery_dragged_card(card_index(controller.dragged_card()));
    app.global::<Shell>()
        .set_gallery_drop_target(card_index(controller.drop_target()));
    let (x, y) = controller.card_drag_offset();
    app.global::<Shell>().set_gallery_drag_offset_x(x);
    app.global::<Shell>().set_gallery_drag_offset_y(y);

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
            date_text: crate::texts::render(app, &r.date_text).into(),
        })
        .collect();
    let updates = sync_rows(app.global::<Shell>().get_recent_rows(), recent, |model| {
        app.global::<Shell>().set_recent_rows(model)
    });
    record_timing(TimingCounter::RowUpdates, updates as u64);
}

/// Pushes a raised [`GroupingQuestion`] into `app`'s dialog properties.
fn push_question(app: &AppWindow, question: &GroupingQuestion) {
    app.global::<Shell>().set_question_open(true);
    let body = grouping_body(&question.stack_sizes, &question.kinds)
        .map(|line| crate::texts::render(app, &line))
        .join("\n");
    app.global::<Shell>().set_question_body(body.into());
    app.global::<Shell>()
        .set_question_project_count(question.project_count as i32);
    app.global::<Shell>()
        .set_question_mixed_kinds(question.mixed_kinds);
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

/// One scroll or pinch event as winit delivered it.
#[derive(Debug, PartialEq)]
struct InputRecord {
    /// `scroll` or `pinch`.
    kind: &'static str,
    /// `line` or `pixel`; scroll only.
    form: Option<&'static str>,
    x: Option<f64>,
    y: Option<f64>,
    /// The magnification change; pinch only.
    delta: Option<f64>,
    phase: winit::event::TouchPhase,
    window: String,
    device: String,
    /// Monotonic time since the log was switched on.
    elapsed_ms: f64,
}

/// The start of the event log's clock when `value`, the content of
/// `FOCUSFORGE_INPUT_LOG`, switches it on: only `1` does.
fn input_log_start(value: Option<&OsStr>) -> Option<Instant> {
    value.filter(|v| *v == "1").map(|_| Instant::now())
}

/// How long after a delta only a trackpad sends an X11 scroll still belongs to
/// that swipe. Gaps inside one swipe reach 349 ms.
const X11_SWIPE_GAP: Duration = Duration::from_millis(500);

/// The share of Slint's scroll delta a trackpad scroll pans by; `None` for the
/// wheel. Under X11 both devices send lines, a wheel in multiples of 1/8 and a
/// trackpad in finer values; `swipe` holds the time of the last of those.
// ponytail: a wheel with steps finer than 1/8 line would pan; one
// high-resolution mouse is measured.
fn trackpad_pan_scale(
    delta: &winit::event::MouseScrollDelta,
    macos: bool,
    x11: bool,
    swipe: &mut Option<Instant>,
    now: Instant,
) -> Option<f32> {
    use winit::event::MouseScrollDelta::{LineDelta, PixelDelta};
    match delta {
        PixelDelta(_) => macos.then_some(1.0),
        LineDelta(x, y) if x11 => {
            if x % 0.125 != 0.0 || y % 0.125 != 0.0 {
                *swipe = Some(now);
            }
            // A line is 10 px of finger travel, and Slint makes 60 px of it.
            swipe
                .is_some_and(|at| now.duration_since(at) < X11_SWIPE_GAP)
                .then_some(1.0 / 6.0)
        }
        LineDelta(..) => None,
    }
}

/// The record of `event`; `None` while the log is off (`started` is `None`)
/// and for every event that is neither a scroll nor a pinch.
fn input_record(
    started: Option<Instant>,
    window: WindowId,
    event: &winit::event::WindowEvent,
) -> Option<InputRecord> {
    use winit::event::{MouseScrollDelta, WindowEvent};

    let started = started?;
    let (kind, form, x, y, delta, phase, device_id) = match event {
        WindowEvent::MouseWheel {
            device_id,
            delta,
            phase,
        } => {
            let (form, x, y) = match delta {
                MouseScrollDelta::LineDelta(x, y) => ("line", f64::from(*x), f64::from(*y)),
                MouseScrollDelta::PixelDelta(position) => ("pixel", position.x, position.y),
            };
            (
                "scroll",
                Some(form),
                Some(x),
                Some(y),
                None,
                phase,
                device_id,
            )
        }
        WindowEvent::PinchGesture {
            device_id,
            delta,
            phase,
        } => ("pinch", None, None, None, Some(*delta), phase, device_id),
        _ => return None,
    };
    Some(InputRecord {
        kind,
        form,
        x,
        y,
        delta,
        phase: *phase,
        window: format!("{window:?}"),
        device: format!("{device_id:?}"),
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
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
///
/// With `FOCUSFORGE_INPUT_LOG=1` it also writes every window's scroll and pinch
/// events to the log, as winit delivers them.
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
    /// Since when scroll and pinch events are logged; `None` while off.
    input_log: Option<Instant>,
    /// The last X11 scroll delta that only a trackpad sends.
    x11_swipe: Option<Instant>,
    /// The connection pinches are read on, opened when the pointer first
    /// enters a window under X11; `Some(None)` when the display gives none.
    #[cfg(target_os = "linux")]
    pinches: std::cell::OnceCell<Option<Arc<x11rb::rust_connection::RustConnection>>>,
    /// The precision touchpad of each window the pointer has entered.
    #[cfg(windows)]
    touchpads: std::collections::HashMap<u64, Option<Rc<Touchpad>>>,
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
            input_log: input_log_start(std::env::var_os("FOCUSFORGE_INPUT_LOG").as_deref()),
            x11_swipe: None,
            #[cfg(target_os = "linux")]
            pinches: Default::default(),
            #[cfg(windows)]
            touchpads: Default::default(),
        }
    }

    /// Asks the X server for the pinches over the window `window_id` names.
    /// Without them there is no pinch and nothing else changes.
    #[cfg(target_os = "linux")]
    fn select_pinches(&self, window_id: WindowId) {
        let Some(app) = self.app_handle.borrow().clone() else {
            return;
        };
        let connection = self.pinches.get_or_init(|| {
            x11_pinch::listen(move |waiting| {
                let waiting = waiting.clone();
                // Fails only once the event loop is gone.
                app.upgrade_in_event_loop(move |app| {
                    for pinch in x11_pinch::take(&waiting) {
                        deliver_pinch(&app, pinch);
                    }
                })
                .ok();
            })
            .inspect_err(|reason| tracing::debug!("no trackpad pinch: {reason}"))
            .ok()
        });
        if let Some(connection) = connection {
            let window = u32::try_from(u64::from(window_id)).expect("an X11 window id is 32 bits");
            // Fails only on a lost connection, which the reader reports.
            x11_pinch::select(connection, window).ok();
        }
    }

    /// Reads the precision touchpad over the window `window_id` names. Without
    /// it the touchpad stays a wheel and nothing else changes.
    #[cfg(windows)]
    fn attach_touchpad(&mut self, window_id: WindowId) {
        let Some(app) = self.app_handle.borrow().clone() else {
            return;
        };
        let window = u64::from(window_id);
        // A failed setup stays recorded, so it is tried and logged once.
        self.touchpads.entry(window).or_insert_with(|| {
            Touchpad::set_up(window, app)
                .inspect_err(|reason| tracing::debug!("no touchpad gestures: {reason}"))
                .ok()
        });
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
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] event_loop: &ActiveEventLoop,
        window_id: WindowId,
        winit_window: Option<&winit::window::Window>,
        _slint_window: Option<&slint::Window>,
        event: &winit::event::WindowEvent,
    ) -> EventResult {
        use winit::event::WindowEvent;
        if let Some(record) = input_record(self.input_log, window_id, event) {
            tracing::info!(
                target: "focusforge_gui::input_log",
                kind = record.kind,
                form = record.form,
                x = record.x,
                y = record.y,
                delta = record.delta,
                phase = ?record.phase,
                window = %record.window,
                device = %record.device,
                elapsed_ms = record.elapsed_ms,
                "input event"
            );
        }
        // A pinch needs the pointer over its window, so entering one is
        // early enough to ask for them.
        #[cfg(target_os = "linux")]
        if matches!(event, WindowEvent::CursorEntered { .. }) && event_loop.is_x11() {
            self.select_pinches(window_id);
        }
        #[cfg(windows)]
        match event {
            WindowEvent::CursorEntered { .. } => self.attach_touchpad(window_id),
            WindowEvent::Destroyed => {
                self.touchpads.remove(&window_id.into());
            }
            _ => {}
        }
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
            WindowEvent::CursorMoved { .. } => {
                stamp_pointer(&mut self.last_pointer_stamp, Instant::now(), true);
                None
            }
            WindowEvent::MouseWheel { delta, .. } => {
                stamp_pointer(&mut self.last_pointer_stamp, Instant::now(), true);
                // Slint hands `delta` on without its form, so the source is
                // told to the controller before Slint dispatches it.
                #[cfg(target_os = "linux")]
                let x11 = event_loop.is_x11();
                #[cfg(not(target_os = "linux"))]
                let x11 = false;
                let pan_scale = trackpad_pan_scale(
                    delta,
                    cfg!(target_os = "macos"),
                    x11,
                    &mut self.x11_swipe,
                    Instant::now(),
                );
                self.controller
                    .lock()
                    .unwrap()
                    .set_scroll_from_trackpad(pan_scale);
                None
            }
            WindowEvent::CursorEntered { .. } | WindowEvent::MouseInput { .. } => {
                stamp_pointer(&mut self.last_pointer_stamp, Instant::now(), false);
                None
            }
            // Slint's gesture handler ends a running pinch with a rotation's
            // end, and nothing here rotates.
            WindowEvent::RotationGesture { .. } => return EventResult::PreventDefault,
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
                None
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => {
                if !event.repeat
                    && matches!(
                        event.logical_key,
                        winit::keyboard::Key::Named(winit::keyboard::NamedKey::Alt)
                    )
                {
                    let _scope = measurement_scope_with_fields(
                        "gui_key_alt",
                        u64::from(event.state.is_pressed()),
                        0,
                        1,
                        0,
                        false,
                        0,
                    );
                }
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

    /// Releases the touchpads while the windows and the thread's services are
    /// still up.
    #[cfg(windows)]
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) -> EventResult {
        self.touchpads.clear();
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

/// Opens `request`'s dialog, worded in `app`'s language. `false`, and nothing
/// opens, without a window or while another dialog is open.
fn open_dialog(
    app: &slint::Weak<AppWindow>,
    request: DialogRequest,
    answer: impl FnOnce(DialogAnswer) + 'static,
) -> bool {
    let Some(app) = app.upgrade() else {
        return false;
    };
    let words = texts::render_dialog(&app, &request);
    picker::request(request, words, answer)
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
    open_dialog(&app_weak.clone(), request, move |answer| {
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
    app: &slint::Weak<AppWindow>,
    locate: impl FnOnce(&mut AppController, PathBuf) + 'static,
) {
    let controller = controller.clone();
    open_dialog(app, DialogRequest::Entry, move |answer| {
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
fn ask_save(
    app: &slint::Weak<AppWindow>,
    ask: SaveAsk,
    then: impl FnOnce(u64, Option<PathBuf>) + 'static,
) {
    match ask {
        SaveAsk::Write(id, path) => then(id, Some(path)),
        SaveAsk::Ask(id, proposed) => {
            open_dialog(app, DialogRequest::SaveProject(proposed), move |answer| {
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
    let window = app_weak.clone();
    let finish = move |chosen: Option<(u64, PathBuf)>| {
        save_project(&controller, &canvas, &app_weak, &toast_timer, |c| {
            if let Some((id, path)) = chosen {
                c.save_project_chosen(id, path);
            }
        })
    };
    match ask {
        Some(ask) => ask_save(&window, ask, move |id, path| {
            finish(path.map(|path| (id, path)))
        }),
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
            GuardSecondary::Close(ask) => ask_save(&self.app_weak.clone(), ask, move |id, path| {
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
        open_dialog(
            &self.app_weak.clone(),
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
    let accent = app.global::<Theme>().get_accent_default();
    controller
        .lock()
        .unwrap()
        .set_peaking_color([accent.red(), accent.green(), accent.blue()]);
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
    controller.lock().unwrap().set_function_search_words(
        FunctionId::ALL
            .map(|id| {
                let name = Text::new(id.entry().label);
                (id, crate::texts::render(app, &name))
            })
            .to_vec(),
    );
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

    WINDOW_CANVAS.with(|slot| *slot.borrow_mut() = Some(canvas.clone()));
    {
        let app_weak = app.as_weak();
        let controller = controller.clone();
        // Errors are ignored like the sink's: no event loop, nobody to wake.
        canvas.borrow_mut().attach_preparer(move || {
            let controller = controller.clone();
            let _ = app_weak.clone().upgrade_in_event_loop(move |app| {
                if let Some(canvas) = window_canvas() {
                    publish_completed(&app, &controller, &canvas);
                }
            });
        });
    }

    let ctx = Context {
        controller: controller.clone(),
        canvas,
        app: app.as_weak(),
    };
    let shell = app.global::<Shell>();
    let window = app.window();

    forward!(
        shell.on_window_drag_pointer,
        ctx,
        move |pointer_button, down| {
            if down {
                record_direct_input();
            }
            ctx.lock()
                .window_drag_pointer(WindowTarget::Main, button(pointer_button), down)
        }
    );
    forward!(shell.on_window_minimize_requested, ctx, move || {
        record_direct_input();
        ctx.lock().window_minimize()
    });
    forward!(shell.on_window_maximize_toggled, ctx, move || {
        record_surface_input(InputSurface::Other);
        ctx.lock().window_maximize_toggle()
    });
    forward!(shell.on_window_close_requested, ctx, move || {
        ctx.dispatch_gallery(|controller| {
            controller.window_close();
        });
    });
    // A native `WindowEvent::CloseRequested` (Alt+F4, taskbar close) reaches
    // Slint's own hook, not the app-drawn x above; unregistered, it hides
    // the window with no guard at all.
    forward!(window.on_close_requested, ctx, move || {
        record_native_surface_input(InputSurface::Gallery);
        let keep_shown = {
            let mut controller = ctx.lock();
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
        if let Some(app) = ctx.app.upgrade() {
            repaint(&app, &ctx.controller, &ctx.canvas);
        }
        if keep_shown {
            slint::CloseRequestResponse::KeepWindowShown
        } else {
            slint::CloseRequestResponse::HideWindow
        }
    });
    forward!(shell.on_mode_selected, ctx, move |mode| {
        record_surface_input(InputSurface::Other);
        let mode = if mode.as_str() == "editor" {
            ShellMode::Editor
        } else {
            ShellMode::Stacking
        };
        ctx.lock().set_mode(mode);
        if let Some(app) = ctx.app.upgrade() {
            repaint(&app, &ctx.controller, &ctx.canvas);
        }
    });
    forward!(shell.on_dock_tab_selected, ctx, move |tab| {
        record_surface_input(InputSurface::Other);
        let tab = match tab.as_str() {
            "settings" => DockTab::Settings,
            "images" => DockTab::Images,
            _ => return,
        };
        ctx.lock().select_dock_tab(tab);
    });
    forward!(shell.on_checkpoint_export_requested, ctx, move || {
        record_direct_input();
        ctx.lock().checkpoint_export_requested()
    });
    forward!(shell.on_export_confirmed, ctx, move || {
        // The refused state's confirm button reads "Find frames…" and
        // needs a folder, not a save destination -- the same
        // locate-by-hash flow the missing-sources notice already runs,
        // re-attempting the export once it settles
        // (`AppController::settle_locate`).
        if ctx.lock().export_stage() == "refused" {
            locate_from_picker(&ctx.controller, &ctx.app, |c, folder| {
                c.export_locate_frames(folder);
            });
            return;
        }
        let request = ctx.lock().export_destination_request();
        let ctx = ctx.clone();
        let window = ctx.app.clone();
        let finish = move |chosen: Option<(u64, job::ExportFormat, PathBuf)>| {
            if let Some((tab_id, format, path)) = chosen {
                ctx.lock().export_destination_chosen(tab_id, format, path);
            }
            if let Some(app) = ctx.app.upgrade() {
                push_export_dialog(&app, &ctx.lock());
            }
        };
        match request {
            Some((tab_id, format, proposed)) => {
                let request = DialogRequest::SaveImage(proposed, format);
                open_dialog(&window, request, move |answer| {
                    finish(chosen_path(answer).map(|path| (tab_id, format, path)))
                });
            }
            None => finish(None),
        }
    });
    forward!(shell.on_export_cancelled, ctx, move || ctx
        .lock()
        .cancel_export());
    forward!(
        shell.on_export_format_chosen,
        ctx,
        move |label| export_edit(&ctx.app, &ctx.controller, |c| c
            .export_select_format(&label))
    );
    forward!(shell.on_export_menu_toggled, ctx, move |id| export_edit(
        &ctx.app,
        &ctx.controller,
        |c| c.export_toggle_menu(&id)
    ));
    forward!(shell.on_export_option_chosen, ctx, move |id, variant| {
        export_edit(&ctx.app, &ctx.controller, |c| {
            c.export_choose(&id, &variant)
        })
    });
    forward!(shell.on_export_quality_changed, ctx, move |fraction| {
        export_edit(&ctx.app, &ctx.controller, |c| {
            c.export_set_quality_fraction(fraction)
        })
    });
    forward!(shell.on_export_metadata_toggled, ctx, move || export_edit(
        &ctx.app,
        &ctx.controller,
        |c| c.export_toggle_metadata()
    ));
    // The editor toolbar: each callback is a single forward into the
    // controller method already driving the matching input-map row.
    forward!(shell.on_function_selected, ctx, move |id| {
        if let Ok(id) = id.parse() {
            ctx.lock().select_function(id);
        }
    });
    forward!(shell.on_function_flyout_toggled, ctx, move |id| {
        if let Ok(id) = id.parse() {
            ctx.lock().toggle_function_flyout(id);
        }
    });
    forward!(shell.on_function_search_requested, ctx, move || ctx
        .lock()
        .open_function_search());
    forward!(shell.on_function_search_edited, ctx, move |query| ctx
        .lock()
        .function_search_edited(&query));
    forward!(shell.on_function_search_chosen, ctx, move |id| {
        if let Ok(id) = id.parse() {
            ctx.lock().function_search_chosen(id);
        }
    });
    forward!(shell.on_function_search_pin_toggled, ctx, move |id| {
        if let Ok(id) = id.parse() {
            ctx.lock().toggle_function_pin(id);
        }
    });
    forward!(
        shell.on_function_search_highlight_moved,
        ctx,
        move |delta| { ctx.lock().function_search_move_highlight(delta) }
    );
    forward!(shell.on_function_search_accepted, ctx, move || ctx
        .lock()
        .function_search_accept());
    forward!(shell.on_function_search_dismissed, ctx, move || ctx
        .lock()
        .close_function_search());
    forward!(shell.on_function_flyout_dismissed, ctx, move || ctx
        .lock()
        .close_function_flyout());
    forward!(shell.on_flyout_fraction_changed, ctx, move |setting, f| {
        ctx.lock().flyout_fraction_changed(&setting, f)
    });
    forward!(shell.on_flyout_committed, ctx, move |setting| ctx
        .lock()
        .flyout_committed(&setting));
    forward!(
        shell.on_flyout_choice_selected,
        ctx,
        move |setting, variant| { ctx.lock().flyout_choice_selected(&setting, &variant) }
    );
    forward!(shell.on_flyout_setting_toggled, ctx, move |setting| ctx
        .lock()
        .flyout_toggled(&setting));
    // The bottom bar's overlay controls change what the `Composite` pane's
    // next repaint blends in, so they go through `dispatch`.
    forward!(shell.on_overlay_mode_menu_toggled, ctx, move || ctx
        .dispatch(AppController::toggle_overlay_mode_menu));
    forward!(shell.on_overlay_mode_chosen, ctx, move |id| {
        ctx.dispatch(|controller| controller.choose_overlay_mode(&id));
    });
    forward!(shell.on_overlay_toggled, ctx, move |on| {
        ctx.dispatch(|controller| {
            controller.set_overlay_on(on);
        });
    });
    forward!(shell.on_overlay_fraction_changed, ctx, move |fraction| {
        ctx.dispatch(|controller| {
            controller.set_overlay_opacity_fraction(fraction);
        });
    });
    forward!(shell.on_undo_requested, ctx, move || ctx
        .dispatch(AppController::undo));
    forward!(shell.on_save_checkpoint_requested, ctx, move || {
        ctx.dispatch(|controller| {
            controller.save_checkpoint();
        });
    });
    forward!(shell.on_redo_requested, ctx, move || ctx
        .dispatch(AppController::redo));
    // The run's own transport. `fuse-requested`/`retry-requested` start the
    // poll timer that feeds the rest; `pause-or-resume-requested` and
    // `cancel-requested` need nothing extra -- the timer already running for
    // a live job keeps polling through a pause or a cancel.
    shell.on_fuse_requested({
        let ctx = ctx.clone();
        let job_timer = job_timer.clone();
        let toast_timer = toast_timer.clone();
        move || {
            record_surface_input(InputSurface::Other);
            let started = ctx.lock().start_fuse();
            if started {
                start_job_timer(
                    ctx.app.clone(),
                    ctx.controller.clone(),
                    ctx.canvas.clone(),
                    job_timer.clone(),
                    toast_timer.clone(),
                );
            }
        }
    });
    forward!(shell.on_pause_or_resume_requested, ctx, move || {
        record_surface_input(InputSurface::Other);
        ctx.lock().pause_or_resume()
    });
    forward!(shell.on_cancel_requested, ctx, move || {
        record_surface_input(InputSurface::Other);
        ctx.lock().cancel_fuse()
    });
    shell.on_retry_requested({
        let ctx = ctx.clone();
        let job_timer = job_timer.clone();
        let toast_timer = toast_timer.clone();
        move || {
            record_surface_input(InputSurface::Other);
            let started = ctx.lock().retry_fuse();
            if started {
                start_job_timer(
                    ctx.app.clone(),
                    ctx.controller.clone(),
                    ctx.canvas.clone(),
                    job_timer.clone(),
                    toast_timer.clone(),
                );
            }
        }
    });
    forward!(shell.on_frame_undock_requested, ctx, move || {
        record_direct_input();
        let _undock = measurement_scope("gui_comparison_undock");
        let pane = PaneSource::Frame;
        ctx.lock().undock_requested(pane);
        if let Some(app) = ctx.app.upgrade() {
            push_detached_pane(&app, &ctx.lock());
            if let Err(error) = open_comparison(&app, pane, &ctx.controller, &ctx.canvas) {
                tracing::error!("could not show the comparison window: {error}");
                ctx.lock().undocked_window_closed(pane);
                push_detached_pane(&app, &ctx.lock());
                repaint(&app, &ctx.controller, &ctx.canvas);
            }
        }
    });
    forward!(shell.on_composite_undock_requested, ctx, move || {
        record_direct_input();
        let _undock = measurement_scope("gui_comparison_undock");
        let pane = PaneSource::Composite;
        ctx.lock().undock_requested(pane);
        if let Some(app) = ctx.app.upgrade() {
            push_detached_pane(&app, &ctx.lock());
            if let Err(error) = open_comparison(&app, pane, &ctx.controller, &ctx.canvas) {
                tracing::error!("could not show the comparison window: {error}");
                ctx.lock().undocked_window_closed(pane);
                push_detached_pane(&app, &ctx.lock());
                repaint(&app, &ctx.controller, &ctx.canvas);
            }
        }
    });
    let pointer_repaint = Rc::new(RepaintGate::default());
    shell.on_canvas_scrolled({
        let ctx = ctx.clone();
        let gate = pointer_repaint.clone();
        move |delta_x, delta_y, x, y, ctrl, shift, alt| {
            ctx.dispatch_coalesced(&gate, |controller| {
                let mods = modifiers(controller, ctrl, shift, alt);
                controller.wheel(delta_x, delta_y, x, y, mods);
                true
            });
        }
    });
    shell.on_canvas_pinched({
        let ctx = ctx.clone();
        let gate = pointer_repaint.clone();
        move |kind, factor, x, y, dx, dy| {
            ctx.dispatch_coalesced(&gate, |controller| {
                controller.pinch(pointer_kind(kind), factor, x, y, (dx, dy))
            });
        }
    });
    shell.on_canvas_pointer({
        let ctx = ctx.clone();
        let gate = pointer_repaint.clone();
        move |btn, kind, x, y, ctrl, shift, alt| {
            ctx.dispatch_coalesced(&gate, |controller| {
                let mods = modifiers(controller, ctrl, shift, alt);
                // `kind` is `crates/ui/ui/shell/canvas.slint`'s fold of `PointerEventKind`:
                // 0 = Down, 1 = Up or Cancel, 2 = Move. `Move` fires on every
                // mouse movement over the area, before `moved`, and carries no
                // motion of its own -- forwarded as `PointerKind::Move` rather
                // than folded into `Up`, which would end a live drag on the
                // first movement.
                let kind = pointer_kind(kind);
                controller.pointer(kind, button(btn), x, y, mods)
            });
        }
    });
    forward!(shell.on_canvas_dragged, ctx, move |x, y| {
        ctx.dispatch_coalesced(&pointer_repaint, |controller| {
            controller.pointer_moved(x, y);
            true
        });
    });
    forward!(shell.on_canvas_resized, ctx, move || {
        record_layout_callback();
        if let Some(app) = ctx.app.upgrade() {
            let (left, right) = read_pane_geometry(&app);
            let mut guard = ctx.lock();
            match guard.detached_pane() {
                Some(PaneSource::Frame) => {
                    guard.set_pane_geometry_for(PaneSource::Composite, right)
                }
                Some(PaneSource::Composite) => guard.set_pane_geometry_for(PaneSource::Frame, left),
                None => guard.set_pane_geometry(left, right),
            }
            drop(guard);
            repaint(&app, &ctx.controller, &ctx.canvas);
        }
    });
    forward!(shell.on_canvas_hover_changed, ctx, move || {
        if let Some(app) = ctx.app.upgrade() {
            repaint(&app, &ctx.controller, &ctx.canvas);
        }
    });
    forward!(shell.on_zoom_in_requested, ctx, move || ctx
        .dispatch(AppController::zoom_in));
    forward!(shell.on_zoom_out_requested, ctx, move || ctx
        .dispatch(AppController::zoom_out));
    forward!(shell.on_zoom_fit_requested, ctx, move || ctx
        .dispatch(AppController::fit));
    // Runs ahead of whatever holds keyboard focus, so neither a text field nor
    // an overlay can swallow the stop key.
    forward!(
        app.on_stop_key_pressed,
        ctx,
        move |text, ctrl, shift, alt, repeat| {
            let mut controller = ctx.lock();
            stop_from_key(&mut controller, &text, ctrl, shift, alt, repeat)
        }
    );
    // The five chrome keys are consulted before the rebindable table on
    // every key press, whether or not the projects overlay is open, so none
    // of them can be shadowed by a user's `settings.toml` `[input]` table.
    app.on_canvas_key_pressed({
        let ctx = ctx.clone();
        let load_timer = load_timer.clone();
        let toast_timer = toast_timer.clone();
        move |text, ctrl, shift, alt| {
            let mods = {
                let controller = ctx.lock();
                modifiers(&controller, ctrl, shift, alt)
            };
            let chrome = ctx.lock().chrome_key(text.as_str(), mods);
            match chrome {
                ChromeKey::None => {
                    ctx.dispatch(|controller| {
                        controller.key(true, text.as_str(), mods);
                    });
                    arm_rig_poll(&ctx.app, &ctx.controller);
                }
                ChromeKey::Consumed => record_gallery_input(),
                ChromeKey::RefusalDismissed => {
                    record_gallery_input();
                    close_refusal_dialog(&ctx.app, &ctx.controller, &ctx.canvas);
                }
                ChromeKey::NewProject => {
                    record_surface_input(InputSurface::Other);
                    open_from_picker(
                        &ctx.controller,
                        &ctx.canvas,
                        &ctx.app,
                        &load_timer,
                        DialogRequest::Entry,
                    )
                }
                ChromeKey::OpenProject => {
                    record_surface_input(InputSurface::Other);
                    open_from_picker(
                        &ctx.controller,
                        &ctx.canvas,
                        &ctx.app,
                        &load_timer,
                        DialogRequest::Project,
                    )
                }
                ChromeKey::SaveProject => {
                    record_gallery_input();
                    save_active_project(&ctx.controller, &ctx.canvas, &ctx.app, &toast_timer)
                }
            }
        }
    });
    forward!(
        app.on_canvas_key_released,
        ctx,
        move |text, ctrl, shift, alt| {
            record_direct_input();
            let alt_changed = {
                let mut controller = ctx.lock();
                let mods = modifiers(&controller, ctrl, shift, alt);
                controller.key(false, text.as_str(), mods)
            };
            repaint_if(&ctx, alt_changed);
        }
    );
    forward!(shell.on_canvas_focus_changed, ctx, move || {
        record_direct_input();
        let alt_cleared = ctx.lock().clear_input_modifiers();
        repaint_if(&ctx, alt_cleared);
    });
    forward!(shell.on_notification_row_clicked, ctx, move |id| {
        dispatch_notifications(&ctx.controller, &ctx.app, |c| {
            c.select_notification(u64::try_from(id).unwrap_or_default());
        });
    });
    forward!(shell.on_notification_selection_moved, ctx, move |delta| {
        dispatch_notifications(&ctx.controller, &ctx.app, |c| {
            c.move_notification_selection(delta as isize);
        });
    });
    forward!(shell.on_notification_expansion_toggled, ctx, move || {
        dispatch_notifications(&ctx.controller, &ctx.app, |c| {
            c.toggle_notification_expanded()
        });
    });
    forward!(
        shell.on_notification_center_close_requested,
        ctx,
        move || dispatch_notifications(&ctx.controller, &ctx.app, |c| c.close_center())
    );
    forward!(
        shell.on_notification_acknowledge_requested,
        ctx,
        move |id| {
            dispatch_notifications(&ctx.controller, &ctx.app, |c| {
                let _ = c.acknowledge_crash(u64::try_from(id).unwrap_or_default());
            });
        }
    );
    forward!(
        shell.on_notification_diagnostics_requested,
        ctx,
        move |id| {
            open_settings_from_notification(&ctx, |c| {
                c.crash_diagnostics(u64::try_from(id).unwrap_or_default())
            });
        }
    );
    forward!(shell.on_notification_storage_requested, ctx, move |id| {
        open_settings_from_notification(&ctx, |c| {
            c.open_storage_settings(u64::try_from(id).unwrap_or_default())
        });
    });
    forward!(shell.on_toast_activated, ctx, move |id| {
        ctx.lock()
            .open_center_at(u64::try_from(id).unwrap_or_default());
        if let Some(app) = ctx.app.upgrade() {
            refresh_toast(&app, &ctx.controller);
            push_projects_overlay(&app, &ctx.lock());
            push_calculator(&app, &ctx.lock());
            push_analytics(&app, &ctx.lock());
        }
    });
    forward!(shell.on_toast_action_activated, ctx, move |id| {
        let id = u64::try_from(id).unwrap_or_default();
        let opened_settings = ctx.lock().run_toast_action(id);
        if opened_settings {
            open_settings_from_notification(&ctx, |c| c.settings_open());
        } else if let Some(app) = ctx.app.upgrade() {
            refresh_toast(&app, &ctx.controller);
        }
    });
    forward!(shell.on_toast_hold_changed, ctx, move |held| {
        dispatch_notifications(&ctx.controller, &ctx.app, |c| c.hold_toast(held))
    });
    forward!(shell.on_bell_activated, ctx, move || {
        ctx.lock().toggle_center();
        if let Some(app) = ctx.app.upgrade() {
            refresh_toast(&app, &ctx.controller);
            push_projects_overlay(&app, &ctx.lock());
            push_calculator(&app, &ctx.lock());
            push_analytics(&app, &ctx.lock());
        }
    });
    forward!(shell.on_settings_open_requested, ctx, move || {
        record_settings_input();
        let open = ctx.lock().open_settings();
        if let Some(app) = ctx.app.upgrade() {
            app.global::<Shell>().set_settings_open(open);
            push_performance_view(&app, &ctx.controller);
            push_storage_view(&app, &ctx.controller);
            direct_publication_scope(InputSurface::Settings);
            repaint(&app, &ctx.controller, &ctx.canvas);
        }
    });
    forward!(shell.on_settings_close_requested, ctx, move || {
        record_settings_input();
        let open = ctx.lock().close_settings();
        if let Some(app) = ctx.app.upgrade() {
            push_input_map_view(&app, &ctx.lock());
            push_appearance_lists(&app, &ctx.lock());
            app.global::<Shell>().set_settings_open(open);
            direct_publication_scope(InputSurface::Settings);
            repaint(&app, &ctx.controller, &ctx.canvas);
        }
    });
    forward!(shell.on_shortcut_row_clicked, ctx, move |binding| {
        record_settings_input();
        let Ok(binding) = usize::try_from(binding) else {
            return;
        };
        ctx.lock().start_listening(binding);
        if let Some(app) = ctx.app.upgrade() {
            push_input_map_view(&app, &ctx.lock());
        }
    });
    forward!(shell.on_shortcut_applied, ctx, move || {
        record_settings_input();
        ctx.lock().apply_shortcut();
        if let Some(app) = ctx.app.upgrade() {
            push_input_map_view(&app, &ctx.lock());
        }
    });
    forward!(shell.on_shortcut_cancelled, ctx, move || {
        record_settings_input();
        ctx.lock().cancel_listening();
        if let Some(app) = ctx.app.upgrade() {
            push_input_map_view(&app, &ctx.lock());
        }
    });
    forward!(
        shell.on_shortcut_key_pressed,
        ctx,
        move |text, ctrl, shift, alt| {
            record_settings_input();
            let mods = Modifiers {
                ctrl,
                shift,
                alt,
                space: false,
            };
            let taken = ctx.lock().shortcut_key(text.as_str(), mods);
            if let Some(app) = ctx.app.upgrade() {
                push_input_map_view(&app, &ctx.lock());
            }
            taken
        }
    );
    forward!(shell.on_settings_section_selected, ctx, move |section| {
        record_settings_input();
        let Some(parsed) = SettingsSection::from_slug(section.as_str()) else {
            return;
        };
        ctx.lock().select_settings_section(parsed);
        if let Some(app) = ctx.app.upgrade() {
            push_input_map_view(&app, &ctx.lock());
            app.global::<Shell>().set_input_map_viewport_y(0.0);
            push_appearance_lists(&app, &ctx.lock());
            app.global::<Shell>()
                .set_settings_section(parsed.slug().into());
            push_performance_view(&app, &ctx.controller);
            push_storage_view(&app, &ctx.controller);
            direct_publication_scope(InputSurface::Settings);
        }
    });
    forward!(
        shell.on_appearance_presentation_selected,
        ctx,
        move |choice| {
            let Some(presentation) =
                crate::appearance_settings::SourcePresentation::from_slug(choice.as_str())
            else {
                return;
            };
            let save_error = {
                let mut state = ctx.lock();
                state.set_source_presentation(presentation);
                state.appearance_save_error().cloned()
            };
            if let Some(app) = ctx.app.upgrade() {
                app.global::<Shell>()
                    .set_appearance_presentation(presentation.slug().into());
                push_appearance_lists(&app, &ctx.lock());
                app.global::<Shell>()
                    .set_appearance_save_error(optional_words(&app, save_error.as_ref()));
                push_images_panel(&app, &ctx.lock());
                repaint(&app, &ctx.controller, &ctx.canvas);
            }
        }
    );
    forward!(shell.on_appearance_reduce_motion_toggled, ctx, move |on| {
        let save_error = {
            let mut state = ctx.lock();
            state.set_reduce_motion(on);
            state.appearance_save_error().cloned()
        };
        if let Some(app) = ctx.app.upgrade() {
            app.global::<Shell>().set_appearance_reduce_motion(on);
            app.global::<Theme>().set_reduce_motion(on);
            app.global::<Shell>()
                .set_appearance_save_error(optional_words(&app, save_error.as_ref()));
        }
        COMPARISON_WINDOW.with(|slot| {
            if let Some(window) = slot.borrow().as_ref() {
                window.global::<comparison::Theme>().set_reduce_motion(on);
            }
        });
    });
    forward!(shell.on_trackpad_gestures_toggled, ctx, move |on| {
        let save_error = {
            let mut state = ctx.lock();
            state.set_trackpad_gestures(on);
            state.appearance_save_error().cloned()
        };
        if let Some(app) = ctx.app.upgrade() {
            app.global::<Shell>().set_trackpad_gestures(on);
            app.global::<Shell>()
                .set_appearance_save_error(optional_words(&app, save_error.as_ref()));
        }
    });
    forward!(shell.on_appearance_menu_toggled, ctx, move || {
        ctx.lock().toggle_appearance_menu();
        if let Some(app) = ctx.app.upgrade() {
            push_appearance_lists(&app, &ctx.lock());
        }
    });
    forward!(shell.on_appearance_language_selected, ctx, move |choice| {
        let Some(language) = crate::window_language::Language::from_slug(choice.as_str()) else {
            return;
        };
        let save_error = {
            let mut state = ctx.lock();
            state.set_language(language);
            state.appearance_save_error().cloned()
        };
        if let Some(app) = ctx.app.upgrade() {
            push_language_row(&app, &ctx.lock());
            push_appearance_lists(&app, &ctx.lock());
            app.global::<Shell>()
                .set_appearance_save_error(optional_words(&app, save_error.as_ref()));
        }
    });
    forward!(shell.on_appearance_language_menu_toggled, ctx, move || {
        ctx.lock().toggle_appearance_language_menu();
        if let Some(app) = ctx.app.upgrade() {
            push_appearance_lists(&app, &ctx.lock());
        }
    });
    forward!(shell.on_storage_folder_edited, ctx, move |row, text| {
        if let Some(row) = StorageFolder::from_id(&row) {
            ctx.lock().edit_folder(row, &text);
        }
    });
    forward!(shell.on_storage_folder_committed, ctx, move |row| {
        if let Some(row) = StorageFolder::from_id(&row) {
            ctx.lock().commit_folder(row);
            push_storage_after_input(&ctx);
        }
    });
    forward!(shell.on_storage_folder_undo_requested, ctx, move |row| {
        if let Some(row) = StorageFolder::from_id(&row) {
            ctx.lock().undo_folder(row);
            push_storage_after_input(&ctx);
        }
    });
    forward!(shell.on_storage_folder_choose_requested, ctx, move |row| {
        let Some(row) = StorageFolder::from_id(&row) else {
            return;
        };
        let start = ctx.lock().folder_picker_start(row);
        let ctx = ctx.clone();
        let window = ctx.app.clone();
        open_dialog(&window, DialogRequest::FolderAt(start), move |answer| {
            if let Some(folder) = chosen_path(answer) {
                ctx.lock().choose_folder(row, folder);
                push_storage_after_input(&ctx);
            }
        });
    });
    forward!(shell.on_folder_change_kept, ctx, move |row| {
        if let Some(row) = StorageFolder::from_id(&row) {
            ctx.lock().confirm_folder(row, false);
            push_storage_after_input(&ctx);
        }
    });
    forward!(shell.on_folder_change_deleted, ctx, move |row| {
        if let Some(row) = StorageFolder::from_id(&row) {
            ctx.lock().confirm_folder(row, true);
            push_storage_after_input(&ctx);
        }
    });
    forward!(shell.on_folder_change_cancelled, ctx, move |row| {
        if let Some(row) = StorageFolder::from_id(&row) {
            ctx.lock().cancel_folder(row);
            push_storage_after_input(&ctx);
        }
    });
    forward!(shell.on_storage_clear_requested, ctx, move || {
        record_surface_input(InputSurface::Other);
        ctx.lock().clear_stage_cache();
        if let Some(app) = ctx.app.upgrade() {
            push_storage_view(&app, &ctx.controller);
            direct_publication_scope(InputSurface::Other);
        }
    });
    forward!(shell.on_update_check_on_start_toggled, ctx, move |on| {
        record_surface_input(InputSurface::Other);
        ctx.lock().set_update_check_on_start(on);
        if let Some(app) = ctx.app.upgrade() {
            push_update_controls_view(&app, &ctx.controller);
            direct_publication_scope(InputSurface::Other);
        }
    });
    forward!(shell.on_update_check_now_requested, ctx, move || {
        record_surface_input(InputSurface::Other);
        // The check reports through the sink and needs no join.
        drop(ctx.lock().check_for_updates_now());
        if let Some(app) = ctx.app.upgrade() {
            push_update_controls_view(&app, &ctx.controller);
            direct_publication_scope(InputSurface::Other);
        }
    });
    forward!(shell.on_update_skip_requested, ctx, move || {
        record_surface_input(InputSurface::Other);
        ctx.lock().skip_update_version();
        if let Some(app) = ctx.app.upgrade() {
            push_update_controls_view(&app, &ctx.controller);
            direct_publication_scope(InputSurface::Other);
        }
    });
    forward!(shell.on_update_page_requested, ctx, move || {
        record_surface_input(InputSurface::Other);
        ctx.lock().open_update_page();
    });
    forward!(shell.on_source_page_requested, ctx, move || {
        record_surface_input(InputSurface::Other);
        ctx.lock().open_source_page();
    });
    forward!(shell.on_performance_gpu_toggled, ctx, move |on| {
        record_surface_input(InputSurface::Other);
        ctx.lock().set_gpu_fusion(on);
        if let Some(app) = ctx.app.upgrade() {
            push_performance_view(&app, &ctx.controller);
            direct_publication_scope(InputSurface::Other);
        }
    });
    forward!(shell.on_performance_host_cap_edited, ctx, move |text| {
        record_surface_input(InputSurface::Other);
        ctx.lock().edit_host_memory_cap(text.as_str());
        direct_publication_scope(InputSurface::Other);
    });
    forward!(shell.on_performance_vram_cap_edited, ctx, move |text| {
        record_surface_input(InputSurface::Other);
        ctx.lock().edit_vram_cap(text.as_str());
        direct_publication_scope(InputSurface::Other);
    });
    forward!(shell.on_performance_cap_committed, ctx, move || {
        performance_change(&ctx.app, &ctx.controller, |c| c.commit_cap_drafts())
    });
    forward!(shell.on_performance_host_unit_toggled, ctx, move || {
        performance_change(&ctx.app, &ctx.controller, |c| c.toggle_host_unit_list())
    });
    forward!(shell.on_performance_vram_unit_toggled, ctx, move || {
        performance_change(&ctx.app, &ctx.controller, |c| c.toggle_vram_unit_list())
    });
    forward!(shell.on_performance_host_unit_selected, ctx, move |unit| {
        performance_change(&ctx.app, &ctx.controller, |c| c.set_host_cap_unit(&unit))
    });
    forward!(shell.on_performance_vram_unit_selected, ctx, move |unit| {
        performance_change(&ctx.app, &ctx.controller, |c| c.set_vram_cap_unit(&unit))
    });
    forward!(shell.on_settings_lists_dismissed, ctx, move || {
        performance_change(&ctx.app, &ctx.controller, |c| c.close_settings_lists());
        if let Some(app) = ctx.app.upgrade() {
            push_appearance_lists(&app, &ctx.lock());
        }
    });
    forward!(
        shell.on_diagnostics_minidumps_toggled,
        ctx,
        move |include| {
            record_surface_input(InputSurface::Other);
            // Detached: the rescan's own outcome reaches the window through
            // the sink, the same way `on_diagnostics_primary_clicked`'s
            // write does below.
            let _ = ctx.lock().set_include_minidumps(include);
            if let Some(app) = ctx.app.upgrade() {
                push_diagnostics_view(&app, &ctx.controller);
                direct_publication_scope(InputSurface::Other);
            }
        }
    );
    forward!(shell.on_diagnostics_destination_edited, ctx, move |text| {
        record_surface_input(InputSurface::Other);
        // Detached: the existence check's answer reaches the window
        // through the sink.
        let _ = ctx.lock().set_destination(text.as_str());
        if let Some(app) = ctx.app.upgrade() {
            push_diagnostics_destination(&app, &ctx.controller);
            direct_publication_scope(InputSurface::Other);
        }
    });
    forward!(shell.on_diagnostics_folder_requested, ctx, move || {
        record_surface_input(InputSurface::Other);
        let start = ctx.lock().diagnostics_folder_start();
        let ctx = ctx.clone();
        let window = ctx.app.clone();
        open_dialog(&window, DialogRequest::FolderAt(start), move |answer| {
            if let Some(folder) = chosen_path(answer) {
                let _ = ctx.lock().choose_diagnostics_folder(folder);
                if let Some(app) = ctx.app.upgrade() {
                    push_diagnostics_destination(&app, &ctx.controller);
                    direct_publication_scope(InputSurface::Other);
                }
            }
        });
    });
    forward!(
        shell.on_input_map_scrollbar_pointer,
        ctx,
        move |kind, y, content_y, content_height, viewport_height| {
            record_settings_input();
            let offset = ctx.lock().input_map_scrollbar_pointer(
                pointer_kind(kind),
                y,
                content_y,
                content_height,
                viewport_height,
            );
            if let (Some(offset), Some(app)) = (offset, ctx.app.upgrade()) {
                app.global::<Shell>().set_input_map_viewport_y(-offset);
            }
        }
    );
    forward!(
        shell.on_choice_list_scrollbar_pointer,
        ctx,
        move |kind, y, content_y, content_height, viewport_height| {
            record_settings_input();
            let offset = ctx.lock().input_map_scrollbar_pointer(
                pointer_kind(kind),
                y,
                content_y,
                content_height,
                viewport_height,
            );
            if let (Some(offset), Some(app)) = (offset, ctx.app.upgrade()) {
                app.global::<Shell>().set_choice_list_viewport_y(-offset);
            }
        }
    );
    let flickable_press = |scroll_to: fn(&AppWindow, f32)| {
        let ctx = ctx.clone();
        move |kind, y, content_y, content_height, viewport_height| {
            record_settings_input();
            let offset = ctx.lock().input_map_scrollbar_pointer(
                pointer_kind(kind),
                y,
                content_y,
                content_height,
                viewport_height,
            );
            if let (Some(offset), Some(app)) = (offset, ctx.app.upgrade()) {
                scroll_to(&app, -offset);
            }
        }
    };
    shell.on_live_settings_scrollbar_pointer(flickable_press(|app: &AppWindow, v| {
        app.global::<Shell>().set_live_settings_viewport_y(v)
    }));
    shell.on_live_frames_scrollbar_pointer(flickable_press(|app: &AppWindow, v| {
        app.global::<Shell>().set_live_frames_viewport_y(v)
    }));
    shell.on_live_run_gaps_scrollbar_pointer(flickable_press(|app: &AppWindow, v| {
        app.global::<Shell>().set_live_run_gaps_viewport_y(v)
    }));
    shell.on_live_run_positions_scrollbar_pointer(flickable_press(|app: &AppWindow, v| {
        app.global::<Shell>().set_live_run_positions_viewport_y(v)
    }));
    let flickable_drag = |scroll_to: fn(&AppWindow, f32)| {
        let ctx = ctx.clone();
        move |y, content_height, viewport_height| {
            record_settings_input();
            let offset = ctx
                .lock()
                .flickable_scrollbar_dragged(y, content_height, viewport_height);
            if let (Some(offset), Some(app)) = (offset, ctx.app.upgrade()) {
                scroll_to(&app, -offset);
            }
        }
    };
    shell.on_input_map_scrollbar_dragged(flickable_drag(|app: &AppWindow, v| {
        app.global::<Shell>().set_input_map_viewport_y(v)
    }));
    shell.on_live_settings_scrollbar_dragged(flickable_drag(|app: &AppWindow, v| {
        app.global::<Shell>().set_live_settings_viewport_y(v)
    }));
    shell.on_choice_list_scrollbar_dragged(flickable_drag(|app: &AppWindow, v| {
        app.global::<Shell>().set_choice_list_viewport_y(v)
    }));
    shell.on_live_frames_scrollbar_dragged(flickable_drag(|app: &AppWindow, v| {
        app.global::<Shell>().set_live_frames_viewport_y(v)
    }));
    shell.on_live_run_gaps_scrollbar_dragged(flickable_drag(|app: &AppWindow, v| {
        app.global::<Shell>().set_live_run_gaps_viewport_y(v)
    }));
    shell.on_live_run_positions_scrollbar_dragged(flickable_drag(|app: &AppWindow, v| {
        app.global::<Shell>().set_live_run_positions_viewport_y(v)
    }));
    forward!(
        shell.on_diagnostics_manifest_scrollbar_pointer,
        ctx,
        move |kind, y| {
            let kind = pointer_kind(kind);
            record_surface_input(InputSurface::Other);
            dispatch_manifest_scroll(&ctx.controller, &ctx.app, |c| {
                c.manifest_scrollbar_pointer(kind, y)
            });
        }
    );
    forward!(
        shell.on_diagnostics_manifest_scrollbar_dragged,
        ctx,
        move |y| {
            record_surface_input(InputSurface::Other);
            dispatch_manifest_scroll(&ctx.controller, &ctx.app, |c| {
                c.manifest_scrollbar_dragged(y)
            });
        }
    );
    forward!(
        shell.on_diagnostics_manifest_viewport_height_changed,
        ctx,
        move |height| {
            record_layout_callback();
            dispatch_manifest_scroll(&ctx.controller, &ctx.app, |c| {
                c.set_manifest_viewport_height(height)
            });
        }
    );
    forward!(shell.on_diagnostics_manifest_scrolled, ctx, move |delta| {
        record_surface_input(InputSurface::Other);
        dispatch_manifest_scroll(&ctx.controller, &ctx.app, |c| c.manifest_scrolled(delta));
    });
    forward!(shell.on_diagnostics_primary_clicked, ctx, move || {
        record_surface_input(InputSurface::Other);
        // Detached: the write's own outcome reaches the window through
        // the sink, not through this handle. Every click starts a write
        // -- a finished bundle re-derives a fresh timestamped
        // destination first, so exporting again needs no extra click.
        let _ = ctx.lock().start_bundle_write();
        if let Some(app) = ctx.app.upgrade() {
            push_diagnostics_view(&app, &ctx.controller);
            direct_publication_scope(InputSurface::Other);
        }
    });

    // The entry path: `open_paths`'s own sink pushes every property a load
    // raises (`ShellEvent::LoadReady` and friends); the load timer's repaint
    // feeds the canvas for whichever tab the open landed on.
    shell.on_open_requested({
        let ctx = ctx.clone();
        let load_timer = load_timer.clone();
        move || {
            record_surface_input(InputSurface::Other);
            open_from_picker(
                &ctx.controller,
                &ctx.canvas,
                &ctx.app,
                &load_timer,
                DialogRequest::Images,
            )
        }
    });
    forward!(shell.on_plus_clicked, ctx, move || ctx
        .dispatch(AppController::select_plus));
    forward!(shell.on_live_range_edited, ctx, move |field, text| {
        let field = match field.as_str() {
            "start" => RangeField::Start,
            "end" => RangeField::End,
            _ => RangeField::Step,
        };
        ctx.dispatch_gallery(|controller| {
            controller.live_edit_range(field, text.as_str());
        });
    });
    forward!(shell.on_live_timing_edited, ctx, move |id, text| {
        ctx.dispatch_gallery(|controller| {
            controller.live_edit_timing(id.as_str(), text.as_str());
        });
    });
    forward!(shell.on_live_second_axis_edited, ctx, move |id, text| {
        ctx.dispatch_gallery(|controller| {
            controller.live_edit_second_axis(id.as_str(), text.as_str());
        });
    });
    forward!(shell.on_live_reshoot_stepped, ctx, move |delta| {
        ctx.dispatch_gallery(|controller| {
            controller.live_step_reshoot(i64::from(delta));
        });
    });
    forward!(shell.on_live_align_frames_toggled, ctx, move || {
        ctx.dispatch_gallery(|controller| {
            controller.live_toggle_align_frames();
        });
    });
    forward!(shell.on_live_output_folder_edited, ctx, move |text| {
        ctx.dispatch_gallery(|controller| {
            controller.live_set_output_folder(PathBuf::from(text.as_str()));
        });
    });
    forward!(shell.on_live_output_folder_requested, ctx, move || {
        let folder = ctx.lock().live_output_folder();
        let Some(folder) = folder else {
            return;
        };
        let ctx = ctx.clone();
        let window = ctx.app.clone();
        open_dialog(&window, DialogRequest::FolderAt(folder), move |answer| {
            if let Some(folder) = chosen_path(answer) {
                ctx.lock().live_set_output_folder(folder);
            }
        });
    });
    let rig_command = |mutate: fn(&mut AppController)| {
        let ctx = ctx.clone();
        move || {
            ctx.dispatch(mutate);
            settle_rig_input(&ctx.app, &ctx.controller);
        }
    };
    shell.on_rig_menu_toggled(rig_command(AppController::toggle_rig_menu));
    shell.on_jog_back_pressed(rig_command(|c| c.jog(-1)));
    shell.on_jog_forward_pressed(rig_command(|c| c.jog(1)));
    shell.on_jog_mode_menu_toggled(rig_command(AppController::toggle_jog_mode_menu));
    shell.on_jog_start_pressed(rig_command(|c| c.press_jog_end(RangeField::Start)));
    shell.on_jog_end_pressed(rig_command(|c| c.press_jog_end(RangeField::End)));
    shell.on_jog_stop_pressed(rig_command(|c| c.stop_jog()));
    shell.on_start_capture_requested(rig_command(AppController::start_capture));
    shell.on_capture_pause_requested(rig_command(AppController::pause_capture));
    shell.on_capture_resume_requested(rig_command(AppController::resume_capture));
    shell.on_capture_stop_requested(rig_command(AppController::stop_capture));
    forward!(shell.on_resume_list_picked, ctx, move |key| {
        ctx.dispatch(|c| c.resume_list_select(key.as_str()))
    });
    shell.on_resume_list_cancelled(rig_command(AppController::resume_list_cancel));
    shell.on_resume_list_confirmed(rig_command(AppController::resume_list_confirm));
    shell.on_series_stop_cancelled(rig_command(AppController::series_stop_cancelled));
    shell.on_series_stop_confirmed(rig_command(AppController::series_stop_confirmed));
    shell.on_live_close_cancelled(rig_command(AppController::live_close_cancelled));
    shell.on_live_close_confirmed(rig_command(AppController::live_close_confirmed));
    shell.on_jog_move_cancelled(rig_command(AppController::cancel_move));
    shell.on_jog_move_confirmed(rig_command(|c| c.confirm_move(false)));
    shell.on_jog_move_confirmed_for_session(rig_command(|c| c.confirm_move(true)));
    shell.on_live_find_range_opened(rig_command(AppController::open_find_range));
    shell.on_live_find_range_closed(rig_command(AppController::close_find_range));
    shell.on_live_search_pressed({
        let search = rig_command(AppController::search);
        let stop = rig_command(AppController::stop_search);
        move |stop_shown| if stop_shown { stop() } else { search() }
    });
    shell.on_live_use_range_pressed(rig_command(AppController::use_range));
    forward!(shell.on_live_find_range_edited, ctx, move |field, text| {
        let field = match field.as_str() {
            "from" => RangeField::Start,
            "to" => RangeField::End,
            _ => RangeField::Step,
        };
        ctx.dispatch_gallery(|controller| {
            controller.find_range_edit(field, text.as_str());
        });
    });
    forward!(shell.on_jog_fine_chosen, ctx, move |fine| ctx
        .dispatch(|c| c.set_jog_fine(fine)));
    forward!(shell.on_jog_mode_chosen, ctx, move |id| {
        ctx.dispatch(|c| c.set_jog_mode(id == "goto"))
    });
    shell.on_rig_action_pressed(rig_command(AppController::press_rig_action));
    shell.on_rig_driver_confirmed(rig_command(AppController::confirm_rig_driver));
    shell.on_rig_driver_declined(rig_command(AppController::decline_rig_driver));
    shell.on_rig_test_pressed(rig_command(AppController::press_rig_menu_test));
    shell.on_rig_test_closed(rig_command(AppController::close_rig_test));
    shell.on_test_close_cancelled(rig_command(AppController::test_close_cancelled));
    shell.on_test_close_confirmed(rig_command(AppController::test_close_confirmed));
    // Opening the editor closes the overlays that share its place, which a
    // rig input's own push does not show.
    let rig_open_command = |mutate: fn(&mut AppController)| {
        let command = rig_command(mutate);
        let ctx = ctx.clone();
        move || {
            command();
            if let Some(app) = ctx.app.upgrade() {
                push_overlays(&app, &ctx.controller);
            }
        }
    };
    shell.on_rig_settings_requested(rig_open_command(AppController::open_rig_settings));
    shell.on_rig_settings_closed(rig_command(AppController::close_rig_settings));
    shell.on_rig_settings_saved(rig_command(AppController::save_rig_settings));
    shell.on_rig_profile_deleted(rig_command(AppController::delete_rig_profile));
    shell.on_rig_new_profile_requested(rig_open_command(AppController::open_new_rig_profile));
    shell.on_rig_profile_delete_asked(rig_command(AppController::ask_rig_profile_delete));
    shell.on_rig_profile_delete_cancelled(rig_command(AppController::cancel_rig_profile_delete));
    let rig_edit = {
        let ctx = ctx.clone();
        move |mutate: &mut dyn FnMut(&mut AppController)| {
            ctx.dispatch(|c| mutate(c));
            settle_rig_input(&ctx.app, &ctx.controller);
        }
    };
    shell.on_rig_name_edited({
        let edit = rig_edit.clone();
        move |name| edit(&mut |c| c.edit_rig_settings(|e| e.edit_name(&name)))
    });
    shell.on_rig_kind_chosen({
        let edit = rig_edit.clone();
        move |column, id| {
            edit(&mut |c| {
                edit_column(c, &column, |e, column| {
                    e.choose_kind(column, Some(id.as_str()))
                });
            });
        }
    });
    shell.on_rig_settings_menu_toggled({
        let edit = rig_edit.clone();
        move |menu| edit(&mut |c| c.toggle_rig_settings_menu(&menu))
    });
    shell.on_rig_field_edited({
        let edit = rig_edit.clone();
        move |column, id, text| {
            edit(&mut |c| {
                edit_column(c, &column, |e, column| e.edit_field(column, &id, &text));
            });
        }
    });
    shell.on_rig_field_removed({
        let edit = rig_edit.clone();
        move |column, id| {
            edit(&mut |c| edit_column(c, &column, |e, column| e.remove_field(column, &id)));
        }
    });
    shell.on_rig_folder_requested({
        let ctx = ctx.clone();
        let edit = rig_edit.clone();
        move |column, id| {
            let Some(column) = Column::named(&column) else {
                return;
            };
            let start = ctx
                .lock()
                .rig()
                .editor()
                .and_then(|editor| editor.folder_start(column, &id));
            let Some(start) = start else {
                return;
            };
            let edit = edit.clone();
            open_dialog(&ctx.app, DialogRequest::FolderAt(start), move |answer| {
                if let Some(folder) = chosen_path(answer) {
                    edit(&mut |c| {
                        c.edit_rig_settings(|e| e.choose_folder(column, &id, &folder));
                    });
                }
            });
        }
    });
    shell.on_rig_device_auto_toggled({
        let edit = rig_edit.clone();
        move |column, id, on| {
            edit(&mut |c| {
                if let Some(column) = Column::named(&column) {
                    c.toggle_rig_device_auto(column, &id, on);
                }
            });
        }
    });
    shell.on_rig_device_search_pressed({
        let edit = rig_edit.clone();
        move |column, id| {
            edit(&mut |c| {
                if let Some(column) = Column::named(&column) {
                    c.press_rig_device_search(column, &id);
                }
            });
        }
    });
    shell.on_device_choice_picked({
        let edit = rig_edit.clone();
        move |value| edit(&mut |c| c.select_rig_device(&value))
    });
    shell.on_device_choice_cancelled(rig_command(AppController::cancel_rig_device_choice));
    shell.on_device_choice_confirmed(rig_command(AppController::confirm_rig_device_choice));
    shell.on_rig_row_added({
        let edit = rig_edit.clone();
        move |group| edit(&mut |c| edit_column(c, &group, |e, column| e.add_row(column)))
    });
    shell.on_rig_row_edited({
        let edit = rig_edit.clone();
        move |group, index, key, text| {
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            edit(&mut |c| {
                edit_column(c, &group, |e, column| {
                    e.edit_row(column, index, &key, &text)
                });
            });
        }
    });
    shell.on_rig_row_removed({
        let edit = rig_edit.clone();
        move |group, index| {
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            edit(&mut |c| edit_column(c, &group, |e, column| e.remove_row(column, index)));
        }
    });
    forward!(shell.on_rig_profile_chosen, ctx, move |name| {
        ctx.dispatch(|controller| {
            if let Err(err) = controller.select_rig_profile(&name) {
                tracing::warn!("capture profile {name}: {err:?}");
            }
        });
        settle_rig_input(&ctx.app, &ctx.controller);
    });
    forward!(shell.on_live_stack_requested, ctx, move || {
        ctx.dispatch(AppController::take_live_stack)
    });
    forward!(shell.on_tab_selected, ctx, move |i| {
        ctx.dispatch(|controller| {
            controller.select_project(i as usize);
        })
    });
    forward!(shell.on_tab_closed, ctx, move |i| {
        ctx.dispatch(|controller| {
            controller.request_close(i as usize);
        })
    });
    forward!(shell.on_tab_scroll_left, ctx, move || {
        record_gallery_input();
        ctx.lock().scroll_tabs(-1)
    });
    forward!(shell.on_tab_scroll_right, ctx, move || {
        record_gallery_input();
        ctx.lock().scroll_tabs(1)
    });
    forward!(shell.on_tab_region_width_changed, ctx, move |width| {
        record_layout_callback();
        ctx.lock().set_tab_region_width(width)
    });
    // A `changed` handler never fires for the initial value, so the
    // viewport's first measurement is read here once.
    controller
        .lock()
        .unwrap()
        .set_tab_region_width(app.get_tab_region_width());
    shell.on_question_open_as_one({
        let ctx = ctx.clone();
        let load_timer = load_timer.clone();
        move || {
            record_gallery_input();
            let _ = ctx.lock().answer_question(OpenAs::OneProject);
            // The answer's decode runs on a worker, so nothing else pushes
            // `question_open` before it settles -- closed here instead.
            // When a load is already in flight, the question stays pending
            // and the next `push_projects` reopens the dialog.
            if let Some(app) = ctx.app.upgrade() {
                app.global::<Shell>().set_question_open(false);
                direct_publication_scope(InputSurface::Gallery);
                repaint(&app, &ctx.controller, &ctx.canvas);
            }
            start_load_timer(
                ctx.app.clone(),
                ctx.controller.clone(),
                ctx.canvas.clone(),
                &load_timer,
                Vec::new(),
            );
        }
    });
    shell.on_question_open_as_many({
        let ctx = ctx.clone();
        let load_timer = load_timer.clone();
        move || {
            record_gallery_input();
            let _ = ctx.lock().answer_question(OpenAs::NProjects);
            if let Some(app) = ctx.app.upgrade() {
                app.global::<Shell>().set_question_open(false);
                direct_publication_scope(InputSurface::Gallery);
                repaint(&app, &ctx.controller, &ctx.canvas);
            }
            start_load_timer(
                ctx.app.clone(),
                ctx.controller.clone(),
                ctx.canvas.clone(),
                &load_timer,
                Vec::new(),
            );
        }
    });
    forward!(shell.on_question_cancelled, ctx, move || {
        record_gallery_input();
        ctx.lock().cancel_question();
        if let Some(app) = ctx.app.upgrade() {
            app.global::<Shell>().set_question_open(false);
            direct_publication_scope(InputSurface::Gallery);
            repaint(&app, &ctx.controller, &ctx.canvas);
        }
    });
    forward!(shell.on_refusal_dismissed, ctx, move || {
        record_gallery_input();
        ctx.lock().dismiss_refusal();
        close_refusal_dialog(&ctx.app, &ctx.controller, &ctx.canvas);
    });
    shell.on_refusal_confirmed({
        let ctx = ctx.clone();
        let load_timer = load_timer.clone();
        move || {
            record_gallery_input();
            let action = ctx.lock().refusal_action();
            ctx.lock().dismiss_refusal();
            close_refusal_dialog(&ctx.app, &ctx.controller, &ctx.canvas);
            match action {
                Some(RefusalAction::PickFolder) => open_from_picker(
                    &ctx.controller,
                    &ctx.canvas,
                    &ctx.app,
                    &load_timer,
                    DialogRequest::Entry,
                ),
                Some(RefusalAction::LocateTab(id)) => {
                    locate_from_picker(&ctx.controller, &ctx.app, move |c, folder| {
                        c.locate_frames(LocateTarget::Tab(id), folder);
                    });
                }
                Some(RefusalAction::Close | RefusalAction::Acknowledge) | None => {}
            }
        }
    });
    forward!(shell.on_mismatch_open_anyway, ctx, move || {
        ctx.dispatch(AppController::open_anyway);
        if let Some(app) = ctx.app.upgrade() {
            push_projects(&app, &ctx.controller);
            push_project_dialogs(&app, &ctx.lock());
        }
    });
    forward!(shell.on_mismatch_locate_frames, ctx, move || {
        locate_from_picker(&ctx.controller, &ctx.app, |c, folder| {
            c.locate_frames(LocateTarget::Mismatch, folder);
        })
    });
    forward!(shell.on_mismatch_cancelled, ctx, move || {
        ctx.lock().cancel_mismatch();
        if let Some(app) = ctx.app.upgrade() {
            push_project_dialogs(&app, &ctx.lock());
        }
    });
    forward!(shell.on_sources_missing_locate_frames, ctx, move || {
        locate_from_picker(&ctx.controller, &ctx.app, |c, folder| {
            c.locate_sources_notice(folder);
        })
    });
    forward!(shell.on_sources_missing_closed, ctx, move || {
        ctx.lock().close_sources_notice();
        if let Some(app) = ctx.app.upgrade() {
            push_project_dialogs(&app, &ctx.lock());
        }
    });
    shell.on_toast_dismissed({
        let ctx = ctx.clone();
        let toast_timer = toast_timer.clone();
        move || {
            record_surface_input(InputSurface::Other);
            ctx.lock().dismiss_visible_toast();
            if let Some(app) = ctx.app.upgrade() {
                push_toast(&app, &ctx.controller, &toast_timer);
                direct_publication_scope(InputSurface::Other);
            }
        }
    });

    // The settings panel: every callback is a one-line forward,
    // `AppController` alone decides what a row's own kind, section and id
    // mean.
    forward!(
        shell.on_settings_param_changed,
        ctx,
        move |section, id, fraction| {
            record_settings_input();
            ctx.lock()
                .set_param_fraction(section.as_str(), id.as_str(), fraction);
        }
    );
    forward!(
        shell.on_settings_param_stepped,
        ctx,
        move |section, id, direction| {
            record_settings_input();
            ctx.lock()
                .step_param(section.as_str(), id.as_str(), direction);
        }
    );
    forward!(
        shell.on_settings_param_text_edited,
        ctx,
        move |section, id, text| {
            record_settings_input();
            ctx.lock()
                .set_param_text(section.as_str(), id.as_str(), text.as_str());
        }
    );
    forward!(
        shell.on_settings_algorithm_selected,
        ctx,
        move |section, id| {
            record_settings_input();
            let mut controller = ctx.lock();
            if section.as_str() == "align" {
                controller.set_align_algorithm(id.as_str());
            } else {
                controller.set_fuse_algorithm(id.as_str());
            }
        }
    );
    forward!(shell.on_settings_reset_all, ctx, move || {
        record_settings_input();
        ctx.lock().reset_all_sections()
    });
    forward!(shell.on_settings_menu_toggled, ctx, move |section, id| {
        record_settings_input();
        ctx.lock()
            .toggle_param_menu_for(section.as_str(), id.as_str());
    });
    forward!(shell.on_settings_more_toggled, ctx, move |section| {
        record_settings_input();
        ctx.lock().toggle_section_more(section.as_str());
    });
    forward!(shell.on_settings_scrolled, ctx, move |delta| {
        record_settings_input();
        ctx.lock().scroll_settings_panel(delta)
    });
    forward!(shell.on_settings_scrollbar_pointer, ctx, move |kind, y| {
        record_settings_input();
        let kind = pointer_kind(kind);
        ctx.lock().scrollbar_pointer(kind, y);
    });
    forward!(shell.on_settings_scrollbar_dragged, ctx, move |y| {
        record_settings_input();
        ctx.lock().scrollbar_dragged(y)
    });
    forward!(
        shell.on_settings_viewport_height_changed,
        ctx,
        move |height| {
            record_layout_callback();
            ctx.lock().set_settings_viewport_height(height);
        }
    );

    // The `Images` panel's own scroll -- `FFScrollbar`'s twin wiring above.
    // The list scrolls itself; the controller mirrors the offset. A move
    // the scrollbar path already caused is not counted as a second input.
    forward!(shell.on_images_viewport_scrolled, ctx, move |offset| {
        if ctx.lock().images_viewport_scrolled(offset) {
            record_images_input();
            direct_publication_scope(InputSurface::Images);
        }
    });
    // A plain wheel over an `Images` row steps the source row, which also
    // needs a repaint; a refused wheel is the list's own scroll and gets none.
    forward!(shell.on_images_frame_wheel, ctx, move |row, delta| {
        let used = ctx.lock().images_list_wheel(row as usize, delta);
        if used {
            ctx.dispatch(|_| {});
        }
        used
    });
    forward!(shell.on_images_scrollbar_pointer, ctx, move |kind, y| {
        record_images_input();
        let kind = pointer_kind(kind);
        ctx.lock().images_scrollbar_pointer(kind, y);
    });
    forward!(shell.on_images_scrollbar_dragged, ctx, move |y| {
        record_images_input();
        ctx.lock().images_scrollbar_dragged(y)
    });
    forward!(
        shell.on_images_viewport_height_changed,
        ctx,
        move |height| {
            record_layout_callback();
            ctx.lock().set_images_viewport_height(height)
        }
    );
    // The `Checkpoints` panel's own scroll and selection -- `FFScrollbar`'s
    // twin wiring above.
    forward!(shell.on_checkpoint_scrolled, ctx, move |delta| {
        record_surface_input(InputSurface::Other);
        ctx.lock().scroll_checkpoints_panel(delta)
    });
    forward!(
        shell.on_checkpoint_scrollbar_pointer,
        ctx,
        move |kind, y| {
            record_surface_input(InputSurface::Other);
            let kind = pointer_kind(kind);
            ctx.lock().checkpoints_scrollbar_pointer(kind, y);
        }
    );
    forward!(shell.on_checkpoint_scrollbar_dragged, ctx, move |y| {
        record_surface_input(InputSurface::Other);
        ctx.lock().checkpoints_scrollbar_dragged(y)
    });
    forward!(
        shell.on_checkpoint_viewport_height_changed,
        ctx,
        move |height| { ctx.lock().set_checkpoints_viewport_height(height) }
    );
    controller
        .lock()
        .unwrap()
        .set_checkpoints_viewport_height(app.get_checkpoint_viewport_height());
    forward!(shell.on_checkpoint_selected, ctx, move |i| {
        ctx.dispatch(|c| c.select_checkpoint_row(i as usize))
    });

    forward!(shell.on_checkpoints_fold_toggled, ctx, move || {
        ctx.dispatch(|c| c.toggle_checkpoints_folded())
    });

    forward!(shell.on_checkpoint_delete_requested, ctx, move |i| {
        ctx.dispatch(|c| c.request_checkpoint_delete(i as usize))
    });
    forward!(shell.on_checkpoint_delete_cancelled, ctx, move || {
        ctx.dispatch_gallery(|c| c.cancel_checkpoint_delete())
    });
    forward!(shell.on_checkpoint_delete_confirmed, ctx, move || {
        ctx.dispatch_gallery(|c| c.confirm_checkpoint_delete())
    });

    shell.on_images_add_frames_requested({
        let ctx = ctx.clone();
        let toast_timer = toast_timer.clone();
        move || {
            record_images_input();
            let tab_id = active_tab_id(&ctx.controller);
            let (ctx, toast_timer) = (ctx.clone(), toast_timer.clone());
            let window = ctx.app.clone();
            open_dialog(&window, DialogRequest::Frames, move |answer| {
                // The frames belong to the tab that asked for them.
                let Some(paths) = answer.filter(|_| active_tab_id(&ctx.controller) == tab_id)
                else {
                    return;
                };
                ctx.dispatch(|controller| {
                    let _ = controller.add_frames(&paths);
                });
                if let Some(app) = ctx.app.upgrade() {
                    push_toast(&app, &ctx.controller, &toast_timer);
                }
            });
        }
    });
    forward!(shell.on_images_sort_menu_toggled, ctx, move || {
        record_images_input();
        ctx.lock().toggle_images_sort_menu()
    });
    forward!(shell.on_images_sort_selected, ctx, move |id| {
        record_images_input();
        let sort = match id.as_str() {
            "capture-time" => crate::images::FrameSort::CaptureTime,
            _ => crate::images::FrameSort::Name,
        };
        ctx.dispatch(|controller| {
            controller.set_frame_sort(sort);
        });
    });
    forward!(shell.on_images_frame_excluded_toggled, ctx, move |i| {
        record_images_input();
        let mut controller = ctx.lock();
        if let Some(frame) = controller.image_row_frame(i as usize) {
            controller.toggle_frame_excluded(frame);
        }
    });
    forward!(shell.on_images_frame_selected, ctx, move |i| {
        ctx.dispatch(|controller| {
            controller.select_image_row(i as usize);
        });
    });
    forward!(shell.on_analytics_frame_chosen, ctx, move |i| {
        let Ok(index) = usize::try_from(i) else {
            return;
        };
        ctx.dispatch(|controller| {
            controller.select_analytics_frame(index);
        });
    });
    forward!(shell.on_images_frame_keyboard_moved, ctx, move |delta| {
        record_images_input();
        ctx.dispatch(|controller| {
            controller.select_adjacent_image_row(delta);
        });
    });
    forward!(shell.on_images_frame_remove_requested, ctx, move |i| {
        ctx.dispatch(|controller| {
            if let Some(frame) = controller.image_row_frame(i as usize) {
                controller.remove_frame(frame);
            }
        });
    });
    forward!(shell.on_frame_warning_cancelled, ctx, move || {
        ctx.dispatch_shared(InputSurface::Images, |controller| {
            controller.cancel_frame_change();
        });
    });
    shell.on_frame_warning_confirmed({
        let ctx = ctx.clone();
        let job_timer = job_timer.clone();
        let toast_timer = toast_timer.clone();
        move || {
            ctx.dispatch(|controller| {
                controller.confirm_frame_change();
            });
            poll_if_work_pending(
                &ctx.app,
                &ctx.controller,
                &ctx.canvas,
                &job_timer,
                &toast_timer,
            );
        }
    });
    forward!(shell.on_frame_warning_secondary_pressed, ctx, move || {
        let mut controller = ctx.lock();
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
    });
    forward!(shell.on_frame_warning_tertiary_pressed, ctx, move || {
        record_gallery_input();
        ctx.lock().new_project_instead();
    });
    forward!(shell.on_divergence_discarded, ctx, move || {
        ctx.lock().discard_fused();
        if let Some(app) = ctx.app.upgrade() {
            push_projects(&app, &ctx.controller);
            repaint(&app, &ctx.controller, &ctx.canvas);
        }
    });
    shell.on_divergence_kept({
        let ctx = ctx.clone();
        let toast_timer = toast_timer.clone();
        move || {
            ctx.lock().keep_fused();
            if let Some(app) = ctx.app.upgrade() {
                push_projects(&app, &ctx.controller);
                repaint(&app, &ctx.controller, &ctx.canvas);
                push_toast(&app, &ctx.controller, &toast_timer);
            }
        }
    });
    forward!(shell.on_rail_close_cancelled, ctx, move || {
        ctx.dispatch_gallery(|controller| {
            controller.rail_close_cancelled();
        });
    });
    forward!(shell.on_rail_close_confirmed, ctx, move || {
        ctx.dispatch_gallery(AppController::rail_close_confirmed);
    });
    forward!(shell.on_merge_cancelled, ctx, move || {
        ctx.dispatch_gallery(AppController::cancel_merge);
    });
    shell.on_merge_confirmed({
        let ctx = ctx.clone();
        let job_timer = job_timer.clone();
        let toast_timer = toast_timer.clone();
        move || {
            ctx.dispatch_gallery(|controller| {
                // The scan reports back through `ImportReady`.
                controller.confirm_merge();
            });
            poll_if_work_pending(
                &ctx.app,
                &ctx.controller,
                &ctx.canvas,
                &job_timer,
                &toast_timer,
            );
        }
    });
    forward!(shell.on_close_guard_cancelled, ctx, move || {
        ctx.dispatch_gallery(|controller| {
            controller.close_guard_cancelled();
        });
    });
    shell.on_close_guard_secondary_pressed({
        let guard = GuardSave {
            controller: ctx.controller.clone(),
            canvas: ctx.canvas.clone(),
            app_weak: ctx.app.clone(),
            job_timer: job_timer.clone(),
            toast_timer: toast_timer.clone(),
        };
        move || {
            record_gallery_input();
            guard.clone().secondary();
        }
    });
    shell.on_close_guard_confirmed({
        let ctx = ctx.clone();
        let job_timer = job_timer.clone();
        let toast_timer = toast_timer.clone();
        move || {
            ctx.dispatch_gallery(AppController::close_guard_confirmed);
            poll_if_work_pending(
                &ctx.app,
                &ctx.controller,
                &ctx.canvas,
                &job_timer,
                &toast_timer,
            );
        }
    });
    push_control_shortcuts(app, &controller.lock().unwrap());
    push_calculator(app, &controller.lock().unwrap());
    push_analytics(app, &controller.lock().unwrap());
    forward!(shell.on_analytics_toggled, ctx, move || {
        ctx.dispatch_gallery(|controller| {
            controller.toggle_analytics();
        });
    });
    forward!(shell.on_calculator_toggled, ctx, move || {
        ctx.dispatch_gallery(|controller| {
            controller.toggle_calculator();
        });
    });
    forward!(shell.on_calculator_optics_chosen, ctx, move |variant| {
        ctx.dispatch_gallery(|controller| {
            controller.calculator_set_optics(variant.as_str());
        });
    });
    forward!(shell.on_calculator_field_edited, ctx, move |slot, text| {
        ctx.dispatch_gallery(|controller| {
            controller.calculator_edit(usize::try_from(slot).unwrap_or_default(), text.as_str());
        });
    });
    forward!(shell.on_calculator_apply_requested, ctx, move || {
        ctx.dispatch_gallery(AppController::calculator_apply);
    });
    // The projects overlay: the tab strip's own toggle, the gallery's
    // scroll -- `FFScrollbar`'s twin wiring above -- and its cards' own
    // click-through.
    forward!(shell.on_projects_overlay_toggled, ctx, move || {
        ctx.dispatch_gallery(|controller| {
            controller.toggle_projects_overlay();
        });
    });
    // The rail's own actions: New/Open reuse the picker any other open path
    // uses; Close closes whichever tab is active, the same as `Ctrl+W` would.
    shell.on_projects_new_project_requested({
        let ctx = ctx.clone();
        let load_timer = load_timer.clone();
        move || {
            record_gallery_input();
            open_from_picker(
                &ctx.controller,
                &ctx.canvas,
                &ctx.app,
                &load_timer,
                DialogRequest::Entry,
            )
        }
    });
    shell.on_projects_open_project_requested({
        let ctx = ctx.clone();
        let load_timer = load_timer.clone();
        move || {
            record_gallery_input();
            open_from_picker(
                &ctx.controller,
                &ctx.canvas,
                &ctx.app,
                &load_timer,
                DialogRequest::Project,
            )
        }
    });
    shell.on_projects_save_project_requested({
        let ctx = ctx.clone();
        let toast_timer = toast_timer.clone();
        move || {
            record_gallery_input();
            save_active_project(&ctx.controller, &ctx.canvas, &ctx.app, &toast_timer)
        }
    });
    forward!(shell.on_projects_close_project_requested, ctx, move || {
        ctx.dispatch_gallery(|controller| {
            if let Some(i) = controller.active_project() {
                controller.request_close(i);
            }
        });
    });
    forward!(shell.on_projects_card_clicked, ctx, move |i| {
        ctx.dispatch_gallery(|controller| {
            controller.select_gallery_card(i as usize);
        })
    });
    shell.on_projects_recent_clicked({
        let ctx = ctx.clone();
        let load_timer = load_timer.clone();
        move |i| {
            record_gallery_input();
            open_recent(
                &ctx.controller,
                &ctx.canvas,
                &ctx.app,
                &load_timer,
                i as usize,
            );
        }
    });
    forward!(shell.on_projects_card_close_clicked, ctx, move |i| {
        ctx.dispatch_gallery(|controller| {
            controller.request_close(i as usize);
        })
    });
    forward!(
        shell.on_projects_card_drag_pointer,
        ctx,
        move |i, kind, x, y| {
            ctx.dispatch_gallery(|controller| {
                controller.card_drag_pointer(i as usize, pointer_kind(kind), x, y);
            })
        }
    );
    // `Run again` re-runs that one card's own kept request off the worker
    // thread the same way `fuse-requested`/`retry-requested` do; `Locate
    // frames…` needs the folder picker, which only this event-loop-thread
    // callback can call.
    shell.on_projects_card_action_clicked({
        let ctx = ctx.clone();
        let job_timer = job_timer.clone();
        let toast_timer = toast_timer.clone();
        move |i| {
            let i = i as usize;
            let kind = ctx.lock().gallery_failure_kind(i);
            match kind {
                Some("sources-missing") => {
                    record_gallery_input();
                    let tab_id = ctx.lock().tab_id_at(i);
                    if let Some(tab_id) = tab_id {
                        locate_from_picker(&ctx.controller, &ctx.app, move |c, folder| {
                            c.locate_frames(LocateTarget::Tab(tab_id), folder);
                        });
                    }
                }
                Some("failed") | Some("cancelled") => {
                    record_surface_input(InputSurface::Other);
                    let started = ctx.lock().run_gallery_action(i);
                    if started {
                        start_job_timer(
                            ctx.app.clone(),
                            ctx.controller.clone(),
                            ctx.canvas.clone(),
                            job_timer.clone(),
                            toast_timer.clone(),
                        );
                    }
                }
                _ => record_direct_input(),
            }
        }
    });
    forward!(shell.on_gallery_scrolled, ctx, move |delta| {
        record_gallery_input();
        ctx.lock().scroll_gallery(delta)
    });
    forward!(shell.on_gallery_scrollbar_pointer, ctx, move |kind, y| {
        record_gallery_input();
        let kind = pointer_kind(kind);
        ctx.lock().gallery_scrollbar_pointer(kind, y);
    });
    forward!(shell.on_gallery_scrollbar_dragged, ctx, move |y| {
        record_gallery_input();
        ctx.lock().gallery_scrollbar_dragged(y)
    });
    forward!(
        shell.on_gallery_viewport_height_changed,
        ctx,
        move |height| {
            record_layout_callback();
            ctx.lock().set_gallery_viewport_height(height)
        }
    );
    forward!(shell.on_gallery_width_changed, ctx, move |width| {
        record_layout_callback();
        ctx.lock().set_gallery_width(width);
        if let Some(app) = ctx.app.upgrade() {
            push_projects_overlay(&app, &ctx.lock());
        }
    });
    // A `changed` handler never fires for the initial value -- the
    // gallery's first measurement is read here once, the same reason
    // `tab_region_width` is (above).
    controller
        .lock()
        .unwrap()
        .set_gallery_width(app.get_gallery_width());

    shell.on_images_frame_drag_pointer({
        let ctx = ctx.clone();
        let preview_timer = preview_timer.clone();
        move |i, kind, y| {
            record_images_input();
            let kind = pointer_kind(kind);
            let captured = {
                let mut controller = ctx.lock();
                if let Some(frame) = controller.image_row_frame(i as usize) {
                    controller.frame_drag_pointer(frame, kind, y);
                }
                controller.drag_capture_active()
            };
            if !captured {
                preview_timer.stop();
            } else if !preview_timer.running() {
                start_drag_autoscroll(&preview_timer, &ctx.app, &ctx.controller);
            }
            if let Some(app) = ctx.app.upgrade() {
                push_images_panel(&app, &ctx.lock());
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

/// Edits the rig settings column called `name`. An unknown name edits nothing
/// but still counts as a settings edit.
fn edit_column(
    controller: &mut AppController,
    name: &str,
    edit: impl FnOnce(&mut RigEditor, Column),
) {
    controller.edit_rig_settings(|editor| {
        if let Some(column) = Column::named(name) {
            edit(editor, column);
        }
    });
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
    let rows: Vec<(String, String, String)> = controller
        .resume_list()
        .into_iter()
        .map(|(when, key, progress)| (when, key, texts::render(app, &progress)))
        .collect();
    let [titles, keys, notes] = columns(&rows);
    app.global::<Shell>().set_resume_list_titles(titles);
    app.global::<Shell>().set_resume_list_keys(keys);
    app.global::<Shell>().set_resume_list_notes(notes);
    app.global::<Shell>()
        .set_resume_list_selected(controller.resume_list_selected().into());
    app.global::<Shell>()
        .set_resume_list_open(controller.resume_list_open());
}

/// Pushes the refusal, fingerprint-mismatch and missing-sources dialogs'
/// own state -- every place any of the three can newly show or close.
fn push_project_dialogs(app: &AppWindow, controller: &AppController) {
    match controller.mismatch_copy() {
        Some((body, file_name)) => {
            app.global::<Shell>().set_mismatch_context(file_name.into());
            app.global::<Shell>()
                .set_mismatch_body(crate::texts::render(app, &body).into());
            app.global::<Shell>().set_mismatch_open(true);
        }
        None => app.global::<Shell>().set_mismatch_open(false),
    }
    match controller.sources_notice() {
        Some((body, file_name)) => {
            app.global::<Shell>()
                .set_sources_missing_context(file_name.into());
            app.global::<Shell>()
                .set_sources_missing_body(crate::texts::render(app, &body).into());
            app.global::<Shell>().set_sources_missing_open(true);
        }
        None => app.global::<Shell>().set_sources_missing_open(false),
    }
    app.global::<Shell>()
        .set_refusal_title(optional_words(app, controller.refusal_title()));
    app.global::<Shell>()
        .set_refusal_body(optional_words(app, controller.last_refusal()));
    let (dismiss, confirm) = match controller.refusal_action() {
        Some(RefusalAction::PickFolder) => {
            (TextKey::RefusalCancel, Some(TextKey::RefusalChooseFolder))
        }
        Some(RefusalAction::LocateTab(_)) => (TextKey::RefusalCancel, Some(TextKey::FindFrames)),
        Some(RefusalAction::Close) | None => (TextKey::RefusalClose, None),
        Some(RefusalAction::Acknowledge) => (TextKey::RefusalOk, None),
    };
    let word = |key| crate::texts::render(app, &Text::new(key));
    app.global::<Shell>()
        .set_refusal_dismiss_label(word(dismiss).into());
    app.global::<Shell>()
        .set_refusal_confirm_label(confirm.map(word).unwrap_or_default().into());
    app.global::<Shell>()
        .set_refusal_dismiss_tooltip(crate::texts::button_tooltip(app, Some(dismiss)));
    app.global::<Shell>()
        .set_refusal_confirm_tooltip(crate::texts::button_tooltip(app, confirm));
    app.global::<Shell>()
        .set_refusal_closable(controller.refusal_action() == Some(RefusalAction::Acknowledge));
}

/// Pushes the export modal's own state -- every place it can newly open,
/// change stage or close. `pub` so a test can call it directly, the same
/// reason [`push_projects`] is.
pub fn push_export_dialog(app: &AppWindow, controller: &AppController) {
    app.global::<Shell>()
        .set_export_open(controller.export_open());
    app.global::<Shell>()
        .set_export_context(optional_words(app, controller.export_copy()));
    app.global::<Shell>()
        .set_export_stage(controller.export_stage().into());
    app.global::<Shell>()
        .set_export_can_locate(controller.export_can_locate());
    let lines: Vec<slint::SharedString> = controller
        .export_refusal_lines()
        .iter()
        .map(|line| crate::texts::render(app, line).into())
        .collect();
    app.global::<Shell>()
        .set_export_refusal_lines(slint::ModelRc::new(slint::VecModel::from(lines)));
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
    app.global::<Shell>()
        .set_export_format_segments(retained_strings(
            Some(app.global::<Shell>().get_export_format_segments()),
            &view.segments,
        ));
    app.global::<Shell>()
        .set_export_format_selected(view.selected.as_str().into());
    app.global::<Shell>()
        .set_export_settings_heading(crate::texts::render(app, &view.heading).into());
    app.global::<Shell>()
        .set_export_settings_note(crate::texts::render(app, &view.note).into());
    let labels: Vec<String> = view
        .labels
        .iter()
        .map(|(schema, id, english)| {
            crate::texts::param_label(app, schema, id, english).to_string()
        })
        .collect();
    app.global::<Shell>().set_export_labels(retained_strings(
        Some(app.global::<Shell>().get_export_labels()),
        &labels,
    ));
    let existing = app.global::<Shell>().get_export_rows();
    let rows: Vec<ExportRowView> = view
        .rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let live = existing.row_data(i);
            let row = word_row(app, row);
            ExportRowView {
                id: row.id.as_str().into(),
                label: row.label.as_str().into(),
                help: row.help.as_str().into(),
                value_text: row.value_text.as_str().into(),
                fraction: row.fraction,
                choices: retained_strings(live.as_ref().map(|r| r.choices.clone()), &row.choices),
                choice_ids: retained_strings(live.map(|r| r.choice_ids), &row.choice_ids),
                selected: row.selected.as_str().into(),
                open: row.menu_open,
            }
        })
        .collect();
    let updates = sync_rows(existing, rows, |model| {
        app.global::<Shell>().set_export_rows(model)
    });
    record_timing(TimingCounter::RowUpdates, updates as u64);
    app.global::<Shell>().set_export_open_menu(
        view.rows
            .iter()
            .find(|row| row.menu_open)
            .map_or("", |row| row.id.as_str())
            .into(),
    );
    app.global::<Shell>()
        .set_export_slider_group(view.slider_group);
    app.global::<Shell>().set_export_metadata_on(view.metadata);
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
            app.global::<Shell>().set_mode(mode.into());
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
            app.global::<Shell>().set_dock_tab(tab.into());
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
        ShellEvent::ProjectsChanged => {
            push_projects(app, controller);
            push_project_dialogs(app, &controller.lock().unwrap());
            push_analytics(app, &controller.lock().unwrap());
            refresh_toast(app, controller);
        }
        ShellEvent::TabScrollChanged => push_tab_scroll(app, &controller.lock().unwrap()),
        ShellEvent::QuestionRaised(question) => push_question(app, &question),
        ShellEvent::MismatchRaised => push_project_dialogs(app, &controller.lock().unwrap()),
        ShellEvent::EntryRefused => {
            app.global::<Shell>().set_refusal_open(true);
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
            // Fuse needs two frames.
            push_job(app, &controller.job_view());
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
            app.global::<Shell>()
                .set_projects_save_enabled(controller.save_enabled());
            push_images_panel(app, &controller);
            push_analytics_selection(app, &controller);
        }
        ShellEvent::EditorChanged => {
            let controller = controller.lock().unwrap();
            push_editor_toolbar(app, &controller);
            app.global::<Shell>()
                .set_projects_save_enabled(controller.save_enabled());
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
            app.global::<Shell>()
                .set_gallery_scroll_y(controller.lock().unwrap().gallery_scroll_y());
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
                    app.global::<Shell>().set_refusal_open(true);
                    let controller = controller.lock().unwrap();
                    push_project_dialogs(app, &controller);
                    push_brush_cursor(app, &controller);
                }
                None => {}
            }
            push_busy(app, &controller.lock().unwrap());
        }
        // A save worker's result is ready: settle it, then show its toast and
        // the busy indicator, tabs and canvas it changed.
        ShellEvent::SaveReady => {
            if let Some(canvas) = window_canvas()
                && let Some(toast_timer) = TOAST_SLOT.with(|slot| slot.borrow().upgrade())
            {
                publish_saved(app, controller, &canvas, &toast_timer);
            }
        }
        // A region-render worker parked its regions: install them and repaint.
        ShellEvent::RegionRenderReady => {
            if let Some(canvas) = window_canvas() {
                settle_region_renders(app, controller, &canvas);
            }
        }
        // A checkpoint-render, edit-session, origin-readers or focus peaking
        // worker parked its result: settle it and repaint.
        ShellEvent::EditSessionReady
        | ShellEvent::OriginReadersReady
        | ShellEvent::FocusPeakingReady
        | ShellEvent::CheckpointRenderReady => {
            if let Some(canvas) = window_canvas() {
                settle_completion(app, controller, &canvas, &event);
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
            {
                let mut controller = controller.lock().unwrap();
                controller.settle_locate();
                push_projects_overlay(app, &controller);
                push_project_dialogs(app, &controller);
                // A refused export waiting on this same verification may
                // have just been retried (`AppController::retry_export`).
                push_export_dialog(app, &controller);
            }
            // The frames it opened or relocated reach the panes on a repaint.
            if let Some(canvas) = window_canvas() {
                repaint(app, controller, &canvas);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    // tier: synthetic; layer: GUI view
    #[test]
    fn a_question_over_mixed_file_kinds_reaches_the_window() {
        crate::window_language::init_test_window();
        let app = super::AppWindow::new().unwrap();
        for mixed_kinds in [true, false] {
            super::push_question(
                &app,
                &super::GroupingQuestion {
                    root: std::path::PathBuf::new(),
                    stack_sizes: vec![1, 1],
                    kinds: vec!["manual", "manual"],
                    project_count: 2,
                    mixed_kinds,
                },
            );
            assert_eq!(
                app.global::<Shell>().get_question_mixed_kinds(),
                mixed_kinds
            );
        }
    }

    use focusforge_ui::Shell;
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

    // tier: synthetic; layer: GUI controller
    #[test]
    fn scroll_event_log_records_each_scroll_and_pinch_as_delivered() {
        use super::winit::dpi::PhysicalPosition;
        use super::winit::event::{DeviceId, MouseScrollDelta, TouchPhase, WindowEvent};
        let started = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(250))
            .unwrap();
        let window = super::WindowId::from(7);
        let device_id = DeviceId::dummy();
        let record = |event: WindowEvent| super::input_record(Some(started), window, &event);

        for (delta, phase, form, x, y) in [
            (
                MouseScrollDelta::LineDelta(0.0, 1.0),
                TouchPhase::Moved,
                "line",
                0.0,
                1.0,
            ),
            (
                MouseScrollDelta::LineDelta(0.1, -0.3),
                TouchPhase::Started,
                "line",
                f64::from(0.1_f32),
                f64::from(-0.3_f32),
            ),
            (
                MouseScrollDelta::LineDelta(0.0, 0.0),
                TouchPhase::Ended,
                "line",
                0.0,
                0.0,
            ),
            (
                MouseScrollDelta::PixelDelta(PhysicalPosition::new(-2.25, 40.125)),
                TouchPhase::Cancelled,
                "pixel",
                -2.25,
                40.125,
            ),
        ] {
            let got = record(WindowEvent::MouseWheel {
                device_id,
                delta,
                phase,
            })
            .expect("a scroll is recorded");
            assert!(got.elapsed_ms >= 250.0, "{}", got.elapsed_ms);
            assert_eq!(
                got,
                super::InputRecord {
                    kind: "scroll",
                    form: Some(form),
                    x: Some(x),
                    y: Some(y),
                    delta: None,
                    phase,
                    window: format!("{window:?}"),
                    device: format!("{device_id:?}"),
                    elapsed_ms: got.elapsed_ms,
                }
            );
        }

        let got = record(WindowEvent::PinchGesture {
            device_id,
            delta: -0.015625,
            phase: TouchPhase::Moved,
        })
        .expect("a pinch is recorded");
        assert_eq!(
            got,
            super::InputRecord {
                kind: "pinch",
                form: None,
                x: None,
                y: None,
                delta: Some(-0.015625),
                phase: TouchPhase::Moved,
                window: format!("{window:?}"),
                device: format!("{device_id:?}"),
                elapsed_ms: got.elapsed_ms,
            }
        );

        let cursor = WindowEvent::CursorMoved {
            device_id,
            position: PhysicalPosition::new(3.0, 4.0),
        };
        assert_eq!(record(cursor), None);
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn scroll_event_log_switch_is_on_for_the_value_1_only() {
        use super::winit::event::{DeviceId, MouseScrollDelta, TouchPhase, WindowEvent};
        let scroll = WindowEvent::MouseWheel {
            device_id: DeviceId::dummy(),
            delta: MouseScrollDelta::LineDelta(0.0, 1.0),
            phase: TouchPhase::Moved,
        };
        for (value, on) in [
            (None, false),
            (Some(""), false),
            (Some("0"), false),
            (Some("true"), false),
            (Some("1"), true),
        ] {
            let started = super::input_log_start(value.map(std::ffi::OsStr::new));
            assert_eq!(started.is_some(), on, "{value:?}");
            let record = super::input_record(started, super::WindowId::from(7), &scroll);
            assert_eq!(record.is_some(), on, "{value:?}");
        }
    }

    /// [`super::trackpad_pan_scale`] for an event with no swipe before it.
    fn lone_pan_scale(
        delta: super::winit::event::MouseScrollDelta,
        macos: bool,
        x11: bool,
    ) -> Option<f32> {
        super::trackpad_pan_scale(&delta, macos, x11, &mut None, std::time::Instant::now())
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn scroll_source_off_x11_is_a_trackpad_only_for_a_pixel_delta_on_macos() {
        use super::winit::dpi::PhysicalPosition;
        use super::winit::event::MouseScrollDelta::{LineDelta, PixelDelta};
        let pixel = |x, y| PixelDelta(PhysicalPosition::new(x, y));
        for (delta, on_macos) in [
            (pixel(0.0, 40.0), Some(1.0)),
            (pixel(-2.25, 0.514), Some(1.0)),
            (pixel(0.0, 0.0), Some(1.0)),
            (LineDelta(0.0, 1.0), None),
            (LineDelta(0.125, -0.514), None),
        ] {
            assert_eq!(
                lone_pan_scale(delta, true, false),
                on_macos,
                "{delta:?} on macOS"
            );
            // Windows and native Wayland.
            assert_eq!(lone_pan_scale(delta, false, false), None, "{delta:?}");
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn scroll_source_under_x11_is_a_trackpad_for_a_line_delta_off_the_eighth_grid() {
        use super::winit::dpi::PhysicalPosition;
        use super::winit::event::MouseScrollDelta::{LineDelta, PixelDelta};
        // Slint makes 60 px of a line and the finger travelled 10.
        let sixth = Some(1.0 / 6.0);
        for (delta, expected) in [
            (LineDelta(0.0, -0.514453), sixth),
            (LineDelta(2.69, 0.0), sixth),
            (LineDelta(0.0113, 0.125), sixth),
            (LineDelta(0.0, 1.0), None),
            (LineDelta(0.0, -3.0), None),
            (LineDelta(0.125, 0.0), None),
            (LineDelta(-0.25, 1.125), None),
            (LineDelta(-0.0, 0.0), None),
            (PixelDelta(PhysicalPosition::new(0.3, 7.1)), None),
        ] {
            assert_eq!(lone_pan_scale(delta, false, true), expected, "{delta:?}");
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn scroll_source_under_x11_stays_the_trackpad_through_a_swipe() {
        use super::winit::event::MouseScrollDelta::LineDelta;
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let mut swipe = None;
        let mut scale = |y, at_ms| {
            let now = start + Duration::from_millis(at_ms);
            super::trackpad_pan_scale(&LineDelta(0.0, y), false, true, &mut swipe, now)
        };
        let sixth = Some(1.0 / 6.0);
        assert_eq!(scale(0.3, 0), sixth);
        assert_eq!(scale(1.0, 11), sixth, "a whole line inside the swipe");
        assert_eq!(scale(0.0, 140), sixth, "the lift");
        assert_eq!(scale(0.25, 499), sixth);
        // Only a delta off the grid extends the swipe.
        assert_eq!(scale(1.0, 500), None);
        assert_eq!(scale(0.3, 2000), sixth);
        assert_eq!(scale(0.125, 2349), sixth, "after the longest rest");
    }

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

        crate::window_language::init_test_window();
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

        app.global::<Shell>()
            .invoke_images_frame_excluded_toggled(0);
        app.global::<Shell>().invoke_frame_warning_cancelled();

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
        app.global::<Shell>()
            .invoke_images_viewport_scrolled(crate::images::ROW_HEIGHT);
        app.global::<Shell>()
            .invoke_images_viewport_scrolled(crate::images::ROW_HEIGHT);
        app.global::<Shell>()
            .invoke_images_frame_excluded_toggled(0);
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

        crate::window_language::init_test_window();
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

        app.global::<Shell>().invoke_checkpoint_scrolled(40.0);
        app.global::<Shell>()
            .invoke_checkpoint_scrollbar_pointer(0, 5.0);
        app.global::<Shell>()
            .invoke_checkpoint_scrollbar_dragged(9.0);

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
            crate::window_language::init_test_window();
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

        rig.app.global::<Shell>().set_project_tabs(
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
    fn images_changed_moves_fuse_with_the_frame_count() {
        crate::window_language::init_test_window();
        let app = super::AppWindow::new().unwrap();
        let mut controller = AppController::new();
        let frames = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-64/frames");
        if let Some(load) = controller.open_paths(&[frames]) {
            load.join().expect("the load worker did not panic");
        }
        controller.settle_open().expect("the fixture load settles");
        super::push_job(&app, &controller.job_view());
        assert!(app.global::<Shell>().get_fuse_enabled());
        while controller.fuse_enabled() {
            controller.remove_frame(1);
        }

        let controller = Arc::new(Mutex::new(controller));
        super::perform(&app, &controller, ShellEvent::ImagesChanged);

        assert!(!app.global::<Shell>().get_fuse_enabled());
    }

    #[test]
    fn a_refused_merge_pops_up_with_ok_and_a_close_control() {
        use i_slint_backend_testing::{AccessibleRole, ElementHandle};
        use slint::platform::WindowEvent;

        crate::window_language::init_test_window();
        let app = super::AppWindow::new().unwrap();
        app.window().set_size(slint::PhysicalSize::new(1100, 700));
        let mut controller = AppController::new();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        for folder in ["mantis-64/frames", "panasonic-lx7-rw2"] {
            if let Some(load) = controller.open_paths(&[fixtures.join(folder)]) {
                load.join().expect("the load worker did not panic");
            }
            controller.settle_open().expect("the fixture load settles");
        }
        controller.toggle_projects_overlay();
        let controller = Arc::new(Mutex::new(controller));
        let _installed = super::install(
            &app,
            controller.clone(),
            std::rc::Rc::new(std::cell::RefCell::new(super::Canvas::default())),
            std::rc::Rc::new(std::cell::RefCell::new(None)),
        );
        let settle =
            || i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_secs(1));
        let click = |control: &str| {
            let shown: Vec<_> = ElementHandle::find_by_accessible_label(&app, control)
                .filter(|element| element.accessible_role() == Some(AccessibleRole::Button))
                .collect();
            assert_eq!(shown.len(), 1, "{control}");
            let (origin, size) = (shown[0].absolute_position(), shown[0].size());
            let position = slint::LogicalPosition::new(
                origin.x + size.width / 2.0,
                origin.y + size.height / 2.0,
            );
            let button = slint::platform::PointerEventButton::Left;
            for event in [
                WindowEvent::PointerMoved { position },
                WindowEvent::PointerPressed { position, button },
                WindowEvent::PointerReleased { position, button },
            ] {
                app.window().dispatch_event(event);
            }
        };

        for control in ["OK", "Close dialog", "Escape"] {
            controller.lock().unwrap().request_merge(1, 0);
            super::perform(&app, &controller, ShellEvent::EntryRefused);
            settle();
            if control == "Escape" {
                app.window().dispatch_event(WindowEvent::KeyPressed {
                    text: slint::platform::Key::Escape.into(),
                });
            } else {
                click(control);
            }
            settle();

            let controller = controller.lock().unwrap();
            assert!(!controller.modal_open(), "{control}");
            assert!(controller.projects_overlay_open(), "{control}");
            assert!(!app.global::<Shell>().get_refusal_open(), "{control}");
        }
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

    /// Both ways of accepting a project whose frames changed show its source
    /// frame and saved result at once, as selecting its tab does.
    #[test]
    fn accepting_a_changed_project_fills_both_panes() {
        const NAME: &str = "bridge::tests::accepting_a_changed_project_fills_both_panes";
        if runs_in_child(NAME) {
            return;
        }
        let rig = DragRig::new();
        let frames = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-64/frames");
        let open = |path: &Path| {
            let mut controller = rig.controller.lock().unwrap();
            if let Some(load) = controller.open_paths(&[path.to_path_buf()]) {
                load.join().expect("the load worker did not panic");
            }
            controller.settle_open().expect("the load settles");
        };
        open(&frames);
        let shell = rig.app.global::<Shell>();
        for find_frames in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let originals = dir.path().join("originals");
            std::fs::create_dir(&originals).unwrap();
            let sources = ["changed-00.tif", "changed-01.tif"].map(|name| {
                std::fs::copy(frames.join("00.tif"), originals.join(name)).unwrap();
                std::fs::copy(frames.join("00.tif"), dir.path().join(name)).unwrap();
                dir.path().join(name)
            });
            let project = crate::controller::tests::seal_project_with_sources(dir.path(), &sources);
            // Written, not copied: a copy keeps the other frame's modification
            // time on Windows, and with the same size the stamp may not move.
            std::fs::write(&sources[1], std::fs::read(frames.join("01.tif")).unwrap()).unwrap();

            shell.invoke_tab_selected(0);
            assert_eq!(shell.get_frame_label(), "00.tif");
            assert!(rig.canvas.borrow().tab().is_none(), "an unfused stack");
            open(&project);
            assert!(rig.controller.lock().unwrap().pending_mismatch().is_some());
            if find_frames {
                let verify = rig
                    .controller
                    .lock()
                    .unwrap()
                    .locate_frames(crate::entry::LocateTarget::Mismatch, originals);
                verify
                    .expect("the folder check starts")
                    .join()
                    .expect("the folder check did not panic");
                super::perform(&rig.app, &rig.controller, ShellEvent::LocateReady);
            } else {
                shell.invoke_mismatch_open_anyway();
            }

            assert_eq!(
                shell.get_frame_label(),
                "changed-00.tif",
                "source pane, find_frames={find_frames}"
            );
            // The saved result renders on a worker, whose completion repaints.
            while !rig.controller.lock().unwrap().settle_checkpoint_render() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            super::perform(&rig.app, &rig.controller, ShellEvent::CheckpointRenderReady);
            assert!(
                rig.canvas.borrow().tab().is_some(),
                "result pane, find_frames={find_frames}"
            );
        }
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
                PaneSource::Frame => rig.app.global::<Shell>().invoke_frame_undock_requested(),
                PaneSource::Composite => rig
                    .app
                    .global::<Shell>()
                    .invoke_composite_undock_requested(),
            }
            let window = super::COMPARISON_WINDOW
                .with(|slot| slot.borrow().as_ref().cloned())
                .expect("the detached window is kept");
            window
                .window()
                .set_size(slint::LogicalSize::new(820.0, 600.0));
            let title = match pane {
                PaneSource::Frame => "Waiting for the first frame",
                PaneSource::Composite => "The composite builds up here",
            };
            let shows_card = || {
                ElementHandle::find_by_accessible_label(&*window, title)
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

        rig.app
            .global::<Shell>()
            .invoke_appearance_reduce_motion_toggled(false);
        assert!(
            !detached
                .global::<super::comparison::Theme>()
                .get_reduce_motion()
        );
        assert_eq!(fade(), 150);

        rig.app
            .global::<Shell>()
            .invoke_appearance_reduce_motion_toggled(true);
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
        crate::window_language::init_test_window();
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
        let untouched = app.global::<Shell>().get_rig_editor();
        assert_eq!((untouched.footer.as_str(), untouched.can_save), ("", true));

        controller.edit_rig_settings(|editor| editor.edit_name("renamed"));
        super::push_rig(&app, &controller);
        let renamed = app.global::<Shell>().get_rig_editor();
        assert_eq!(
            renamed.footer.as_str(),
            "Capture running. Save under the same name."
        );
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
        crate::window_language::init_test_window();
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

        app.global::<Shell>()
            .invoke_rig_profile_chosen("first".into());
        assert_eq!(app.global::<Shell>().get_rig().name.as_str(), "first");
        app.global::<Shell>()
            .invoke_rig_profile_chosen("second".into());
        assert_eq!(app.global::<Shell>().get_rig().name.as_str(), "second");
        assert!(
            !app.global::<Shell>().get_rig().menu_open,
            "choosing closes the popover"
        );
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
        crate::window_language::init_test_window();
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
        app.global::<Shell>()
            .invoke_rig_profile_chosen("first".into());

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
                app.global::<Shell>().get_calculator_open(),
                app.global::<Shell>().get_analytics_open(),
                app.global::<Shell>().get_projects_overlay_open(),
                controller.lock().unwrap().notification_center_open(),
            );
            assert_ne!(shown, (false, false, false, false), "{overlay} opens");

            app.global::<Shell>().invoke_rig_settings_requested();

            assert!(
                app.global::<Shell>().get_rig_editor().open,
                "the editor opens over {overlay}"
            );
            assert!(
                !app.global::<Shell>().get_calculator_open(),
                "{overlay}: calculator"
            );
            assert!(
                !app.global::<Shell>().get_analytics_open(),
                "{overlay}: analytics"
            );
            assert!(
                !app.global::<Shell>().get_projects_overlay_open(),
                "{overlay}: projects"
            );
            assert!(
                !controller.lock().unwrap().notification_center_open(),
                "{overlay}: notification center"
            );
            app.global::<Shell>().invoke_rig_settings_closed();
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
        crate::window_language::init_test_window();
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

        app.global::<Shell>()
            .invoke_rig_profile_chosen("first".into());
        app.global::<Shell>().invoke_rig_settings_requested();
        assert_eq!(
            app.global::<Shell>().get_rig_editor().name.as_str(),
            "first"
        );

        // An unsaved edit is discarded, as Cancel discards it.
        app.global::<Shell>()
            .invoke_rig_name_edited("edited".into());
        assert_eq!(
            app.global::<Shell>().get_rig_editor().name.as_str(),
            "edited"
        );
        app.global::<Shell>()
            .invoke_rig_profile_chosen("second".into());
        let shown = app.global::<Shell>().get_rig_editor();
        assert!(
            shown.open && !shown.new,
            "the editor stays open on a saved profile"
        );
        assert_eq!(shown.name.as_str(), "second");
        assert_eq!(app.global::<Shell>().get_rig().name.as_str(), "second");

        // A new profile's draft is replaced the same way.
        app.global::<Shell>().invoke_rig_new_profile_requested();
        assert!(app.global::<Shell>().get_rig_editor().new);
        app.global::<Shell>()
            .invoke_rig_profile_chosen("first".into());
        let shown = app.global::<Shell>().get_rig_editor();
        assert!(
            shown.open && !shown.new,
            "the draft gives way to the chosen profile"
        );
        assert_eq!(shown.name.as_str(), "first");
    }
}
