//! Decides whether a page that asks to stay may.
//!
//! A page asks by canceling `beforeunload` when its browser closes, reloads or
//! navigates away. Chromium passes that on only for a page the user has
//! clicked or typed in. A close with `force` and the application's end ask no
//! one.

use std::panic::{AssertUnwindSafe, catch_unwind};

use tracing::{debug, error};

use crate::browser_registry::BrowserId;
use crate::runtime::AppHandle;

/// Page that asks to stay for
/// [`App::on_before_unload`](crate::App::on_before_unload).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BeforeUnload {
    browser: BrowserId,
    is_reload: bool,
}

impl BeforeUnload {
    pub(crate) fn new(browser: BrowserId, is_reload: bool) -> Self {
        Self { browser, is_reload }
    }

    /// Browser whose page asks.
    pub fn browser(&self) -> BrowserId {
        self.browser
    }

    /// Whether the page reloads rather than closes or navigates away.
    pub fn is_reload(&self) -> bool {
        self.is_reload
    }
}

/// Answer of [`App::on_before_unload`](crate::App::on_before_unload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum UnloadDecision {
    /// Chromium asks the user in a dialog of its own. An offscreen browser
    /// has no window for one and leaves the page.
    #[default]
    Default,
    /// The browser leaves the page.
    Leave,
    /// The page stays and so do its browser and window.
    Stay,
}

/// Returns what the application's hook answers `request`. Runs on CEF's UI
/// thread with no lock held. A hook that panics answers
/// [`UnloadDecision::Default`].
pub(crate) fn decide(app: &AppHandle, request: &BeforeUnload) -> UnloadDecision {
    let hooks = app.hooks();
    let Some(hook) = hooks
        .as_deref()
        .and_then(|hooks| hooks.before_unload.as_ref())
    else {
        return UnloadDecision::Default;
    };
    let decision = catch_unwind(AssertUnwindSafe(|| hook(request, app))).unwrap_or_else(|_| {
        error!("on_before_unload panicked; the default applies");
        UnloadDecision::Default
    });
    debug!(
        "beforeunload of browser {}: {decision:?}",
        request.browser.as_u32()
    );
    decision
}
