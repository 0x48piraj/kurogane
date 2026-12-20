//! Native child window CEF makes for an embedded browser.
//!
//! [`AppInstance::create_child_browser`](crate::AppInstance::create_child_browser)
//! embeds a browser in a window CEF makes inside the application's own window.
//!
//! Closing. CEF's default asks the host's top-level window to close
//! (`WM_CLOSE` on Windows and `performClose:` on macOS) once such a browser is
//! ready to close. It finishes only when a window is destroyed. Kurogane
//! destroys the browser's own window instead; that completes the close
//! (`CefLifeSpanHandler::DoClose`). Linux needs neither; CEF closes the
//! browser's own X window there.
//!
//! Placing. CEF places the window once at its creation bounds. It has no call
//! that moves it; `CefBrowserHost::WasResized` is only for windowless
//! browsers (cef_browser.h). [`BrowserHandle::set_bounds`](crate::BrowserHandle::set_bounds)
//! moves it the way CEF's sample client does on Windows and X11
//! (`BrowserWindowStd*::SetBounds`). On macOS CEF makes the view stretch with
//! its parent; setting its frame places it anywhere.
//!
//! Everything here runs on CEF's UI thread.

use tanso::sys::cef_window_handle_t;

use crate::browser_registry::BrowserId;
use crate::chromium_flags::ChromiumFlags;
use crate::runtime::BrowserBounds;
use crate::spec::RuntimeMode;

#[cfg(any(target_os = "windows", target_os = "macos"))]
pub(crate) use close::destroy_child_window_later;

#[cfg(target_os = "linux")]
pub(crate) use imp::has_default_visual;
#[cfg(target_os = "macos")]
pub(crate) use imp::{forget_view, remember_view};

/// Runs Chromium on X11 in an embedded Linux application.
///
/// CEF parents an embedded browser to an X11 window there. Chromium draws
/// into it only on its X11 backend. In a Wayland session Chromium picks
/// Wayland by itself. The page then goes to a surface of its own beside the
/// host's window and the browser's close never completes.
/// `App::chromium_flag_with_value("ozone-platform", ..)` still overrides this.
/// The process's own command line overrides neither this nor any other switch
/// the runtime sets.
pub(crate) fn apply_embedding_flags(flags: &mut ChromiumFlags, mode: RuntimeMode) {
    if cfg!(target_os = "linux") && mode == RuntimeMode::Embedded {
        flags.set_with_value("ozone-platform", "x11");
    }
}

