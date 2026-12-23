// SPDX-License-Identifier: GPL-3.0-only

//! Two-finger gestures of a Windows precision touchpad. The window system's
//! event loop delivers them only as wheel turns, so DirectManipulation reads
//! the contacts and this module turns its viewport's reports into pinches.

use crate::input_map::{Pinch, PointerKind};

/// A content transform as DirectManipulation reports it: `m11, m12, m21, m22`,
/// then the translation in physical pixels.
pub type Transform = [f32; 6];

/// The transform of a viewport that has not moved.
pub const IDENTITY: Transform = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// How far from 1 the content's scale goes before a swipe is a pinch.
const SCALE_JITTER: f32 = 0.001;

/// The viewport states told apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Contacts move the content.
    Running,
    /// The content glides on after the contacts lifted.
    Inertia,
    /// At rest.
    Ready,
    /// Any other state.
    Other,
}

/// Turns one viewport's status and transform changes into the pinches of its
/// window. A swipe is a pinch of scale 1.
#[derive(Debug)]
pub struct Gestures {
    window: u64,
    running: Option<Gesture>,
    resetting: bool,
    /// Kind, scale and movement in physical pixels of each pinch not yet taken.
    waiting: Vec<(PointerKind, f32, (f32, f32))>,
}

/// The gesture running in a viewport.
#[derive(Debug)]
struct Gesture {
    /// The content's scale at the start.
    base: f32,
    /// The content's translation reported last.
    at: (f32, f32),
    /// The factor reported last.
    scale: f32,
    pinching: bool,
}

impl Gestures {
    /// The gestures of the window `window`.
    pub fn new(window: u64) -> Self {
        Gestures {
            window,
            running: None,
            resetting: false,
            waiting: Vec::new(),
        }
    }

    /// Takes the viewport's change to `status`, its content at `transform`.
    /// `true` asks for the content to be reset to [`IDENTITY`]; the reset's own
    /// reports then yield nothing.
    #[must_use]
    pub fn status(&mut self, status: Status, transform: Transform) -> bool {
        if self.resetting {
            self.resetting = status != Status::Ready;
            return false;
        }
        match status {
            Status::Inertia => {}
            // Also a new contact during a glide: the next gesture.
            Status::Running => {
                self.end();
                let [base, .., x, y] = transform;
                self.waiting.push((PointerKind::Down, 1.0, (0.0, 0.0)));
                self.running = Some(Gesture {
                    base,
                    at: (x, y),
                    scale: 1.0,
                    pinching: false,
                });
            }
            Status::Ready | Status::Other => self.end(),
        }
        self.resetting = status == Status::Ready && transform != IDENTITY;
        self.resetting
    }

    fn end(&mut self) {
        if let Some(gesture) = self.running.take() {
            self.waiting
                .push((PointerKind::Up, gesture.scale, (0.0, 0.0)));
        }
    }

    /// Takes a changed content transform.
    pub fn transform(&mut self, [m11, .., x, y]: Transform) {
        let Some(gesture) = &mut self.running else {
            return;
        };
        if self.resetting {
            return;
        }
        let scale = m11 / gesture.base;
        if !(scale > 0.0 && scale.is_finite()) {
            return;
        }
        if !gesture.pinching && (scale - 1.0).abs() > SCALE_JITTER {
            // A new gesture, so the zoom is anchored at the pointer and not
            // where the swipe took the image.
            self.waiting.push((PointerKind::Up, 1.0, (0.0, 0.0)));
            self.waiting.push((PointerKind::Down, 1.0, (0.0, 0.0)));
            gesture.pinching = true;
        }
        if gesture.pinching {
            // The translation of a pinch is the zoom's own: it stays within
            // 3 px of what scaling about the pointer gives, so it pans nothing.
            if scale != gesture.scale {
                gesture.scale = scale;
                self.waiting.push((PointerKind::Move, scale, (0.0, 0.0)));
            }
        } else if (x, y) != gesture.at {
            let moved = (x - gesture.at.0, y - gesture.at.1);
            gesture.at = (x, y);
            self.waiting.push((PointerKind::Move, 1.0, moved));
        }
    }

