//! Offscreen browsers whose frames go to the application.
//!
//! An offscreen browser has no window. The application draws its frames,
//! sizes it, shows or hides it and gives it the user's input. Its cursor,
//! tooltip and what its IME needs come as events.

mod drag;
#[cfg(target_os = "macos")]
pub(crate) mod editing;
mod events;
pub(crate) mod field;
mod frame;
mod input;
mod paint;
#[cfg(feature = "gpu-frames")]
mod ring;
mod sink;
mod typing;
mod view;

pub use events::{CursorImage, InputPurpose, MouseCursor, OffscreenEvent, OffscreenEvents};
#[cfg(target_os = "linux")]
pub use frame::DmabufPlane;
pub use frame::{Layer, PixelFrame, PixelRect, SharedTextureFrame, TextureFormat};
pub use input::{PointerButton, WheelDelta};
#[cfg(feature = "gpu-frames")]
pub(crate) use ring::{apply_gpu_frames_flags, find_adapter as find_gpu_adapter};
#[cfg(feature = "gpu-frames")]
pub use ring::{GpuAdapter, GpuChoice, GpuFrame, GpuFrames, GpuFramesError, GpuFramesErrorKind, SlotId};
pub use sink::FrameSink;
pub use typing::KeyInput;

use std::collections::VecDeque;
use std::fmt;
use std::os::raw::c_int;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use tanso::*;
use tracing::debug;

use crate::browser_registry::{BrowserId, BrowserType};
use crate::client::{KuroganeClient, Surface};
use crate::error::RuntimeError;
use crate::keys::Modifiers;
use crate::runtime::{AppHandle, BrowserHandle};
use events::{EventQueue, Wake};
use input::{DoubleClick, Pointer, PointerEvent};
use paint::{Painter, PainterKey};
use sink::Sink;
use typing::NO_RANGE;
use view::View;

/// Frames a second Chromium's capturer takes at most.
const MAX_FRAME_RATE: c_int = 1000;

/// `windowless_frame_rate` under host pacing. CEF's capture period caps
/// external begin frames too; at the capturer's limit it never does.
const HOST_FRAME_RATE: c_int = MAX_FRAME_RATE;

/// Opaque white and transparent black as CEF's ARGB colors.
const WHITE: u32 = 0xFFFF_FFFF;
const TRANSPARENT: u32 = 0x0000_0000;

/// How an offscreen browser's frames are timed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pacing {
    /// Chromium's own clock at the display's refresh rate in hertz. An idle
    /// page sends no frame. The clock keeps a phase of its own and whole
    /// rates. Its frames drift against the host's vsync; [`Pacing::Host`]
    /// keeps them in step.
    Display { hz: f64 },
    /// A frame for each [`OffscreenBrowser::begin_frame`] the host calls once a
    /// vsync. Frames stay in step with the host's vsync.
    ///
    /// At CEF 156 a known CEF issue lets a crash of Chromium's GPU process stop
    /// such a browser's frames for good. Its start can rarely freeze the same
    /// way. A browser created again paints.
    Host,
}

impl Default for Pacing {
    fn default() -> Self {
        Self::Display { hz: 60.0 }
    }
}

/// How an offscreen browser opens for
/// [`AppInstance::create_offscreen_browser`](crate::AppInstance::create_offscreen_browser).
pub struct OffscreenOptions {
    width: u32,
    height: u32,
    scale: f64,
    pacing: Pacing,
    transparent: bool,
    frames: Option<FrameSink>,
    wake: Option<Wake>,
}

impl OffscreenOptions {
    /// Options for a surface of `width` by `height` pixels at the device scale
    /// factor `scale`.
    ///
    /// The page lays out in the smallest whole-DIP size whose frames cover the
    /// surface. At a fractional scale a frame can be a pixel or two wider or
    /// taller than the surface. A surface without area hides the browser. A
    /// side longer than 16,000 pixels is cut to that; the frames' own size
    /// shows the cut. The scale runs from 0.01 to 16.
    pub fn new(width: u32, height: u32, scale: f64) -> Self {
        Self {
            width,
            height,
            scale,
            pacing: Pacing::default(),
            transparent: false,
            frames: None,
            wake: None,
        }
    }