/// Moves and resizes the window `handle` of browser `id` inside its parent.
/// `bounds` are in the parent's coordinates as CEF placed it at creation.
pub(crate) fn set_child_window_bounds(
    id: BrowserId,
    handle: cef_window_handle_t,
    bounds: BrowserBounds,
) {
    // X11 has no empty windows; a negative size means nothing anywhere
    let bounds = BrowserBounds {
        width: bounds.width.max(1),
        height: bounds.height.max(1),
        ..bounds
    };
    imp::set_child_window_bounds(id, handle, bounds);
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
mod close {
    use tanso::*;

    use super::cef_window_handle_t;
    use tracing::debug;

    /// Destroys `browser`'s own window once the running CEF callback returns.
    ///
    /// Destroying it re-enters CEF's close. It cannot happen inside
    /// `DoClose`. Returns whether the task was posted.
    pub(crate) fn destroy_child_window_later(browser: &Browser) -> bool {
        let mut task = DestroyChildWindow::new(browser.clone());
        crate::pump::post_ui(&mut task)
    }

    wrap_task! {
        struct DestroyChildWindow {
            browser: Browser,
        }

        impl Task {
            fn execute(&self) {
                // Closed already if the host destroyed its own window first;
                // the handle would then name a window that is gone
                if self.browser.is_valid() == 0 {
                    return;
                }
                if let Some(host) = self.browser.host() {
                    debug!("destroying the window of embedded browser cef_id={}", self.browser.identifier());
                    destroy(host.window_handle());
                }
            }
        }
    }

    /// Destroys CEF's `CefBrowserWindow`; its `WM_NCDESTROY` finishes the close.
    #[cfg(target_os = "windows")]
    fn destroy(window: cef_window_handle_t) {
        use windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow;

        if window.0.is_null() {
            return;
        }
        // SAFETY: this runs after DoClose and past the page's unload handlers.
        // A destruction of this window since then (its WM_NCDESTROY) would
        // already have finished the close and made the browser invalid; the
        // caller checked that on this thread. The handle is therefore still
        // the browser's own window that CEF created on this thread (CEF's UI
        // thread); DestroyWindow must run on the thread that made the window
        unsafe {
            DestroyWindow(window.0.cast());
        }
    }

    /// Takes CEF's `CefBrowserHostView` out of the host's view. The host's view
    /// holds its only reference; the view's `dealloc` finishes the close.
    #[cfg(target_os = "macos")]
    fn destroy(window: cef_window_handle_t) {
        use objc2::msg_send;
        use objc2::runtime::AnyObject;

        let view = window.cast::<AnyObject>();
        if view.is_null() {
            return;
        }
        // SAFETY: this runs after DoClose and past the page's unload handlers.
        // A view deallocated since then (its dealloc reports the window
        // destroyed) would already have finished the close and made the
        // browser invalid; the caller checked that on this thread. The view is
        // therefore alive. This is the main thread (CEF's UI thread on macOS)
        // where AppKit views live
        unsafe {
            let _: () = msg_send![view, removeFromSuperview];
        }
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos};

    use super::{BrowserBounds, BrowserId, cef_window_handle_t};

    /// Moves the window as cefclient's `BrowserWindowStdWin::SetBounds` does.
    pub(super) fn set_child_window_bounds(
        _id: BrowserId,
        handle: cef_window_handle_t,
        bounds: BrowserBounds,
    ) {
        if handle.0.is_null() {
            return;
        }
        // SAFETY: SetWindowPos reads no memory through the handle; user32
        // checks it and a handle whose window is already gone only fails the
        // call. Until the browser closes it is the browser's own window made
        // on this thread (CEF's UI thread). SWP_NOZORDER leaves the null
        // insert-after handle unused
        unsafe {
            SetWindowPos(
                handle.0.cast(),
                std::ptr::null_mut(),
                bounds.x,
                bounds.y,
                bounds.width,
                bounds.height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use x11_dl::xlib::{Display, XWindowAttributes, Xlib};

    use super::{BrowserBounds, BrowserId, cef_window_handle_t};

    /// Returns whether X11 window `parent` has its screen's default visual.
    /// Chromium shows no page in a parent of another visual and reports
    /// nothing. True when CEF's X connection cannot tell (off CEF's UI thread
    /// or for a window the server does not know). The browser's creation then
    /// goes ahead as before.
    pub(crate) fn has_default_visual(parent: cef_window_handle_t) -> bool {
        // Null off CEF's UI thread
        let display = tanso::get_xdisplay().cast::<Display>();
        if parent == 0 || display.is_null() {
            return true;
        }
        let Ok(xlib) = Xlib::open() else {
            return true;
        };
        // SAFETY: `display` is CEF's live Xlib connection used on CEF's UI
        // thread as cef_get_xdisplay requires. The server checks `parent`; an
        // error goes to the handler Chromium installs to be logged and the
        // call returns 0. On success the attributes hold the window's visual
        // and screen; both live as long as the connection
        unsafe {
            let mut attributes: XWindowAttributes = std::mem::zeroed();
            if (xlib.XGetWindowAttributes)(display, parent, &mut attributes) == 0 {
                return true;
            }
            let default = (xlib.XDefaultVisualOfScreen)(attributes.screen);
            (xlib.XVisualIDFromVisual)(attributes.visual) == (xlib.XVisualIDFromVisual)(default)
        }
    }

    /// Moves the window as cefclient's `BrowserWindowStdGtk::SetBounds` does on
    /// CEF's own X connection.
    pub(super) fn set_child_window_bounds(
        _id: BrowserId,
        handle: cef_window_handle_t,
        bounds: BrowserBounds,
    ) {
        // Null off CEF's UI thread
        let display = tanso::get_xdisplay().cast::<Display>();
        if handle == 0 || display.is_null() {
            return;
        }
        // Chromium has loaded libX11 already; x11-dl opens it once
        let Ok(xlib) = Xlib::open() else {
            return;
        };
        // SAFETY: `display` is CEF's live Xlib connection used on CEF's UI
        // thread as cef_get_xdisplay requires. `handle` is the browser's X
        // window id and the server checks it; an error goes to the handler
        // Chromium installs on this libX11 to be logged. The size is at least
        // one; the casts keep it
        unsafe {
            (xlib.XMoveResizeWindow)(
                display,
                handle,
                bounds.x,
                bounds.y,
                bounds.width as u32,
                bounds.height as u32,
            );
            // Xlib buffers requests until a flush
            (xlib.XFlush)(display);
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use objc2::rc::{Retained, Weak};
    use objc2_app_kit::NSView;

    use super::{BrowserBounds, BrowserId, cef_window_handle_t};

    thread_local! {
        /// View of each browser made by create_child_browser held weakly.
        /// Only its parent keeps CEF's view alive. The view can be
        /// freed before the browser's OnBeforeClose. The browser's handle
        /// alone could then name a freed object.
        static VIEWS: RefCell<HashMap<BrowserId, Weak<NSView>>> = RefCell::new(HashMap::new());
    }

    /// Records the view `handle` of browser `id` right after CEF made it.
    pub(crate) fn remember_view(id: BrowserId, handle: cef_window_handle_t) {
        // SAFETY: CEF has just made this view for the browser and added it to
        // its parent that keeps it alive; this is the main thread where AppKit
        // views live. A null handle gives None
        let Some(view) = (unsafe { Retained::retain(handle.cast::<NSView>()) }) else {
            return;
        };
        VIEWS.with(|views| {
            views.borrow_mut().insert(id, Weak::from_retained(&view));
        });
    }

    /// Forgets a closed browser's view.
    pub(crate) fn forget_view(id: BrowserId) {
        VIEWS.with(|views| {
            views.borrow_mut().remove(&id);
        });
    }

    /// Sets the view's frame in the parent's points. CEF used the creation
    /// bounds unconverted as this frame the same way.
    pub(super) fn set_child_window_bounds(
        id: BrowserId,
        _handle: cef_window_handle_t,
        bounds: BrowserBounds,
    ) {
        let Some(view) = VIEWS.with(|views| views.borrow().get(&id).and_then(Weak::load)) else {
            return;
        };
        let mut frame = view.frame();
        frame.origin.x = bounds.x.into();
        frame.origin.y = bounds.y.into();
        frame.size.width = bounds.width.into();
        frame.size.height = bounds.height.into();
        view.setFrame(frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chromium_flags::ChromiumFlag;

    #[test]
    fn only_an_embedded_application_on_linux_asks_for_x11() {
        let mut views = ChromiumFlags::default();
        apply_embedding_flags(&mut views, RuntimeMode::Views);
        assert_eq!(views.to_string(), "");

        let mut embedded = ChromiumFlags::default();
        apply_embedding_flags(&mut embedded, RuntimeMode::Embedded);
        let expected = if cfg!(target_os = "linux") {
            "--ozone-platform=x11\n"
        } else {
            ""
        };
        assert_eq!(embedded.to_string(), expected);
    }

    #[test]
    fn a_user_ozone_platform_overrides_it() {
        let mut flags = ChromiumFlags::default();
        apply_embedding_flags(&mut flags, RuntimeMode::Embedded);
        flags.extend_user_flags(&[ChromiumFlag::WithValue(
            "--ozone-platform".into(),
            "wayland".into(),
        )]);
        assert_eq!(flags.to_string(), "--ozone-platform=wayland\n");
    }
}
