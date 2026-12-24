//! What happens when a page asks for a window of its own.
//!
//! A page asks with `window.open`, a `target=_blank` link, a form that targets
//! a new window or a link clicked into a new tab or window (Ctrl or Cmd, the
//! middle button or Shift).
//!
//! CEF asks before it creates the window. The application's
//! [`App::on_new_window`](crate::App::on_new_window) hook answers first;
//! Kurogane's policy answers whatever the hook leaves to it. A page of the
//! application's own origin gets a new window. A web link the user
//! clicked goes to the system browser. Every other request is refused. A page
//! the application never chose cannot get a window of its own.

use std::panic::{AssertUnwindSafe, catch_unwind};

use tracing::{debug, error};

use crate::acl::Origin;
use crate::destination::{Outcome, document_origin, external_or_refused, is_chromium_page};
use crate::runtime::AppHandle;

/// A page's request for a new window passed to
/// [`App::on_new_window`](crate::App::on_new_window).
///
/// An application can make one to test its own hook:
///
/// ```
/// use kurogane::{NewWindowKind, NewWindowRequest};
///
/// let request = NewWindowRequest::new("https://docs.rs/", "app://app/index.html")
///     .with_user_gesture(true)
///     .with_kind(NewWindowKind::Popup);
/// assert_eq!(request.origin().to_string(), "https://docs.rs");
/// assert_eq!(request.opener_origin().to_string(), "app://app");
/// ```
#[derive(Debug, Clone)]
pub struct NewWindowRequest {
    url: String,
    origin: Origin,
    opener_origin: Origin,
    user_gesture: bool,
    kind: NewWindowKind,
}

impl NewWindowRequest {
    /// Request of a page at `opener_url` for a window showing `url`. It is a
    /// tab a script asked for until [`with_kind`](Self::with_kind) and
    /// [`with_user_gesture`](Self::with_user_gesture) say otherwise. Its
    /// origins are worked out as Kurogane works them out for a page's
    /// request.
    pub fn new(url: impl Into<String>, opener_url: &str) -> Self {
        Self::from_opener(url.into(), Origin::from_url(opener_url))
    }

    /// Request of a page of `opener_origin` for a window showing `url`.
    pub(crate) fn from_opener(url: String, opener_origin: Origin) -> Self {
        let origin = document_origin(&url, &opener_origin);
        Self {
            url,
            origin,
            opener_origin,
            user_gesture: false,
            kind: NewWindowKind::Tab,
        }
    }

    /// This request asked for by the user (`true`) or by a script.
    pub fn with_user_gesture(mut self, user_gesture: bool) -> Self {
        self.user_gesture = user_gesture;
        self
    }

    /// This request for a window of `kind`.
    pub fn with_kind(mut self, kind: NewWindowKind) -> Self {
        self.kind = kind;
        self
    }

    /// URL the window would load as Chromium resolved it. Empty or
    /// `about:blank` when the page fills the window in itself.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Origin of the document the window would show. A window the page fills
    /// in itself has the page's origin. A `blob:` URL has the origin of the
    /// page that made it.
    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    /// Origin of the page that asked. A sandboxed frame's is opaque.
    pub fn opener_origin(&self) -> &Origin {
        &self.opener_origin
    }

    /// Whether the user asked by clicking a link or a button rather than a
    /// script on its own.
    pub fn user_gesture(&self) -> bool {
        self.user_gesture
    }

    /// What the page asked for (a tab, a popup or a window). `window.open`, a
    /// `target=_blank` link and a form open a popup of the page that asked
    /// regardless of the kind. A link clicked into a new tab or window opens an
    /// application window.
    pub fn kind(&self) -> NewWindowKind {
        self.kind
    }
}

/// How a page asked for a window of its own ([`NewWindowRequest::kind`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum NewWindowKind {
    /// A tab in front. A `target=_blank` link, `window.open` without
    /// features and a link clicked with Ctrl (Cmd on macOS) ask for one.
    Tab,
    /// A tab behind the current one. A link clicked with the middle button or
    /// with Ctrl and Shift asks for one.
    BackgroundTab,
    /// A popup. `window.open` with features such as a size or position asks
    /// for one.
    Popup,
    /// A window. A link clicked with Shift asks for one.
    Window,
    /// A picture-in-picture window (`documentPictureInPicture`).
    PictureInPicture,
}

/// Answer of [`App::on_new_window`](crate::App::on_new_window).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum NewWindowDecision {
    /// Kurogane's policy decides. A page of the application's own origin
    /// gets a window. An `http` or `https` link the user clicked goes to the
    /// system browser. Anything else is refused.
    #[default]
    Default,

    /// A new window for the page regardless of its origin. The page reaches
    /// only the commands and events that [`App::permit`](crate::App::permit)
    /// and its kin grant its origin.
    Allow,

    /// No window.
    Deny,

    /// System's default browser in place of a window. Only an `http` or
    /// `https` link the user clicked goes there; any other request is
    /// refused.
    OpenExternal,
}

