//! Decides whether a window asked to close does.
//!
//! The user asks with the close button, a shortcut, macOS's Quit or Ctrl+C
//! and the application with
//! [`AppHandle::close_all_windows`](crate::AppHandle::close_all_windows). The
//! hook hears of it before the page does. A close with `force`, a page's own
//! `window.close()` and the application closing a browser do not ask.

use std::panic::{AssertUnwindSafe, catch_unwind};

use tracing::{debug, error};

use crate::browser_registry::BrowserId;
use crate::runtime::AppHandle;
use crate::window_registry::WindowId;

/// Window asked to close for
/// [`App::on_close_requested`](crate::App::on_close_requested).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseRequest {
    window: WindowId,
    name: Option<String>,
    browser: BrowserId,
    is_quit: bool,
}

impl CloseRequest {
    /// Window [`AppInstance::create_window`](crate::AppInstance::create_window)
    /// returned or the start window.
    pub fn window(&self) -> WindowId {
        self.window
    }

    /// Name its options gave it
    /// ([`WindowOptions::name`](crate::WindowOptions::name)); none for a
    /// window opened without one.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Browser the window shows.
    pub fn browser(&self) -> BrowserId {
        self.browser
    }

    /// Whether the whole application is asked to end (macOS's Quit or
    /// Ctrl+C) rather than this window to close.
    pub fn is_quit(&self) -> bool {
        self.is_quit
    }
}

/// Answer of [`App::on_close_requested`](crate::App::on_close_requested).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum CloseDecision {
    /// The window closes unless its page asks to stay.
    #[default]
    Default,
    /// The window stays open and its page hears nothing.
    Keep,
}

/// Returns whether the application's hook keeps `window` open. Runs on CEF's
/// UI thread with no lock held. A window whose browser has closed is past
/// asking; CEF asks for it once more and a refusal would leave it empty. A
/// hook that panics keeps nothing.
pub(crate) fn keeps(app: &AppHandle, window: WindowId, is_quit: bool) -> bool {
    let hooks = app.hooks();
    let Some(hook) = hooks
        .as_deref()
        .and_then(|hooks| hooks.close_requested.as_ref())
    else {
        return false;
    };
    if app.is_ending() {
        return false;
    }
    // The guard ends with the block, before the hook runs
    let request = {
        let reg = app.registry();
        reg.windows
            .closable(window)
            .filter(|&(browser, _)| {
                reg.browsers
                    .get(browser)
                    .is_some_and(|state| !state.force_closed)
            })
            .map(|(browser, name)| CloseRequest {
                window,
                name,
                browser,
                is_quit,
            })
    };
    let Some(request) = request else {
        return false;
    };
    let decision = catch_unwind(AssertUnwindSafe(|| hook(&request, app))).unwrap_or_else(|_| {
        error!("on_close_requested panicked; the window closes");
        CloseDecision::Default
    });
    debug!(
        "[Window] {} asked to close, quit={is_quit}: {decision:?}",
        window.as_u32()
    );
    decision == CloseDecision::Keep
}