    /// Whether a reset is still reporting.
    pub fn resetting(&self) -> bool {
        self.resetting
    }

    /// Ends the wait for a reset: it failed, or a new contact took over.
    pub fn end_reset(&mut self) {
        self.resetting = false;
    }

    /// The pinches since the last call, with the pointer at `at` in physical
    /// pixels and movements in logical pixels at `scale_factor`.
    pub fn take(&mut self, (x, y): (f32, f32), scale_factor: f32) -> Vec<Pinch> {
        let window = self.window;
        self.waiting
            .drain(..)
            .map(|(kind, scale, (dx, dy))| Pinch {
                window,
                kind,
                scale,
                x,
                y,
                dx: dx / scale_factor,
                dy: dy / scale_factor,
            })
            .collect()
    }
}

#[cfg(windows)]
pub(crate) use system::Touchpad;

/// DirectManipulation per window, behind a window subclass.
#[cfg(windows)]
mod system {
    #![allow(unsafe_code)]

    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::rc::{Rc, Weak};
    use std::time::Duration;

    use focusforge_ui::{AppWindow, Shell};
    use slint::ComponentHandle as _;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::DirectManipulation::*;
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, VIRTUAL_KEY, VK_CONTROL, VK_MENU, VK_SHIFT,
    };
    use windows::Win32::UI::Input::Pointer::GetPointerType;
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        DM_POINTERHITTEST, GetCursorPos, POINTER_INPUT_TYPE, PT_TOUCHPAD, WM_DESTROY,
        WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
        WM_RBUTTONDOWN, WM_XBUTTONDOWN,
    };
    use windows_core::{Ref, implement};

    use super::{Gestures, IDENTITY, Status, Transform};
    use crate::bridge;

    const WM_MOUSELEAVE: u32 = 0x02A3;
    const SUBCLASS_ID: usize = 1;
    /// The viewport's edge, larger than any window, at the client origin.
    const RECT_SIZE: i32 = 10_000;
    /// How often the viewport is updated while it moves.
    const POLL: Duration = Duration::from_millis(16);

    thread_local! {
        /// The window procedure's way to its window's touchpad. It owns none,
        /// so the thread's end releases no COM object.
        static SUBCLASSED: RefCell<HashMap<isize, Weak<Touchpad>>> = Default::default();
    }

    /// Why a window gets no touchpad gestures.
    #[derive(Debug, thiserror::Error)]
    #[error("{call} failed: {source}")]
    pub(crate) struct SetupError {
        call: &'static str,
        source: windows_core::Error,
    }

    fn step<T>(call: &'static str, result: windows_core::Result<T>) -> Result<T, SetupError> {
        result.map_err(|source| SetupError { call, source })
    }

    /// One window's touchpad: its viewport and the gesture running in it.
    pub(crate) struct Touchpad {
        hwnd: HWND,
        window: u64,
        app: slint::Weak<AppWindow>,
        manager: IDirectManipulationManager,
        updates: IDirectManipulationUpdateManager,
        viewport: IDirectManipulationViewport,
        content: IDirectManipulationContent,
        cookie: Cell<Option<u32>>,
        timer: slint::Timer,
        gestures: RefCell<Gestures>,
        interacting: Cell<bool>,
        torn_down: Cell<bool>,
    }

    impl Touchpad {
        /// Sets the window `window` names up for touchpad contacts.
        pub(crate) fn set_up(
            window: u64,
            app: slint::Weak<AppWindow>,
        ) -> Result<Rc<Self>, SetupError> {
            let hwnd = HWND(window as usize as *mut std::ffi::c_void);
            // SAFETY: the event loop has initialized COM on this thread, the
            // window's own.
            let manager: IDirectManipulationManager = step("CoCreateInstance", unsafe {
                CoCreateInstance(&DirectManipulationManager, None, CLSCTX_INPROC_SERVER)
            })?;
            // SAFETY: a call on a live interface.
            let updates: IDirectManipulationUpdateManager =
                step("GetUpdateManager", unsafe { manager.GetUpdateManager() })?;
            // SAFETY: `hwnd` is a live window of this thread.
            let viewport: IDirectManipulationViewport = step("CreateViewport", unsafe {
                manager.CreateViewport(None, hwnd)
            })?;
            let configuration = DIRECTMANIPULATION_CONFIGURATION_INTERACTION
                | DIRECTMANIPULATION_CONFIGURATION_TRANSLATION_X
                | DIRECTMANIPULATION_CONFIGURATION_TRANSLATION_Y
                | DIRECTMANIPULATION_CONFIGURATION_TRANSLATION_INERTIA
                | DIRECTMANIPULATION_CONFIGURATION_SCALING;
            // SAFETY: calls on a live interface.
            unsafe {
                step(
                    "ActivateConfiguration",
                    viewport.ActivateConfiguration(configuration),
                )?;
                step(
                    "SetViewportOptions",
                    viewport.SetViewportOptions(DIRECTMANIPULATION_VIEWPORT_OPTIONS_MANUALUPDATE),
                )?;
            }
            // SAFETY: a call on a live interface.
            let content: IDirectManipulationContent =
                step("GetPrimaryContent", unsafe { viewport.GetPrimaryContent() })?;
            let pad = Rc::new(Touchpad {
                hwnd,
                window,
                app,
                manager,
                updates,
                viewport,
                content,
                cookie: Cell::new(None),
                timer: slint::Timer::default(),
                gestures: RefCell::new(Gestures::new(window)),
                interacting: Cell::new(false),
                torn_down: Cell::new(false),
            });
            let handler: IDirectManipulationViewportEventHandler =
                Handler(Rc::downgrade(&pad)).into();
            let rect = RECT {
                left: 0,
                top: 0,
                right: RECT_SIZE,
                bottom: RECT_SIZE,
            };
            // SAFETY: calls on live interfaces; `rect` outlives the call that
            // reads it.
            unsafe {
                pad.cookie.set(Some(step(
                    "AddEventHandler",
                    pad.viewport.AddEventHandler(Some(hwnd), &handler),
                )?));
                step("SetViewportRect", pad.viewport.SetViewportRect(&rect))?;
                step("Activate", pad.manager.Activate(hwnd))?;
                step("Enable", pad.viewport.Enable())?;
                step("Update", pad.updates.Update(None))?;
            }
            SUBCLASSED.with_borrow_mut(|all| all.insert(hwnd.0 as isize, Rc::downgrade(&pad)));
            // SAFETY: `subclass_proc` has the signature asked for and is called
            // on this thread only.
            step("SetWindowSubclass", unsafe {
                SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0).ok()
            })?;
            Ok(pad)
        }

        fn status(&self) -> Status {
            // SAFETY: a call on a live interface.
            status_of(unsafe { self.viewport.GetStatus() }.unwrap_or_default())
        }

        fn transform(&self) -> Option<Transform> {
            let mut matrix = IDENTITY;
            // SAFETY: the slice carries its own length.
            unsafe { self.content.GetContentTransform(&mut matrix) }.ok()?;
            Some(matrix)
        }

        /// Whether a touchpad gesture belongs to the image now: a contact is
        /// claimed, and a glide runs on, only then. Never while the trackpad
        /// gestures are off.
        fn wants_gesture(&self) -> bool {
            self.app
                .upgrade()
                .filter(|app| app.global::<Shell>().get_trackpad_gestures())
                .and_then(|app| bridge::touchpad_view(&app, self.window))
                .is_some_and(|(over_image, _)| over_image)
                && ![VK_SHIFT, VK_CONTROL, VK_MENU].into_iter().any(held)
        }

        /// Claims the contact `pointer` if it is a touchpad's on the image. One
        /// left unclaimed arrives as the wheel.
        fn hit_test(&self, pointer: u32) {
            if is_touchpad(pointer) && self.wants_gesture() {
                // SAFETY: a call on a live interface with the message's pointer.
                if let Err(error) = unsafe { self.viewport.SetContact(pointer) } {
                    tracing::debug!("touchpad contact not claimed: {error}");
                }
            }
        }

        fn stop_glide(&self) {
            if self.status() == Status::Inertia {
                // SAFETY: a call on a live interface.
                if let Err(error) = unsafe { self.viewport.Stop() } {
                    tracing::debug!("touchpad glide not stopped: {error}");
                }
            }
        }

        fn end_unwanted_glide(&self) {
            if self.status() == Status::Inertia && !self.wants_gesture() {
                self.stop_glide();
            }
        }

        fn poll(self: &Rc<Self>) {
            if self.timer.running() {
                return;
            }
            let pad = Rc::downgrade(self);
            self.timer.start(slint::TimerMode::Repeated, POLL, move || {
                if let Some(pad) = pad.upgrade() {
                    pad.tick();
                }
            });
        }

        /// Updates the viewport, which reports to the handler, then delivers
        /// what the reports amount to.
        fn tick(&self) {
            // SAFETY: a call on a live interface.
            if let Err(error) = unsafe { self.updates.Update(None) } {
                tracing::debug!("touchpad update failed: {error}");
            }
            self.end_unwanted_glide();
            self.deliver();
            if !self.interacting.get()
                && !self.gestures.borrow().resetting()
                && !matches!(self.status(), Status::Running | Status::Inertia)
            {
                self.timer.stop();
            }
        }

        fn deliver(&self) {
            let Some(app) = self.app.upgrade() else {
                return;
            };
            // A closed window's pinches find no target and are dropped.
            let scale_factor = bridge::touchpad_view(&app, self.window)
                .map_or(1.0, |(_, scale_factor)| scale_factor);
            let pinches = self
                .gestures
                .borrow_mut()
                .take(cursor(self.hwnd), scale_factor);
            for pinch in pinches {
                bridge::deliver_pinch(&app, pinch);
            }
        }

        fn status_changed(&self, current: DIRECTMANIPULATION_STATUS) {
            let transform = self.transform().unwrap_or(IDENTITY);
            let reset = self
                .gestures
                .borrow_mut()
                .status(status_of(current), transform);
            if reset {
                let size = RECT_SIZE as f32;
                // SAFETY: a call on a live interface.
                let result = unsafe { self.viewport.ZoomToRect(0.0, 0.0, size, size, false) };
                if let Err(error) = result {
                    tracing::debug!("touchpad viewport not reset: {error}");
                    self.gestures.borrow_mut().end_reset();
                }
            }
        }

        /// Releases the window. Each call fails harmlessly where the setup did
        /// not get that far.
        fn tear_down(&self) {
            if self.torn_down.replace(true) {
                return;
            }
            self.timer.stop();
            // Gone already while the thread ends.
            let _ = SUBCLASSED.try_with(|all| all.borrow_mut().remove(&(self.hwnd.0 as isize)));
            // SAFETY: calls on live interfaces; a destroyed window is refused.
            unsafe {
                let _ = RemoveWindowSubclass(self.hwnd, Some(subclass_proc), SUBCLASS_ID);
                let _ = self.viewport.Stop();
                if let Some(cookie) = self.cookie.take() {
                    let _ = self.viewport.RemoveEventHandler(cookie);
                }
                let _ = self.viewport.Abandon();
                let _ = self.manager.Deactivate(self.hwnd);
            }
        }
    }

    impl Drop for Touchpad {
        fn drop(&mut self) {
            self.tear_down();
        }
    }

    fn status_of(status: DIRECTMANIPULATION_STATUS) -> Status {
        match status {
            DIRECTMANIPULATION_RUNNING => Status::Running,
            DIRECTMANIPULATION_INERTIA => Status::Inertia,
            DIRECTMANIPULATION_READY => Status::Ready,
            _ => Status::Other,
        }
    }

    /// The pointer in the window's physical pixels.
    fn cursor(hwnd: HWND) -> (f32, f32) {
        let mut point = POINT::default();
        // SAFETY: `point` is a valid slot for both calls. A failure leaves
        // zeros.
        unsafe {
            let _ = GetCursorPos(&mut point);
            let _ = ScreenToClient(hwnd, &mut point);
        }
        (point.x as f32, point.y as f32)
    }

    fn held(key: VIRTUAL_KEY) -> bool {
        // SAFETY: takes any key code and reads the thread's input state.
        unsafe { GetKeyState(i32::from(key.0)) < 0 }
    }

    fn is_touchpad(pointer: u32) -> bool {
        let mut kind = POINTER_INPUT_TYPE::default();
        // SAFETY: `kind` is a valid slot. A failure leaves the default, no
        // touchpad.
        let _ = unsafe { GetPointerType(pointer, &mut kind) };
        kind == PT_TOUCHPAD
    }

    #[implement(
        IDirectManipulationViewportEventHandler,
        IDirectManipulationInteractionEventHandler,
        Agile = false
    )]
    struct Handler(Weak<Touchpad>);

    impl IDirectManipulationViewportEventHandler_Impl for Handler_Impl {
        fn OnViewportStatusChanged(
            &self,
            _viewport: Ref<IDirectManipulationViewport>,
            current: DIRECTMANIPULATION_STATUS,
            _previous: DIRECTMANIPULATION_STATUS,
        ) -> windows_core::Result<()> {
            if let Some(pad) = self.0.upgrade() {
                pad.status_changed(current);
            }
            Ok(())
        }

        fn OnViewportUpdated(
            &self,
            _viewport: Ref<IDirectManipulationViewport>,
        ) -> windows_core::Result<()> {
            Ok(())
        }

        fn OnContentUpdated(
            &self,
            _viewport: Ref<IDirectManipulationViewport>,
            _content: Ref<IDirectManipulationContent>,
        ) -> windows_core::Result<()> {
            if let Some(pad) = self.0.upgrade()
                && let Some(transform) = pad.transform()
            {
                pad.gestures.borrow_mut().transform(transform);
            }
            Ok(())
        }
    }

    impl IDirectManipulationInteractionEventHandler_Impl for Handler_Impl {
        fn OnInteraction(
            &self,
            _viewport: Ref<IDirectManipulationViewport2>,
            interaction: DIRECTMANIPULATION_INTERACTION_TYPE,
        ) -> windows_core::Result<()> {
            let Some(pad) = self.0.upgrade() else {
                return Ok(());
            };
            if interaction == DIRECTMANIPULATION_INTERACTION_BEGIN {
                pad.interacting.set(true);
                pad.gestures.borrow_mut().end_reset();
                pad.poll();
            } else if interaction == DIRECTMANIPULATION_INTERACTION_END {
                pad.interacting.set(false);
            }
            Ok(())
        }
    }

    /// A touchpad's hit test, and whatever ends a glide.
    unsafe extern "system" fn subclass_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        let pad = SUBCLASSED
            .try_with(|all| all.borrow().get(&(hwnd.0 as isize)).and_then(Weak::upgrade))
            .ok()
            .flatten();
        if let Some(pad) = &pad {
            match message {
                DM_POINTERHITTEST => pad.hit_test((wparam.0 & 0xFFFF) as u32),
                WM_MOUSEWHEEL | WM_MOUSEHWHEEL | WM_LBUTTONDOWN | WM_RBUTTONDOWN
                | WM_MBUTTONDOWN | WM_XBUTTONDOWN => pad.stop_glide(),
                WM_DESTROY => pad.tear_down(),
                _ => {}
            }
        }
        // SAFETY: the message goes on unchanged.
        let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
        // The event loop has moved the pointer by now.
        if let Some(pad) = &pad
            && matches!(message, WM_MOUSEMOVE | WM_MOUSELEAVE)
        {
            pad.end_unwanted_glide();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::input_map::PointerKind::{Down, Move, Up};

    const WINDOW: u64 = 7;
    const AT: (f32, f32) = (200.0, 300.0);

    fn moved(dx: f32, dy: f32) -> Transform {
        [1.0, 0.0, 0.0, 1.0, dx, dy]
    }

    fn scaled(scale: f32, dx: f32, dy: f32) -> Transform {
        [scale, 0.0, 0.0, scale, dx, dy]
    }

    /// The kind, scale and movement of each pinch taken.
    fn taken(gestures: &mut Gestures, scale_factor: f32) -> Vec<(PointerKind, f32, f32, f32)> {
        gestures
            .take(AT, scale_factor)
            .into_iter()
            .map(|pinch| {
                assert_eq!((pinch.window, pinch.x, pinch.y), (WINDOW, AT.0, AT.1));
                (pinch.kind, pinch.scale, pinch.dx, pinch.dy)
            })
            .collect()
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn touchpad_gesture_swipe_moves_add_up_in_logical_pixels() {
        for factor in [1.0, 1.25, 1.5] {
            let mut gestures = Gestures::new(WINDOW);
            assert!(!gestures.status(Status::Running, IDENTITY));
            gestures.transform(moved(30.0, -15.0));
            gestures.transform(moved(75.0, -45.0));
            gestures.transform(moved(75.0, -45.0));
            assert!(!gestures.status(Status::Inertia, moved(75.0, -45.0)));
            gestures.transform(moved(150.0, -90.0));
            assert!(gestures.status(Status::Ready, moved(150.0, -90.0)));

            assert_eq!(
                taken(&mut gestures, factor),
                [
                    (Down, 1.0, 0.0, 0.0),
                    (Move, 1.0, 30.0 / factor, -15.0 / factor),
                    (Move, 1.0, 45.0 / factor, -30.0 / factor),
                    (Move, 1.0, 75.0 / factor, -45.0 / factor),
                    (Up, 1.0, 0.0, 0.0),
                ],
                "scale factor {factor}"
            );
            assert_eq!(taken(&mut gestures, factor), [], "taken once");
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn touchpad_gesture_pinch_is_cumulative_and_leaves_the_pan_out() {
        let mut gestures = Gestures::new(WINDOW);
        assert!(!gestures.status(Status::Running, IDENTITY));
        gestures.transform(scaled(1.25, -50.0, -75.0));
        gestures.transform(scaled(1.5, -100.0, -150.0));
        gestures.transform(scaled(1.5, -103.0, -150.0));
        gestures.transform(scaled(0.75, 50.0, 75.0));
        assert!(gestures.status(Status::Ready, scaled(0.75, 50.0, 75.0)));

        assert_eq!(
            taken(&mut gestures, 1.25),
            [
                (Down, 1.0, 0.0, 0.0),
                (Up, 1.0, 0.0, 0.0),
                (Down, 1.0, 0.0, 0.0),
                (Move, 1.25, 0.0, 0.0),
                (Move, 1.5, 0.0, 0.0),
                (Move, 0.75, 0.0, 0.0),
                (Up, 0.75, 0.0, 0.0),
            ]
        );
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn touchpad_gesture_swipe_into_pinch_starts_a_new_gesture() {
        let mut gestures = Gestures::new(WINDOW);
        assert!(!gestures.status(Status::Running, IDENTITY));
        gestures.transform(moved(239.0, 0.0));
        // Within the jitter a swipe stays a swipe.
        gestures.transform(scaled(1.000_5, 240.0, 0.0));
        gestures.transform(scaled(1.25, 180.0, -40.0));
        assert!(gestures.status(Status::Ready, scaled(1.25, 180.0, -40.0)));

        assert_eq!(
            taken(&mut gestures, 1.0),
            [
                (Down, 1.0, 0.0, 0.0),
                (Move, 1.0, 239.0, 0.0),
                (Move, 1.0, 1.0, 0.0),
                (Up, 1.0, 0.0, 0.0),
                (Down, 1.0, 0.0, 0.0),
                (Move, 1.25, 0.0, 0.0),
                (Up, 1.25, 0.0, 0.0),
            ]
        );
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn touchpad_gesture_new_contact_during_inertia_starts_the_next_gesture() {
        let mut gestures = Gestures::new(WINDOW);
        assert!(!gestures.status(Status::Running, IDENTITY));
        gestures.transform(moved(10.0, 0.0));
        assert!(!gestures.status(Status::Inertia, moved(10.0, 0.0)));
        gestures.transform(moved(50.0, 0.0));
        assert!(!gestures.status(Status::Running, moved(50.0, 0.0)));
        gestures.transform(moved(60.0, 0.0));
        assert!(gestures.status(Status::Ready, moved(60.0, 0.0)));

        assert_eq!(
            taken(&mut gestures, 1.0),
            [
                (Down, 1.0, 0.0, 0.0),
                (Move, 1.0, 10.0, 0.0),
                (Move, 1.0, 40.0, 0.0),
                (Up, 1.0, 0.0, 0.0),
                (Down, 1.0, 0.0, 0.0),
                (Move, 1.0, 10.0, 0.0),
                (Up, 1.0, 0.0, 0.0),
            ]
        );
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn touchpad_gesture_the_viewports_own_reset_yields_nothing() {
        let mut gestures = Gestures::new(WINDOW);
        assert!(!gestures.status(Status::Running, IDENTITY));
        gestures.transform(moved(10.0, 0.0));
        assert!(gestures.status(Status::Ready, moved(10.0, 0.0)));
        assert!(gestures.resetting());
        taken(&mut gestures, 1.0);

        assert!(!gestures.status(Status::Running, moved(10.0, 0.0)));
        gestures.transform(IDENTITY);
        assert!(!gestures.status(Status::Ready, IDENTITY));
        assert!(!gestures.resetting());
        assert_eq!(taken(&mut gestures, 1.0), []);

        // A contact that takes over from a reset is a gesture again.
        assert!(!gestures.status(Status::Running, IDENTITY));
        gestures.transform(moved(4.0, 0.0));
        assert!(gestures.status(Status::Ready, moved(4.0, 0.0)));
        taken(&mut gestures, 1.0);
        gestures.end_reset();
        assert!(!gestures.status(Status::Running, IDENTITY));
        assert_eq!(taken(&mut gestures, 1.0), [(Down, 1.0, 0.0, 0.0)]);
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn touchpad_gesture_no_scale_and_resting_fingers_yield_no_update() {
        let mut gestures = Gestures::new(WINDOW);
        gestures.transform(moved(5.0, 5.0));
        assert_eq!(taken(&mut gestures, 1.0), [], "outside a gesture");

        assert!(!gestures.status(Status::Running, IDENTITY));
        gestures.transform(scaled(0.0, 5.0, 5.0));
        gestures.transform(scaled(-1.0, 5.0, 5.0));
        gestures.transform(IDENTITY);
        assert!(
            !gestures.status(Status::Other, IDENTITY),
            "nothing to reset"
        );
        assert_eq!(
            taken(&mut gestures, 1.0),
            [(Down, 1.0, 0.0, 0.0), (Up, 1.0, 0.0, 0.0)]
        );
    }
}