    /// How frames are timed; [`Pacing::Display`] at 60 Hz by default.
    pub fn pacing(mut self, pacing: Pacing) -> Self {
        self.pacing = pacing;
        self
    }

    /// Leaves what the page does not paint transparent instead of white.
    pub fn transparent(mut self) -> Self {
        self.transparent = true;
        self
    }

    /// Where the browser's frames go. Every browser needs them. A later call
    /// takes the place of an earlier one.
    pub fn frames(mut self, frames: FrameSink) -> Self {
        self.frames = Some(frames);
        self
    }

    /// Runs `f` whenever an event waits in [`OffscreenBrowser::events`].
    /// With a frame ring, publishing a frame also runs `f`; some events and
    /// frame paths run it without queuing an event or publishing a slot.
    ///
    /// `f` may run on any thread, also inside a call the host makes on the
    /// browser. It wakes the host's loop and returns at once. It may call the
    /// browser.
    pub fn wake<F>(mut self, f: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.wake = Some(Arc::new(f));
        self
    }

    /// Returns why no offscreen browser can take these options or `None` for
    /// valid ones.
    fn problem(&self) -> Option<&'static str> {
        if self.frames.is_none() {
            return Some("an offscreen browser takes its frames through OffscreenOptions::frames");
        }
        if !view::SCALES.contains(&self.scale) {
            return Some("the scale is a number from 0.01 to 16");
        }
        if let Pacing::Display { hz } = self.pacing
            && !(hz.is_finite() && hz > 0.0)
        {
            return Some("the refresh rate is a positive finite number");
        }
        None
    }
}

// By hand because the callbacks have no Debug
impl fmt::Debug for OffscreenOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OffscreenOptions")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("scale", &self.scale)
            .field("pacing", &self.pacing)
            .field("transparent", &self.transparent)
            .field("frames", &self.frames)
            .field("wake", &self.wake.is_some())
            .finish_non_exhaustive()
    }
}

/// State an offscreen browser's handle shares with its handlers.
pub(crate) struct Shared {
    view: Mutex<View>,
    pointer: Mutex<Pointer>,
    /// Calls waiting for CEF's UI thread oldest first. Held while a method
    /// changes state so its calls queue in the order of the changes.
    calls: Mutex<VecDeque<HostCall>>,
    pacing: Pacing,
    events: EventQueue,
    /// Bounds of the focused field of the main frame while it has one.
    ime_field: Mutex<Option<PixelRect>>,
    /// Whether a host commit or cancel ended composition and late range
    /// updates from the renderer should not replace the field's area.
    ime_ended: Mutex<bool>,
    /// Slots the host leases from and their GPU for a browser with a ring.
    #[cfg(feature = "gpu-frames")]
    ring: Option<(Arc<ring::NativeRing>, GpuAdapter)>,
}

impl Shared {
    /// View as it stands.
    fn view(&self) -> View {
        *self.view.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes the view with `f` and returns it before and after.
    fn change(&self, f: impl FnOnce(&mut View)) -> (View, View) {
        let mut view = self.view.lock().unwrap_or_else(PoisonError::into_inner);
        let before = *view;
        f(&mut view);
        (before, *view)
    }

    /// Runs `f` on the pointer with the view's scale.
    fn pointer<T>(&self, f: impl FnOnce(&mut Pointer, f64) -> T) -> T {
        let scale = self.view().scale();
        let mut pointer = self.pointer.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut pointer, scale)
    }

    /// Sets the focused field's bounds in surface pixels.
    pub(crate) fn set_ime_field(&self, area: Option<PixelRect>) {
        *self
            .ime_field
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = area;
    }