/// Asks the application's hook and applies its answer. Runs on CEF's UI
/// thread inside `OnBeforePopup` or `OnOpenURLFromTab` with no lock held. A
/// hook that panics refuses the window; an error in the application's policy
/// must not open what the policy might have kept out. An ending application
/// opens nothing and asks no hook. The check repeats after the hook because
/// the hook may have begun the end itself.
pub(crate) fn decide(app: &AppHandle, request: &NewWindowRequest) -> Outcome {
    if app.is_ending() {
        debug!(
            "new window for {} refused: the application is ending",
            request.url
        );
        return Outcome::Refuse;
    }
    let decision = match app
        .hooks()
        .as_deref()
        .and_then(|hooks| hooks.new_window.as_ref())
    {
        Some(hook) => match catch_unwind(AssertUnwindSafe(|| hook(request, app))) {
            Ok(decision) => decision,
            Err(_) => {
                error!(
                    "on_new_window panicked; the window for {} is refused",
                    request.url
                );
                return Outcome::Refuse;
            }
        },
        None => NewWindowDecision::Default,
    };
    if app.is_ending() {
        debug!(
            "new window for {} refused: the application is ending",
            request.url
        );
        return Outcome::Refuse;
    }
    let outcome = resolve(decision, request, app.app_origin());
    debug!("new window for {}: {decision:?}, {outcome:?}", request.url);
    outcome
}

/// Returns the outcome of `decision` for `request` in the application of
/// `app_origin`.
fn resolve(
    decision: NewWindowDecision,
    request: &NewWindowRequest,
    app_origin: &Origin,
) -> Outcome {
    match decision {
        NewWindowDecision::Default => {
            if !request.origin.is_opaque() && request.origin == *app_origin {
                Outcome::Open
            } else if is_chromium_page(&request.url) {
                // Pages cannot open these; Chromium's own UI such as DevTools can
                Outcome::Open
            } else {
                external_or_refused(&request.url, request.user_gesture)
            }
        }
        NewWindowDecision::Allow => Outcome::Open,
        NewWindowDecision::Deny => Outcome::Refuse,
        NewWindowDecision::OpenExternal => external_or_refused(&request.url, request.user_gesture),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> Origin {
        Origin::parse("app://app").unwrap()
    }

    /// Returns the outcome of `decision` for a request from the
    /// application's page.
    fn outcome(decision: NewWindowDecision, url: &str, user_gesture: bool) -> Outcome {
        let request =
            NewWindowRequest::new(url, "app://app/index.html").with_user_gesture(user_gesture);
        resolve(decision, &request, &app())
    }

    #[test]
    fn by_default_only_the_application_s_own_pages_get_a_window() {
        use NewWindowDecision::Default;
        for url in [
            "app://app/settings.html",
            "",
            "about:blank",
            "about:blank#top",
            "blob:app://app/7f1c",
        ] {
            assert_eq!(outcome(Default, url, false), Outcome::Open, "{url:?}");
        }
        assert_eq!(
            outcome(Default, "https://docs.rs/", true),
            Outcome::External
        );
        for (url, user_gesture) in [
            ("https://docs.rs/", false),
            ("app://other/index.html", true),
            ("lc-other://x/probe.html", true),
            ("mailto:someone@example.com", true),
            ("file:///etc/passwd", true),
            ("data:text/html,hi", true),
            ("blob:https://evil.example/7f1c", true),
            ("javascript:alert(1)", true),
        ] {
            assert_eq!(
                outcome(Default, url, user_gesture),
                Outcome::Refuse,
                "{url:?}"
            );
        }
    }

    #[test]
    fn a_blank_window_has_its_opener_s_origin() {
        let foreign =
            NewWindowRequest::new("about:blank", "https://evil.example/").with_user_gesture(true);
        assert_eq!(
            foreign.origin(),
            &Origin::parse("https://evil.example").unwrap()
        );
        assert_eq!(
            resolve(NewWindowDecision::Default, &foreign, &app()),
            Outcome::Refuse
        );
    }

    #[test]
    fn chromium_s_own_pages_keep_their_windows() {
        for url in [
            "devtools://devtools/bundled/devtools_app.html",
            "chrome://version/",
        ] {
            assert_eq!(
                outcome(NewWindowDecision::Default, url, false),
                Outcome::Open,
                "{url}"
            );
        }
    }

    #[test]
    fn the_hook_s_answer_stands_but_the_system_browser_needs_a_clicked_web_link() {
        let foreign = "https://accounts.example/login";
        assert_eq!(
            outcome(NewWindowDecision::Allow, foreign, false),
            Outcome::Open
        );
        assert_eq!(
            outcome(NewWindowDecision::Deny, "app://app/settings.html", true),
            Outcome::Refuse
        );
        assert_eq!(
            outcome(NewWindowDecision::OpenExternal, foreign, true),
            Outcome::External
        );
        assert_eq!(
            outcome(NewWindowDecision::OpenExternal, foreign, false),
            Outcome::Refuse
        );
        assert_eq!(
            outcome(
                NewWindowDecision::OpenExternal,
                "mailto:someone@example.com",
                true
            ),
            Outcome::Refuse
        );
        assert_eq!(
            outcome(
                NewWindowDecision::OpenExternal,
                "app://app/settings.html",
                true
            ),
            Outcome::Refuse
        );
    }

    #[test]
    fn an_application_of_an_opaque_origin_owns_no_page() {
        // An opaque application origin (a file URL as App::url) matches no
        // page including the opaque ones
        let request = NewWindowRequest::new("about:blank", "file:///app/index.html");
        assert_eq!(
            resolve(NewWindowDecision::Default, &request, &Origin::OPAQUE),
            Outcome::Refuse
        );
    }
}