    /// Returns the focused field's bounds in surface pixels.
    pub(crate) fn ime_field(&self) -> Option<PixelRect> {
        *self
            .ime_field
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes whether a host commit or cancel ended the composition.
    pub(crate) fn set_ime_ended(&self, ended: bool) {
        *self
            .ime_ended
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = ended;
    }

    /// Returns whether a late composition range update is stale.
    pub(crate) fn ime_ended(&self) -> bool {
        *self
            .ime_ended
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// What the client of an offscreen browser holds of it.
#[derive(Clone)]
pub(crate) struct OffscreenClient {
    key: PainterKey,
    shared: Arc<Shared>,
    render: RenderHandler,
}

impl OffscreenClient {
    /// Browser's render handler (the same one each time CEF asks).
    pub(crate) fn render_handler(&self) -> RenderHandler {
        self.render.clone()
    }

    /// Queues `event` for the host.
    pub(crate) fn push(&self, event: OffscreenEvent) {
        self.shared.events.push(event);
    }

    /// Ends the browser's frames and tells the host it closed. UI thread.
    pub(crate) fn closed(&self) {
        paint::drop_painter(self.key);
        drag::forget(self.key);
        field::forget(self.key);
        self.shared.events.push(OffscreenEvent::Closed);
    }
}

/// Browser without a window made by
/// [`AppInstance::create_offscreen_browser`](crate::AppInstance::create_offscreen_browser).
///
/// Its frames go to the callbacks of its [`OffscreenOptions`]. Its cursor,
/// tooltip and what its IME needs come from [`events`](Self::events). Dropping
/// it closes the browser at once without asking the page;
/// [`close`](Self::close) asks first.
///
/// # Threads
///
/// Usable from any thread. Each call reaches CEF later on its UI thread and
/// never inside a frame callback.
pub struct OffscreenBrowser {
    browser: BrowserHandle,
    shared: Arc<Shared>,
    key: PainterKey,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<OffscreenBrowser>();
};

impl OffscreenBrowser {
    /// Browser for navigation, scripts and DevTools.
    pub fn handle(&self) -> &BrowserHandle {
        &self.browser
    }

    /// Returns the ring this browser's frames go to.
    ///
    /// # Panics
    ///
    /// For a browser opened without [`FrameSink::gpu_frames`].
    #[cfg(feature = "gpu-frames")]
    #[track_caller]
    pub fn gpu_frames(&self) -> GpuFrames {
        let ring = self.shared.ring.as_ref();
        let (ring, adapter) = ring.expect("this offscreen browser was opened without gpu_frames");
        let browser = BrowserHandle {
            id: self.browser.id,
            app: self.browser.app.clone(),
        };
        let (key, shared) = (self.key, Arc::clone(&self.shared));
        let refresh = Arc::new(move || {
            Order::take(&browser, key, &shared).call(HostCall::Repaint);
        });
        GpuFrames::new(Arc::clone(ring), *adapter, refresh)
    }

    /// Sets the surface's size in pixels. One without area hides the browser
    /// and keeps its layout. A side longer than 16,000 pixels is cut to that;
    /// the frames' own size shows the cut.
    pub fn set_size(&self, width: u32, height: u32) {
        let mut order = self.order();
        let (before, after) = self.shared.change(|view| view.set_surface(width, height));
        if after.dip_size() != before.dip_size() {
            order.call(HostCall::Resized);
        }
        if after.shown() != before.shown() {
            order.call(HostCall::Hidden(!after.shown()));
        }
    }

    /// Sets the device scale factor. The page hears it as a change of
    /// `devicePixelRatio`.
    ///
    /// # Panics
    ///
    /// For a scale outside 0.01 to 16.
    #[track_caller]
    pub fn set_scale(&self, scale: f64) {
        assert!(
            view::SCALES.contains(&scale),
            "the scale is a number from 0.01 to 16, not {scale}"
        );
        let mut order = self.order();
        let (before, after) = self.shared.change(|view| view.set_scale(scale));
        if after != before {
            order.call(HostCall::ScreenChanged);
        }
    }

    /// Sets the surface's top-left corner on the screen in pixels. Menus,
    /// dialogs and drags place themselves from it. The page reads the view's
    /// screen rect as `screenX` and `screenY`. On macOS the screen point is
    /// top-left DIPs without the Cocoa flip. The screen's origin by default.
    pub fn set_screen_origin(&self, x: i32, y: i32) {
        let mut order = self.order();
        let (before, after) = self.shared.change(|view| view.set_origin(x, y));
        if after != before {
            order.call(HostCall::ScreenChanged);
        }
    }

    /// Shows or hides the browser. A hidden browser paints nothing and its
    /// page sees itself hidden.
    pub fn set_visible(&self, visible: bool) {
        let mut order = self.order();
        let (before, after) = self.shared.change(|view| view.set_visible(visible));
        if after.shown() != before.shown() {
            order.call(HostCall::Hidden(!after.shown()));
        }
    }

    /// Sets the display's refresh rate in hertz under [`Pacing::Display`].
    /// Does nothing under [`Pacing::Host`].
    ///
    /// # Panics
    ///
    /// For a rate that is not a positive finite number.
    #[track_caller]
    pub fn set_refresh_rate(&self, hz: f64) {
        if let Pacing::Display { .. } = self.shared.pacing {
            assert!(
                hz.is_finite() && hz > 0.0,
                "the refresh rate is a positive finite number, not {hz}"
            );
            let mut order = self.order();
            order.call(HostCall::FrameRate(frame_rate(hz)));
        }
    }

    /// Asks for a frame under [`Pacing::Host`]. Does nothing under
    /// [`Pacing::Display`] or while the browser shows nothing.
    pub fn begin_frame(&self) {
        let mut order = self.order();
        if self.shared.pacing == Pacing::Host && self.shared.view().shown() {
            order.call(HostCall::BeginFrame);
        }
    }

    /// Asks for a whole new frame for a host that lost its copy.
    pub fn repaint(&self) {
        let mut order = self.order();
        order.call(HostCall::Repaint);
    }

    /// Closes the browser. The page's unload handlers run first. A page can
    /// cancel the close only through
    /// [`App::on_before_unload`](crate::App::on_before_unload).
    /// [`OffscreenEvent::Closed`] tells that it closed.
    pub fn close(&self) {
        let mut order = self.order();
        order.call(HostCall::Close { force: false });
    }

    /// Moves the pointer to `(x, y)` in surface pixels.
    pub fn pointer_move(&self, x: f64, y: f64) {
        let mut order = self.order();
        let event = self
            .shared
            .pointer(|pointer, scale| pointer.moved(x, y, scale));
        order.call(HostCall::PointerMove {
            event,
            leave: false,
        });
    }

    /// Presses `button` at `(x, y)` in surface pixels. Quick presses in
    /// place count as a double or triple click by the OS's double-click time
    /// and distance.
    pub fn pointer_down(&self, x: f64, y: f64, button: PointerButton) {
        let mut order = self.order();
        let at = Instant::now();
        let (event, count) = self
            .shared
            .pointer(|pointer, scale| pointer.pressed(x, y, button, scale, at));
        order.call(HostCall::PointerButton {
            event,
            button,
            up: false,
            count,
        });
    }

    /// Releases `button` at `(x, y)` in surface pixels.
    pub fn pointer_up(&self, x: f64, y: f64, button: PointerButton) {
        let mut order = self.order();
        let (event, count) = self
            .shared
            .pointer(|pointer, scale| pointer.released(x, y, button, scale));
        order.call(HostCall::PointerButton {
            event,
            button,
            up: true,
            count,
        });
    }

    /// Tells the page the pointer left the surface.
    pub fn pointer_leave(&self) {
        let mut order = self.order();
        let event = self.shared.pointer(|pointer, scale| pointer.event(scale));
        order.call(HostCall::PointerMove { event, leave: true });
    }

    /// Lets go of the held buttons without a click for a host that lost the
    /// pointer during a press. A drag the page started ends without a drop.
    pub fn pointer_cancel(&self) {
        let mut order = self.order();
        self.shared.pointer(|pointer, _| pointer.cancel());
        order.call(HostCall::PointerCancel);
    }

    /// Turns the wheel by `delta` at the pointer's last position. A turn past
    /// what CEF takes scrolls as far as CEF takes.
    ///
    /// # Panics
    ///
    /// For a delta that is not a finite number.
    #[track_caller]
    pub fn wheel(&self, delta: WheelDelta) {
        assert!(
            delta.is_finite(),
            "a wheel delta is a finite number, not {delta:?}"
        );
        let mut order = self.order();
        let turn = self
            .shared
            .pointer(|pointer, scale| pointer.wheel(delta, scale));
        if let Some((event, (x, y))) = turn {
            order.call(HostCall::Wheel { event, x, y });
        }
    }

    /// Gives the browser the keyboard focus or takes it away. The page sees
    /// its focus and blur events and shows a caret only while focused.
    pub fn set_focused(&self, focused: bool) {
        let mut order = self.order();
        order.call(HostCall::Focus(focused));
    }

    /// Sets the modifier keys held and the locks on. Every later pointer and
    /// wheel event carries them.
    pub fn set_modifiers(&self, modifiers: Modifiers) {
        let _order = self.order();
        self.shared
            .pointer(|pointer, _| pointer.set_modifiers(modifiers));
    }

    /// Presses `key` with the modifiers of [`set_modifiers`](Self::set_modifiers).
    /// A modifier key holds its own flag whatever they say. Its text types
    /// after it. One UTF-16 unit goes as the key's character; longer text
    /// commits whole. Windows reads the key through the UI thread's keyboard
    /// layout.
    pub fn key_down(&self, key: &KeyInput) {
        let mut order = self.order();
        let modifiers = self.shared.pointer(|pointer, _| pointer.modifiers());
        order.call(HostCall::Press {
            key: key.clone(),
            modifiers,
        });
    }

    /// Releases `key` with the modifiers of [`set_modifiers`](Self::set_modifiers).
    /// A modifier key's own flag is gone whatever they say. Windows reads the
    /// key through the UI thread's keyboard layout.
    pub fn key_up(&self, key: &KeyInput) {
        let mut order = self.order();
        let modifiers = self.shared.pointer(|pointer, _| pointer.modifiers());
        order.call(HostCall::Release {
            key: key.clone(),
            modifiers,
        });
    }

    /// Shows `text` underlined in the focused field as the IME composes it.
    /// `cursor` holds the byte offsets of the cursor or selection in it (its
    /// end for `None`). An empty text ends the composition.
    pub fn ime_preedit(&self, text: &str, cursor: Option<(usize, usize)>) {
        if text.is_empty() {
            return self.end_ime(HostCall::ImeCancel);
        }
        let mut order = self.order();
        self.shared.set_ime_ended(false);
        order.call(HostCall::ImePreedit {
            selection: typing::preedit_selection(text, cursor),
            text: text.to_owned(),
        });
    }

    /// Types `text` into the focused field in the composition's place when
    /// there is one.
    pub fn ime_commit(&self, text: &str) {
        self.end_ime(HostCall::ImeCommit(text.to_owned()));
    }

    /// Ends the composition without typing it.
    pub fn ime_cancel(&self) {
        self.end_ime(HostCall::ImeCancel);
    }

    /// Ends the composition with `call` and tells the host the focused field's
    /// area again.
    fn end_ime(&self, call: HostCall) {
        let field = {
            let mut order = self.order();
            order.call(call);
            self.shared.set_ime_ended(true);
            self.shared.ime_field()
        };
        // The host's wake may call the browser again
        if let Some(area) = field {
            self.shared.events.push(OffscreenEvent::ImeArea(area));
        }
    }

    /// Takes the waiting events oldest first. Returns at once.
    pub fn events(&self) -> OffscreenEvents {
        self.shared.events.drain()
    }

    /// Takes the browser's order for one method.
    fn order(&self) -> Order<'_> {
        Order::take(&self.browser, self.key, &self.shared)
    }
}

/// Turn of one method that changes the browser's state and makes the calls it
/// raises. No code of the application runs under it. The queue unlocks before
/// the posts drop, since posting may run the application's scheduler.
struct Order<'a> {
    calls: MutexGuard<'a, VecDeque<HostCall>>,
    posts: Posts<'a>,
}

impl<'a> Order<'a> {
    fn take(browser: &'a BrowserHandle, key: PainterKey, shared: &'a Arc<Shared>) -> Self {
        Self {
            calls: shared.calls.lock().unwrap_or_else(PoisonError::into_inner),
            posts: Posts {
                browser,
                key,
                shared,
                count: 0,
            },
        }
    }

    /// Makes `call` on CEF's UI thread after the calls before it.
    fn call(&mut self, call: HostCall) {
        self.calls.push_back(call);
        self.posts.count += 1;
    }
}

/// Posts a task for each of `count` queued calls on drop. Posted from the UI
/// thread too; a call inside a frame callback must not re-enter CEF's paint.
struct Posts<'a> {
    browser: &'a BrowserHandle,
    key: PainterKey,
    shared: &'a Arc<Shared>,
    count: usize,
}

impl Drop for Posts<'_> {
    fn drop(&mut self) {
        let BrowserHandle { app, id } = self.browser;
        for _ in 0..self.count {
            if app.cef_is_down() {
                return;
            }
            let mut task = HostTask::new(app.clone(), *id, self.key, Arc::clone(self.shared));
            if !crate::pump::post_ui(&mut task) {
                debug!("CEF refused a call for offscreen browser {}", id.as_u32());
            }
        }
    }
}

impl Drop for OffscreenBrowser {
    fn drop(&mut self) {
        let mut order = self.order();
        order.call(HostCall::Close { force: true });
    }
}

// By hand because the shared state has no Debug
impl fmt::Debug for OffscreenBrowser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OffscreenBrowser")
            .field("id", &self.browser.id)
            .finish_non_exhaustive()
    }
}

/// Call on an offscreen browser's host.
#[derive(Clone, Debug)]
enum HostCall {
    Resized,
    ScreenChanged,
    Hidden(bool),
    FrameRate(c_int),
    BeginFrame,
    Repaint,
    Close {
        force: bool,
    },
    PointerMove {
        event: PointerEvent,
        leave: bool,
    },
    PointerButton {
        event: PointerEvent,
        button: PointerButton,
        up: bool,
        count: c_int,
    },
    PointerCancel,
    Wheel {
        event: PointerEvent,
        x: c_int,
        y: c_int,
    },
    Focus(bool),
    Press {
        key: KeyInput,
        modifiers: u32,
    },
    Release {
        key: KeyInput,
        modifiers: u32,
    },
    ImePreedit {
        text: String,
        selection: Range,
    },
    ImeCommit(String),
    ImeCancel,
}

// Runs the oldest waiting call on the host of an offscreen browser still open
wrap_task! {
    struct HostTask {
        app: AppHandle,
        browser: BrowserId,
        key: PainterKey,
        shared: Arc<Shared>,
    }

    impl Task {
        fn execute(&self) {
            self.run();
        }
    }
}

impl HostTask {
    /// Makes the oldest waiting call on the browser's host while CEF is up and
    /// the browser is open.
    fn run(&self) {
        let call = {
            let mut calls = self
                .shared
                .calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            calls.pop_front()
        };
        let Some(call) = call else {
            return;
        };
        if self.app.cef_is_down() {
            return;
        }
        let browser = self
            .app
            .registry()
            .browsers
            .get(self.browser)
            .map(|entry| entry.browser.clone());
        let Some(host) = browser.and_then(|browser| browser.host()) else {
            return;
        };
        match &call {
            HostCall::Resized => host.was_resized(),
            HostCall::ScreenChanged => host.notify_screen_info_changed(),
            HostCall::Hidden(hidden) => {
                host.was_hidden((*hidden).into());
                // A show past the compositor's saved frames evicts its new
                // surface; a screen change gives it another
                if !hidden {
                    host.notify_screen_info_changed();
                }
            }
            HostCall::FrameRate(rate) => host.set_windowless_frame_rate(*rate),
            HostCall::BeginFrame => host.send_external_begin_frame(),
            HostCall::Repaint => host.invalidate(PaintElementType::VIEW),
            HostCall::Close { force } => BrowserHandle {
                id: self.browser,
                app: self.app.clone(),
            }
            .close(*force),
            // A drag the page started takes the pointer while it lasts and
            // ends on its release
            HostCall::PointerMove { event, leave } => {
                let event = mouse_event(*event);
                if !drag::moved(self.key, &host, &event, *leave) {
                    let event = if *leave {
                        event
                    } else {
                        paint::over_popup(self.key, event)
                    };
                    host.send_mouse_move_event(&event, (*leave).into());
                }
            }
            HostCall::PointerButton {
                event,
                button,
                up,
                count,
            } => {
                let event = mouse_event(*event);
                if !(*up && drag::released(self.key, &host, &event)) {
                    let event = paint::over_popup(self.key, event);
                    host.send_mouse_click_event(&event, button.cef(), (*up).into(), *count);
                }
            }
            HostCall::PointerCancel => {
                drag::cancel(self.key, &host);
                host.send_capture_lost_event();
            }
            HostCall::Wheel { event, x, y } => {
                let event = paint::over_popup(self.key, mouse_event(*event));
                host.send_mouse_wheel_event(&event, *x, *y);
            }
            HostCall::Focus(focused) => host.set_focus((*focused).into()),
            HostCall::Press { key, modifiers } => {
                let press = key.press(*modifiers);
                // An OS's drag loop takes Escape from a windowed browser's drag
                let took = press.ends_drag && drag::cancel(self.key, &host);
                if !took {
                    host.send_key_event(&press.down);
                    if let Some(character) = &press.character {
                        host.send_key_event(character);
                    }
                    if let Some(text) = &press.commit {
                        host.ime_commit_text(Some(&CefString::from(text.as_str())), &NO_RANGE, 0);
                    }
                }
            }
            HostCall::Release { key, modifiers } => host.send_key_event(&key.release(*modifiers)),
            HostCall::ImePreedit { text, selection } => {
                let underline = typing::preedit_underline(text);
                let text = CefString::from(text.as_str());
                host.ime_set_composition(Some(&text), Some(&[underline]), &NO_RANGE, selection);
            }
            HostCall::ImeCommit(text) => {
                host.ime_commit_text(Some(&CefString::from(text.as_str())), &NO_RANGE, 0);
            }
            HostCall::ImeCancel => host.ime_cancel_composition(),
        }
    }
}

/// Returns `event` as CEF's mouse event.
pub(super) fn mouse_event(event: PointerEvent) -> MouseEvent {
    MouseEvent {
        x: event.x,
        y: event.y,
        modifiers: event.modifiers,
    }
}

/// Returns `hz` as CEF's whole frame rate within what the capturer takes.
fn frame_rate(hz: f64) -> c_int {
    hz.ceil().clamp(1.0, f64::from(MAX_FRAME_RATE)) as c_int
}

/// Creates an offscreen browser showing `url`; see
/// [`AppInstance::create_offscreen_browser`](crate::AppInstance::create_offscreen_browser).
pub(crate) fn create(
    app: &AppHandle,
    url: &str,
    options: OffscreenOptions,
) -> Result<OffscreenBrowser, RuntimeError> {
    if !app.offscreen_enabled() {
        return Err(RuntimeError::OffscreenNotEnabled);
    }
    if let Some(problem) = options.problem() {
        return Err(RuntimeError::InvalidOffscreenOptions(problem));
    }
    if app.is_ending() {
        return Err(RuntimeError::ShuttingDown);
    }
    let OffscreenOptions {
        width,
        height,
        scale,
        pacing,
        transparent,
        frames,
        wake,
    } = options;
    // Unreachable since problem() refused options without frames
    let Some(FrameSink(frames)) = frames else {
        return Err(RuntimeError::InvalidOffscreenOptions(
            "an offscreen browser takes its frames through OffscreenOptions::frames",
        ));
    };
    #[cfg(feature = "gpu-frames")]
    let mut ring = None;
    let delivery = match frames {
        Sink::Pixels(pixels) => paint::Delivery::Pixels(pixels),
        Sink::SharedTexture { texture, software } => {
            paint::Delivery::SharedTexture { texture, software }
        }
        #[cfg(feature = "gpu-frames")]
        Sink::GpuFrames => {
            let adapter = app.gpu_frames_adapter()?;
            let frames = Arc::new(ring::Ring::new());
            let writer = ring::writer(Arc::clone(&frames), adapter)
                .map_err(RuntimeError::GpuFramesUnavailable)?;
            ring = Some((frames, adapter));
            paint::Delivery::Ring(writer)
        }
    };
    let shared_texture = match &delivery {
        paint::Delivery::Pixels(_) => false,
        paint::Delivery::SharedTexture { .. } => true,
        #[cfg(feature = "gpu-frames")]
        paint::Delivery::Ring(writer) => writer.takes_textures(),
    };

    let view = View::new(width, height, scale);
    let shared = Arc::new(Shared {
        view: Mutex::new(view),
        pointer: Mutex::new(Pointer::new(DoubleClick::of_os())),
        calls: Mutex::default(),
        pacing,
        events: EventQueue::new(wake),
        ime_field: Mutex::new(None),
        ime_ended: Mutex::new(false),
        #[cfg(feature = "gpu-frames")]
        ring,
    });
    let painter = Painter::new(delivery);
    let key = paint::keep(painter);
    let offscreen = OffscreenClient {
        key,
        shared: Arc::clone(&shared),
        render: paint::render_handler(key, Arc::clone(&shared)),
    };

    let info = WindowInfo {
        external_begin_frame_enabled: (pacing == Pacing::Host).into(),
        shared_texture_enabled: shared_texture.into(),
        ..WindowInfo::default().set_as_windowless(None)
    };
    let settings = BrowserSettings {
        windowless_frame_rate: match pacing {
            Pacing::Display { hz } => frame_rate(hz),
            Pacing::Host => HOST_FRAME_RATE,
        },
        background_color: if transparent { TRANSPARENT } else { WHITE },
        ..Default::default()
    };
    let mut client = KuroganeClient::new(
        app.clone(),
        BrowserType::Main,
        None,
        Surface::Offscreen(offscreen),
    );
    let Some(browser) = browser_host_create_browser_sync(
        &info,
        Some(&mut client),
        Some(&CefString::from(url)),
        &settings,
        None,
        None,
    ) else {
        paint::drop_painter(key);
        return Err(RuntimeError::BrowserCreationFailed);
    };
    debug!("create_offscreen_browser cef_id={}", browser.identifier());

    // CEF's on_after_created registers the browser before CreateBrowserSync
    // returns; the guard ends with the statement
    let id = app
        .registry()
        .browsers
        .find_id_by_cef_id(browser.identifier());
    let Some(id) = id else {
        if let Some(host) = browser.host() {
            host.close_browser(1);
        }
        return Err(RuntimeError::BrowserCreationFailed);
    };

    let offscreen = OffscreenBrowser {
        browser: BrowserHandle {
            id,
            app: app.clone(),
        },
        shared,
        key,
    };
    if !view.shown() {
        offscreen.order().call(HostCall::Hidden(true));
    }
    Ok(offscreen)
}
