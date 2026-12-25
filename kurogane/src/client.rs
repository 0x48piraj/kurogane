//! Browser client implementation.

use std::ffi::CStr;
use std::path::Path;

use tanso::*;
use tracing::{debug, warn};
use crate::runtime::AppHandle;
use crate::before_unload::{self, BeforeUnload, UnloadDecision};
use crate::browser_registry::{BrowserId, BrowserType, Rendering};
use crate::chrome_commands::KuroganeCommandHandler;
use crate::context_menu;
use crate::destination::{Outcome, is_blank, is_chromium_page};
use crate::downloads::{self, Answer, DownloadRequest, SavePrompt};
use crate::keys::{self, KeyPress, Route};
use crate::shortcuts::{self, Shortcut};
use crate::navigation::{self, NavigationRequest};
use crate::drag::{self, DragEnter};
use crate::file_dialog::{self, FileDialogKind, FileDialogRequest};
use crate::new_window::{self, NewWindowKind, NewWindowRequest};
use crate::offscreen::{MouseCursor, OffscreenClient, OffscreenEvent};
use crate::page_events::{self, FullscreenChange, TitleChange};
use crate::permissions::{self, Answer as PermissionAnswer, Pending, PermissionRequest};
use crate::window::{Opening, PopupGeometry, open_browser_window};
use crate::window_closing;

/// A load the application made itself (CreateBrowser, LoadURL or
/// LoadRequest) and the redirects it leads to (cef_types.h).
const DIRECT_LOAD: TransitionType = TransitionType::DIRECT_LOAD_FLAG;
/// Back or forward through the browser's history (cef_types.h).
const FORWARD_BACK: TransitionType = TransitionType::FORWARD_BACK_FLAG;

/// Where a client's browsers draw aside from popups and DevTools.
#[derive(Clone)]
pub(crate) enum Surface {
    Window,
    Embedded,
    Offscreen(OffscreenClient),
}

impl Surface {
    /// Returns how a browser of this client opened by `browser_type` draws.
    /// `popup` marks a popup.
    fn rendering(&self, browser_type: BrowserType, popup: bool) -> Rendering {
        match self {
            // Popups, DevTools and Chromium's own browsers open windows
            _ if popup || browser_type != BrowserType::Main => Rendering::Window,
            Self::Window => Rendering::Window,
            Self::Embedded => Rendering::Embedded,
            Self::Offscreen(_) => Rendering::Offscreen,
        }
    }

    /// Offscreen browser's state of an offscreen client.
    fn offscreen(&self) -> Option<&OffscreenClient> {
        match self {
            Self::Offscreen(offscreen) => Some(offscreen),
            Self::Window | Self::Embedded => None,
        }
    }
}

//
// LifeSpanHandler
//
wrap_life_span_handler! {
    pub struct KuroganeLifeSpanHandler {
        app: AppHandle,
        // What the browsers of this client are aside from popups
        browser_type: BrowserType,
        // The browser a DevTools browser inspects
        inspects: Option<BrowserId>,
        surface: Surface,
    }

    impl LifeSpanHandler {
        // Decide whether the popup opens and save the requested geometry of
        // one that does until CEF creates its window. The popup keeps its
        // opener's client
        fn on_before_popup(
            &self,
            browser: &mut Browser,
            frame: &mut Frame,
            popup_id: i32,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: i32,
            popup_features: &PopupFeatures,
            _window_info: &mut WindowInfo,
            _client: &mut Option<Client>,
            _settings: &mut BrowserSettings,
            _extra_info: &mut Option<DictionaryValue>,
            _no_javascript_access: &mut i32,
        ) -> i32 {
            // Decided before the geometry is saved because CEF reports no
            // abort for a popup canceled here
            let request = new_window_request(&self.app, browser, frame, target_url, target_disposition, user_gesture);
            match new_window::decide(&self.app, &request) {
                // An offscreen page opens no window of its own
                Outcome::Open if self.surface.offscreen().is_some() => {
                    debug!("refused a popup of offscreen browser cef_id={}", browser.identifier());
                    return 1;
                }
                Outcome::Open => {}
                Outcome::External => {
                    crate::external::open(request.url());
                    return 1;
                }
                Outcome::Refuse => return 1,
            }

            let mut reg = self.app.registry();
            let opener = reg.browsers.find_id_by_browser(browser);
            if let Some(state) = opener.and_then(|id| reg.browsers.get_mut(id)) {
                let requested = PopupGeometry::requested(popup_features);
                state.pending_popups.push(popup_id, requested);
                // Let into the popup by its first navigation (crate::navigation)
                state.opens_popup(popup_id, request.origin().clone());
            }
            0 // Allow the popup
        }

        fn on_before_popup_aborted(&self, browser: &mut Browser, popup_id: i32) {
            let mut reg = self.app.registry();
            let opener = reg.browsers.find_id_by_browser(browser);
            if let Some(state) = opener.and_then(|id| reg.browsers.get_mut(id)) {
                state.pending_popups.abort(popup_id);
                state.popup_aborted(popup_id);
            }
        }

        // Every DevTools window comes through here (from Chrome's command or
        // BrowserHandle::show_devtools in a window or an embedded browser).
        // Each gets a client of its own that names the browser it inspects.
        // One opened without a client would otherwise get CEF's default
        // client (Kurogane's for the windows Chromium opens on its own) and
        // register as one of those
        fn on_before_dev_tools_popup(
            &self,
            browser: &mut Browser,
            _window_info: &mut WindowInfo,
            client: &mut Option<Client>,
            _settings: &mut BrowserSettings,
            _extra_info: &mut Option<DictionaryValue>,
            _use_default_window: &mut i32,
        ) {
            let inspects = self.app.registry().browsers.find_id_by_browser(browser);
            *client = Some(KuroganeClient::new(self.app.clone(), self.browser_type, inspects, Surface::Window));
        }

        fn on_after_created(&self, browser: &mut Browser) {
            debug!("on_after_created cef_id={}", browser.identifier());

            let mut reg = self.app.registry();

            // A popup has its opener's client. The BrowserView delegate
            // classifies a Views popup exactly; CEF does not promise which of
            // the two sees it first. The first registers it
            let (browser_type, opener) = match self.browser_type {
                // DevTools with the browser it inspects
                _ if self.inspects.is_some() => (BrowserType::DevTools, self.inspects),
                // Whatever Chromium opens on its own stays that kind
                BrowserType::ChromeUi => (BrowserType::ChromeUi, None),
                _ if browser.is_popup() != 0 => {
                    let opener = browser
                        .host()
                        .and_then(|host| reg.browsers.find_id_by_cef_id(host.opener_identifier()));
                    (BrowserType::Popup, opener)
                }
                browser_type => (browser_type, None),
            };
            let rendering = self.surface.rendering(browser_type, browser.is_popup() != 0);

            reg.browsers.ensure_registered(browser, browser_type, opener, rendering);
            drop(reg);

            // A browser CEF was already creating when a mandatory end began
            // (a popup decided before it or a window Chromium opened itself)
            // closes now; none may outlive that end. It is registered first
            // so its close is the one that ends the application
            if self.app.is_ending()
                && let Some(host) = browser.host()
            {
                debug!("closing browser cef_id={}: the application is ending", browser.identifier());
                host.close_browser(1);
            }
        }

        // CEF calls `do_close` only for Alloy-style browsers. In Kurogane these are
        // browsers created with `create_child_browser` and the popups they open.
        // For an embedded browser CEF's default asks the host's top-level window
        // to close. Kurogane destroys the browser's own child window instead; that
        // completes the close. A popup already lives in a top-level window CEF
        // created; there the default is right
        //
        // Linux keeps CEF's default; it closes the browser's X window
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        fn do_close(&self, browser: &mut Browser) -> ::std::os::raw::c_int {
            // An offscreen browser has no window to destroy
            if browser.is_popup() != 0 || self.surface.offscreen().is_some() {
                return 0;
            }
            // CEF's default applies when the task cannot be posted
            crate::platform::embed::destroy_child_window_later(browser).into()
        }

        fn on_before_close(&self, browser: &mut Browser) {
            debug!("on_before_close cef_id={}", browser.identifier());

            // The browser, its window's link and an application window's
            // name go in one update. Every way a window closes comes through
            // here while its window is still there. The guard ends with this
            // statement before anything below calls CEF
            let closed = self.app.registry().browser_closed(browser);
            // Its frames end and its host hears of it whether registered or not
            if let Some(offscreen) = self.surface.offscreen() {
                offscreen.closed();
            }
            let Some(mut closed) = closed else {
                return;
            };
            debug!("Browser {} destroyed", closed.id.as_u32());

            for waiting in closed.entry.permissions.take_all() {
                waiting.answer(false);
            }
            for waiting in closed.entry.file_dialogs.take_all() {
                waiting.cancel();
            }
            // Released outside the lock because CEF reports a waiting
            // download's cancel the moment its callback goes
            drop(closed.entry);

            #[cfg(target_os = "macos")]
            crate::platform::embed::forget_view(closed.id);

            for straggler in closed.stragglers {
                if let Some(host) = straggler.host() {
                    host.close_browser(1);
                }
            }

            // What the browser's documents opened ends with them
            self.app.router().browser_closed(closed.id);

            // Before the last browser ends the application
            if let Some(closing) = closed.closing {
                window_closing::report(&self.app, closing);
            }

            if closed.last {
                self.app.all_browsers_closed();
            }
        }
    }
}

/// Sends the cursor CEF names to the host of an offscreen browser. Returns
/// whether it is handled; a handled cursor keeps CEF from setting it on a
/// window.
fn offscreen_cursor(
    offscreen: Option<&OffscreenClient>,
    kind: CursorType,
    info: &CursorInfo,
) -> ::std::os::raw::c_int {
    let Some(offscreen) = offscreen else {
        return 0;
    };
    offscreen.push(OffscreenEvent::Cursor(MouseCursor::from_cef(kind, info)));
    1
}

/// Returns whether `transition` carries the qualifier `flag`.
fn has_qualifier(transition: TransitionType, flag: TransitionType) -> bool {
    transition.get_raw() & flag.get_raw() != 0
}

/// Returns the request a page in `frame` makes for a window showing
/// `target_url`.
fn new_window_request(
    app: &AppHandle,
    browser: &Browser,
    frame: &Frame,
    target_url: Option<&CefString>,
    disposition: WindowOpenDisposition,
    user_gesture: i32,
) -> NewWindowRequest {
    let id = app.registry().browsers.find_id_by_browser(browser);
    NewWindowRequest::from_opener(
        target_url.map(CefString::to_string).unwrap_or_default(),
        context_menu::frame_origin(app, id, frame),
    )
    .with_user_gesture(user_gesture != 0)
    .with_kind(new_window_kind(disposition))
}

/// Returns the kind of window a page asked for with `disposition`. Chromium's
/// other ways to a tab (a singleton tab or switching to one) are tabs. An
/// off-the-record window is a window.
fn new_window_kind(disposition: WindowOpenDisposition) -> NewWindowKind {
    if disposition == WindowOpenDisposition::NEW_POPUP {
        NewWindowKind::Popup
    } else if disposition == WindowOpenDisposition::NEW_WINDOW
        || disposition == WindowOpenDisposition::OFF_THE_RECORD
    {
        NewWindowKind::Window
    } else if disposition == WindowOpenDisposition::NEW_BACKGROUND_TAB {
        NewWindowKind::BackgroundTab
    } else if disposition == WindowOpenDisposition::NEW_PICTURE_IN_PICTURE {
        NewWindowKind::PictureInPicture
    } else {
        NewWindowKind::Tab
    }
}

/// Returns whether a navigation of `disposition` asks for a window of its
/// own. A link clicked with Ctrl (Cmd on macOS), the middle button or Shift
/// asks for a new tab or window. The current tab, a download (Alt) and an
/// ignored action do not.
fn opens_new_window(disposition: WindowOpenDisposition) -> bool {
    ![
        WindowOpenDisposition::UNKNOWN,
        WindowOpenDisposition::CURRENT_TAB,
        WindowOpenDisposition::SAVE_TO_DISK,
        WindowOpenDisposition::IGNORE_ACTION,
    ]
    .contains(&disposition)
}

//
// REQUEST HANDLER
//
wrap_request_handler! {
    pub struct KuroganeRequestHandler {
        app: AppHandle,
        offscreen: bool,
    }

    impl RequestHandler {
        // Where a page may take the window it is in (crate::navigation)
        fn on_before_browse(
            &self,
            browser: &mut Browser,
            frame: &mut Frame,
            request: &mut Request,
            user_gesture: i32,
            is_redirect: i32,
        ) -> i32 {
            let url = CefString::from(&request.url()).to_string();
            let transition = request.transition_type();
            debug!(
                "[nav] main={} url={url} transition={:#010x} gesture={user_gesture} redirect={is_redirect}",
                frame.is_main(),
                transition.get_raw()
            );
            // Frames inside a page are not guarded; the ACL keeps another
            // origin's frame from the bridge
            if frame.is_main() == 0 {
                return 0;
            }
            let id = self.app.registry().browsers.find_id_by_browser(browser);
            let from = context_menu::frame_origin(&self.app, id, frame);
            let navigation = NavigationRequest::new(url, from, user_gesture != 0, is_redirect != 0);
            let origin = navigation.origin().clone();

            // What this browser may show; the guard ends before the hook runs
            let admitted = {
                let mut reg = self.app.registry();
                let state = id.and_then(|id| reg.browsers.get(id));
                let kind = state.map(|state| state.metadata.browser_type);
                let opener = state.and_then(|state| state.metadata.opener_id);
                // Chromium's own browsers are not the application's to guard
                if matches!(kind, Some(BrowserType::DevTools | BrowserType::ChromeUi)) {
                    return 0;
                }
                // The application's own loads and their redirects; pages
                // cannot set this flag
                if has_qualifier(transition, DIRECT_LOAD) {
                    if let Some(state) = id.and_then(|id| reg.browsers.get_mut(id)) {
                        state.admit(origin);
                    }
                    return 0;
                }
                // History holds only pages that were let in
                if has_qualifier(transition, FORWARD_BACK) {
                    return 0;
                }
                (!origin.is_opaque() && origin == *self.app.app_origin())
                    || is_blank(navigation.url())
                    || is_chromium_page(navigation.url())
                    || state.is_some_and(|state| state.admits(&origin))
                    || (kind == Some(BrowserType::Popup)
                        && opener
                            .and_then(|opener| reg.browsers.get_mut(opener))
                            .is_some_and(|opener| opener.take_popup_origin(&origin)))
            };

            match navigation::decide(&self.app, &navigation, admitted) {
                Outcome::Open => {
                    let mut reg = self.app.registry();
                    if let Some(state) = id.and_then(|id| reg.browsers.get_mut(id)) {
                        state.admit(origin);
                    }
                    0
                }
                Outcome::External => {
                    crate::external::open(navigation.url());
                    1
                }
                Outcome::Refuse => 1,
            }
        }

        // A link opened in a new tab or window comes here and never to
        // OnBeforePopup. Chromium opens an unanswered one in a tabbed browser
        // window of its own (Chrome style) or in the source browser itself
        // (Alloy style). Kurogane decides it as it decides a popup and
        // Chromium opens nothing. An allowed page gets an application window
        // of its own like the ones create_window makes. It has no opener just
        // as a new tab has none
        fn on_open_urlfrom_tab(
            &self,
            browser: &mut Browser,
            frame: &mut Frame,
            target_url: &CefString,
            target_disposition: WindowOpenDisposition,
            user_gesture: i32,
        ) -> i32 {
            if !opens_new_window(target_disposition) {
                return 0;
            }
            let request = new_window_request(&self.app, browser, frame, Some(target_url), target_disposition, user_gesture);
            match new_window::decide(&self.app, &request) {
                // An offscreen page opens no window of its own
                Outcome::Open if self.offscreen => {
                    debug!(
                        "refused a new window of offscreen browser cef_id={}",
                        browser.identifier()
                    );
                }
                // A window of the application's own like create_window's
                // with no options
                Outcome::Open => {
                    let opening = Opening::Application(crate::WindowOptions::new());
                    if let Err(error) = open_browser_window(&self.app, request.url(), opening) {
                        warn!("no window for {}: {error}", request.url());
                    }
                }
                Outcome::External => crate::external::open(request.url()),
                Outcome::Refuse => {}
            }
            1
        }
    }
}

//
// KEYBOARD HANDLER
//
// tanso types the platform's own event differently on each platform. Its
// macro takes no attribute on a parameter; the handler is written once per
// platform around one body
#[cfg(target_os = "windows")]
wrap_keyboard_handler! {
    pub struct KuroganeKeyboardHandler {
        app: AppHandle,
    }

    impl KeyboardHandler {
        fn on_pre_key_event(
            &self,
            browser: &mut Browser,
            event: &KeyEvent,
            _os_event: Option<&mut sys::MSG>,
            is_keyboard_shortcut: &mut i32,
        ) -> i32 {
            pre_key_event(&self.app, browser, event, is_keyboard_shortcut)
        }

        fn on_key_event(
            &self,
            browser: &mut Browser,
            event: &KeyEvent,
            _os_event: Option<&mut sys::MSG>,
        ) -> i32 {
            key_event(&self.app, browser, event)
        }
    }
}

#[cfg(target_os = "linux")]
wrap_keyboard_handler! {
    pub struct KuroganeKeyboardHandler {
        app: AppHandle,
    }

    impl KeyboardHandler {
        fn on_pre_key_event(
            &self,
            browser: &mut Browser,
            event: &KeyEvent,
            _os_event: Option<&mut sys::XEvent>,
            is_keyboard_shortcut: &mut i32,
        ) -> i32 {
            pre_key_event(&self.app, browser, event, is_keyboard_shortcut)
        }

        fn on_key_event(
            &self,
            browser: &mut Browser,
            event: &KeyEvent,
            _os_event: Option<&mut sys::XEvent>,
        ) -> i32 {
            key_event(&self.app, browser, event)
        }
    }
}

#[cfg(target_os = "macos")]
wrap_keyboard_handler! {
    pub struct KuroganeKeyboardHandler {
        app: AppHandle,
    }

    impl KeyboardHandler {
        fn on_pre_key_event(
            &self,
            browser: &mut Browser,
            event: &KeyEvent,
            _os_event: *mut u8,
            is_keyboard_shortcut: &mut i32,
        ) -> i32 {
            pre_key_event(&self.app, browser, event, is_keyboard_shortcut)
        }

        fn on_key_event(
            &self,
            browser: &mut Browser,
            event: &KeyEvent,
            _os_event: *mut u8,
        ) -> i32 {
            key_event(&self.app, browser, event)
        }
    }
}

/// Owner of the browser a key went to.
enum KeyTarget {
    /// Chromium's own browser (DevTools or a window it restored). Its keys are
    /// Chromium's.
    Chromium,
    /// Application's browser in a window of Chromium's (Chrome style).
    /// Kurogane's shortcuts run there.
    Window(Option<BrowserId>),
    /// Application's browser embedded in its own window (Alloy style). No
    /// shortcut runs there.
    Embedded(Option<BrowserId>),
    /// Application's offscreen browser. No shortcut runs there.
    Offscreen(Option<BrowserId>),
}

/// Returns whose `browser` is. No registry guard outlives the call.
fn key_target(app: &AppHandle, browser: &Browser) -> KeyTarget {
    let (id, metadata) = {
        let reg = app.registry();
        let id = reg.browsers.find_id_by_browser(browser);
        let metadata = id
            .and_then(|id| reg.browsers.get(id))
            .map(|state| (state.metadata.browser_type, state.metadata.rendering));
        (id, metadata)
    };
    match metadata {
        Some((BrowserType::DevTools | BrowserType::ChromeUi, _)) => return KeyTarget::Chromium,
        Some((_, Rendering::Offscreen)) => return KeyTarget::Offscreen(id),
        _ => {}
    }
    if browser
        .host()
        .is_some_and(|host| host.runtime_style() == RuntimeStyle::ALLOY)
    {
        KeyTarget::Embedded(id)
    } else {
        KeyTarget::Window(id)
    }
}

/// Answers CEF for a key on its way to a page (crate::keys). Only its press
/// reaches the application's hook; consuming the press drops the key's
/// character and release too. Kurogane's shortcut for it runs in Chromium's
/// place in a window of Chromium's (crate::shortcuts).
fn pre_key_event(
    app: &AppHandle,
    browser: &Browser,
    event: &KeyEvent,
    is_keyboard_shortcut: &mut i32,
) -> i32 {
    if event.type_ != KeyEventType::RAWKEYDOWN {
        return 0;
    }
    let (press, shortcut) = match key_target(app, browser) {
        KeyTarget::Chromium => return 0,
        KeyTarget::Window(id) => {
            let press = KeyPress::from_cef(event, id);
            let shortcut = shortcuts::shortcut_for(press.virtual_key(), press.modifiers());
            (
                press.with_command(shortcut.and_then(Shortcut::command)),
                shortcut,
            )
        }
        KeyTarget::Embedded(id) | KeyTarget::Offscreen(id) => (KeyPress::from_cef(event, id), None),
    };
    let route = keys::before_page(keys::decide(app, &press), shortcut);
    if let Route::Run(name) = route
        && !run_shortcut(browser, name)
    {
        return 0;
    }
    answer_key(route, is_keyboard_shortcut)
}

/// Runs the action of a key the page let through. That is Kurogane's
/// shortcut in a window of Chromium's (crate::shortcuts) or a macOS
/// offscreen browser's editing key.
fn key_event(app: &AppHandle, browser: &Browser, event: &KeyEvent) -> i32 {
    if event.type_ != KeyEventType::RAWKEYDOWN {
        return 0;
    }
    match key_target(app, browser) {
        KeyTarget::Window(id) => {
            let press = KeyPress::from_cef(event, id);
            let shortcut = shortcuts::shortcut_for(press.virtual_key(), press.modifiers());
            match shortcut.and_then(Shortcut::name) {
                Some(name) => i32::from(run_shortcut(browser, name)),
                None => 0,
            }
        }
        #[cfg(target_os = "macos")]
        KeyTarget::Offscreen(id) => i32::from(crate::offscreen::editing::run(
            browser,
            &KeyPress::from_cef(event, id),
        )),
        _ => 0,
    }
}

/// Answers a window accelerator or menu key equivalent for `chord` in
/// `browser`. Returns None when `chord` is no shortcut of Kurogane's and
/// whether the key was handled otherwise. In the find bar a shortcut the
/// application gives the page first runs after the find bar lets the key
/// through. DevTools' windows keep their keys; the application is not asked.
pub(crate) fn shortcut_chord(
    app: &AppHandle,
    browser: &Browser,
    chord: shortcuts::Chord,
) -> Option<bool> {
    let shortcut = chord.shortcut()?;
    let KeyTarget::Window(browser_id) = key_target(app, browser) else {
        return Some(false);
    };
    let press = KeyPress::from_chord(
        chord.key(),
        chord.modifiers(),
        browser_id,
        shortcut.command(),
    );
    match keys::before_page(keys::decide(app, &press), Some(shortcut)) {
        Route::Taken => Some(true),
        Route::Run(name) => Some(run_shortcut(browser, name)),
        Route::PageFirst => shortcut.name().map(|name| run_shortcut(browser, name)),
        Route::On => Some(false),
    }
}

/// Runs the Chromium command of name `name` for a key that went to
/// `browser` as Chromium runs one of its own shortcuts. The command handler
/// asks the application about it (crate::chrome_commands). Returns false
/// when this CEF has no such command and the key goes on.
fn run_shortcut(browser: &Browser, name: &CStr) -> bool {
    let (Some(host), Some(id)) = (browser.host(), tanso::id_for_command_id_name(name)) else {
        warn!(
            "[Keys] no command {} to run for the key",
            name.to_string_lossy()
        );
        return false;
    };
    debug!("[Keys] {} runs for the key", name.to_string_lossy());
    host.execute_chrome_command(id, WindowOpenDisposition::CURRENT_TAB);
    true
}

/// Returns what `on_pre_key_event` answers CEF for `route`. The answer says
/// whether the key is handled. `is_keyboard_shortcut` says whether it is a
/// shortcut that CEF holds until the page has seen the key. A key whose
/// shortcut ran is handled.
fn answer_key(route: Route, is_keyboard_shortcut: &mut i32) -> i32 {
    match route {
        Route::Taken | Route::Run(_) => 1,
        Route::On => 0,
        Route::PageFirst => {
            *is_keyboard_shortcut = 1;
            0
        }
    }
}

//
// DOWNLOAD HANDLER
//
wrap_download_handler! {
    pub struct KuroganeDownloadHandler {
        app: AppHandle,
    }

    impl DownloadHandler {
        // CEF's own answer leaving the decision to OnBeforeDownload;
        // tanso's default 0 would cancel every download
        fn can_download(
            &self,
            _browser: &mut Browser,
            _url: &CefString,
            _request_method: &CefString,
        ) -> i32 {
            1
        }

        // Where the file goes (crate::downloads). Returning 0 would let
        // Chromium save it silently into the Downloads folder; every path
        // answers 1
        fn on_before_download(
            &self,
            browser: &mut Browser,
            item: &mut DownloadItem,
            suggested_name: &CefString,
            callback: &mut BeforeDownloadCallback,
        ) -> i32 {
            let page_url = browser
                .main_frame()
                .map(|frame| CefString::from(&frame.url()).to_string())
                .unwrap_or_default();
            // The guard ends with the call before the hook runs
            let (id, ask) = app_browser(&self.app, browser);
            let request = DownloadRequest::new(
                CefString::from(&item.url()).to_string(),
                &page_url,
                suggested_name.to_string(),
                CefString::from(&item.mime_type()).to_string(),
                id,
            );
            match downloads::decide(&self.app, &request, ask) {
                // One dialog per browser at a time (downloads::Downloads);
                // the guard ends with the statement before CEF is called
                Answer::Prompt => {
                    let prompt = SavePrompt {
                        proceed: callback.clone(),
                        name: request.suggested_name().to_owned(),
                    };
                    let now = match id {
                        Some(id) => match self.app.registry().browsers.get_mut(id) {
                            Some(state) => state.downloads.ask(item.id(), prompt),
                            None => Some(prompt),
                        },
                        None => Some(prompt),
                    };
                    if let Some(prompt) = now {
                        ask_where(&self.app, browser, id, item.id(), prompt);
                    }
                }
                Answer::SaveTo(path) => {
                    let path = CefString::from(path.to_string_lossy().as_ref());
                    callback.cont(Some(&path), 0);
                }
                // Nothing is written to its place because it is never
                // continued. CEF would keep it pending; its next update
                // cancels it (a browser never registered keeps it pending
                // until it closes)
                Answer::Refuse => {
                    if let Some(id) = id
                        && let Some(state) = self.app.registry().browsers.get_mut(id)
                    {
                        state.downloads.refuse(item.id());
                    }
                }
            }
            1
        }

        fn on_download_updated(
            &self,
            browser: &mut Browser,
            item: &mut DownloadItem,
            callback: &mut DownloadItemCallback,
        ) {
            let path = CefString::from(&item.full_path()).to_string();
            debug!(
                "[download] {} complete={} canceled={} interrupted={} reason={:?} path={path}",
                item.id(),
                item.is_complete(),
                item.is_canceled(),
                item.is_interrupted(),
                item.interrupt_reason(),
            );
            let cancelled = item.is_canceled() != 0;
            let ended = cancelled || item.is_complete() != 0 || item.is_interrupted() != 0;
            // A refused download is canceled; one asking the user keeps what
            // cancels it in case the user dismisses its dialog
            // (downloads::Downloads). The guard ends with the block
            let cancel = {
                let mut reg = self.app.registry();
                reg.browsers
                    .find_id_by_browser(browser)
                    .and_then(|id| reg.browsers.get_mut(id))
                    .and_then(|state| state.downloads.update(item.id(), Some(callback.clone()), ended))
            };
            if let Some(cancel) = cancel {
                debug!("[download] {} refused: cancelling", item.id());
                cancel.cancel();
            }
        }
    }
}

/// Asks the user where to save download `id` of `browser` with a Save As
/// dialog Kurogane opens itself (downloads::Downloads says why not CEF's).
/// The dialog has the suggested name and its extension filled in.
fn ask_where(
    app: &AppHandle,
    browser: &Browser,
    browser_id: Option<BrowserId>,
    id: u32,
    prompt: SavePrompt,
) {
    let Some(host) = browser.host() else {
        answered(app, browser_id, id, false);
        return;
    };
    let mut filters = CefStringList::new();
    if let Some(extension) = Path::new(&prompt.name).extension() {
        filters.append(&format!(".{}", extension.to_string_lossy()));
    }
    let name = CefString::from(prompt.name.as_str());
    let mut answer = KuroganeSaveDialog::new(
        app.clone(),
        browser_id,
        id,
        prompt.proceed,
        prompt.name,
        page_of(browser),
    );
    host.run_file_dialog(
        FileDialogMode::SAVE,
        None,
        Some(&name),
        Some(&mut filters),
        &mut answer,
    );
}

/// Returns the document `browser` shows by its main frame. A navigation to
/// another document replaces it.
fn page_of(browser: &Browser) -> String {
    browser
        .main_frame()
        .map(|frame| CefString::from(&frame.identifier()).to_string())
        .unwrap_or_default()
}

/// Acts on the answer to the dialog of download `id`. `saved` says whether
/// it named a place. A dismissal cancels the download. The browser's next
/// waiting download then asks. The guard ends with the statement before CEF
/// is called.
fn answered(app: &AppHandle, browser_id: Option<BrowserId>, id: u32, saved: bool) {
    let (cancel, next) = browser_id
        .and_then(|browser_id| {
            let mut reg = app.registry();
            let state = reg.browsers.get_mut(browser_id)?;
            let (cancel, next) = state.downloads.answered(id, saved);
            Some((cancel, next.map(|next| (state.browser.clone(), next))))
        })
        .unwrap_or_default();
    if let Some(cancel) = cancel {
        cancel.cancel();
    }
    if let Some((browser, (next, prompt))) = next {
        ask_where(app, &browser, browser_id, next, prompt);
    }
}

wrap_run_file_dialog_callback! {
    pub struct KuroganeSaveDialog {
        app: AppHandle,
        browser_id: Option<BrowserId>,
        download: u32,
        proceed: BeforeDownloadCallback,
        name: String,
        // The document the dialog opened over (page_of)
        page: String,
    }

    impl RunFileDialogCallback {
        // The place the user chose without CEF's own dialog
        fn on_file_dialog_dismissed(&self, file_paths: Option<&mut CefStringList>) {
            let chosen = file_paths.and_then(|paths| {
                // A borrowed list the copy does not free
                let paths: *mut sys::_cef_string_list_t = paths.into();
                CefStringList::from(paths).into_iter().next()
            });
            if let Some(path) = &chosen {
                self.proceed.cont(Some(&CefString::from(path.as_str())), 0);
                answered(&self.app, self.browser_id, self.download, true);
                return;
            }
            // Chromium drops a dialog's answer (a chosen place too) once the
            // document it opened over is replaced. The user is then asked
            // again rather than the download canceled. The guard ends with
            // the statement
            let browser = self
                .browser_id
                .and_then(|id| self.app.registry().browsers.get(id).map(|state| state.browser.clone()));
            match browser {
                Some(browser) if page_of(&browser) != self.page => {
                    debug!("[download] {} asked again: its page was replaced", self.download);
                    let prompt = SavePrompt {
                        proceed: self.proceed.clone(),
                        name: self.name.clone(),
                    };
                    ask_where(&self.app, &browser, self.browser_id, self.download, prompt);
                }
                _ => answered(&self.app, self.browser_id, self.download, false),
            }
        }
    }
}

//
// PERMISSION HANDLER
//
wrap_permission_handler! {
    pub struct KuroganePermissionHandler {
        app: AppHandle,
    }

    impl PermissionHandler {
        // Chromium's prompt. The download policy answers one for multiple
        // downloads (crate::downloads); the application answers every other
        // (crate::permissions). Every prompt is answered because returning 0
        // would show Chromium's own prompt in a window and leave the request
        // pending forever in an embedded browser
        fn on_show_permission_prompt(
            &self,
            browser: &mut Browser,
            prompt_id: u64,
            requesting_origin: &CefString,
            requested_permissions: u32,
            callback: &mut PermissionPromptCallback,
        ) -> i32 {
            let origin = requesting_origin.to_string();
            debug!("[permission] prompt {prompt_id} for {origin}: {requested_permissions:#x}");
            if downloads::grants_prompt(requested_permissions) {
                debug!("multiple downloads granted to {origin}");
                callback.cont(permissions::prompt_result(true));
                return 1;
            }
            let (id, ask) = app_browser(&self.app, browser);
            let request = PermissionRequest::prompt(&self.app, &origin, requested_permissions, id);
            let allow = match permissions::decide(&self.app, &request, ask) {
                PermissionAnswer::Allow => true,
                PermissionAnswer::Deny => false,
                PermissionAnswer::Later => {
                    let pending = Pending::Prompt {
                        callback: callback.clone(),
                        prompt: prompt_id,
                    };
                    match permissions::hold(&self.app, id, request.id(), pending) {
                        Ok(()) => return 1,
                        Err(_) => false,
                    }
                }
            };
            callback.cont(permissions::prompt_result(allow));
            1
        }

        // A camera, a microphone or the screen (crate::permissions). Every
        // request is answered as every prompt is
        fn on_request_media_access_permission(
            &self,
            browser: &mut Browser,
            frame: &mut Frame,
            requesting_origin: &CefString,
            requested_permissions: u32,
            callback: &mut MediaAccessCallback,
        ) -> i32 {
            let origin = requesting_origin.to_string();
            debug!("[permission] media for {origin}: {requested_permissions:#x}");
            let (id, ask) = app_browser(&self.app, browser);
            let request = PermissionRequest::media(&self.app, &origin, requested_permissions, id);
            let allow = match permissions::decide(&self.app, &request, ask) {
                PermissionAnswer::Allow => true,
                PermissionAnswer::Deny => false,
                PermissionAnswer::Later => {
                    let pending = Pending::Media {
                        callback: callback.clone(),
                        requested: requested_permissions,
                        frame: Some(frame.clone()),
                    };
                    match permissions::hold(&self.app, id, request.id(), pending) {
                        Ok(()) => return 1,
                        Err(_) => false,
                    }
                }
            };
            callback.cont(if allow { requested_permissions } else { 0 });
            1
        }

        // Chromium took its prompt down (answered or gone with its page); a
        // request waiting for the application's answer goes too
        fn on_dismiss_permission_prompt(
            &self,
            browser: &mut Browser,
            prompt_id: u64,
            result: PermissionRequestResult,
        ) {
            debug!("[permission] prompt {prompt_id} ended: {result:?}");
            // The guard ends with the block; what it took goes after it
            let ended = {
                let mut reg = self.app.registry();
                reg.browsers
                    .find_id_by_browser(browser)
                    .and_then(|id| reg.browsers.get_mut(id))
                    .and_then(|state| state.permissions.prompt_ended(prompt_id))
            };
            drop(ended);
        }
    }
}

/// Returns the id of `browser` and whether it is the application's.
/// Chromium's own browsers (DevTools' included) are not. Their requests
/// never reach the application's hooks.
fn app_browser(app: &AppHandle, browser: &Browser) -> (Option<BrowserId>, bool) {
    let reg = app.registry();
    let id = reg.browsers.find_id_by_browser(browser);
    let kind = id
        .and_then(|id| reg.browsers.get(id))
        .map(|state| state.metadata.browser_type);
    (
        id,
        !matches!(kind, Some(BrowserType::DevTools | BrowserType::ChromeUi)),
    )
}

//
// CONTEXT MENU HANDLER
//
wrap_context_menu_handler! {
    pub struct KuroganeContextMenuHandler {
        app: AppHandle,
    }

    impl ContextMenuHandler {
        // Kurogane's menu replaces Chromium's in the application's browsers
        // (crate::context_menu); DevTools' keep their own
        fn on_before_context_menu(
            &self,
            browser: &mut Browser,
            frame: &mut Frame,
            params: &mut ContextMenuParams,
            model: &mut MenuModel,
        ) {
            let (id, ask) = app_browser(&self.app, browser);
            if ask {
                context_menu::build(&self.app, browser, frame, id, params, model);
            }
        }

        // Only what Kurogane put in the menu runs
        fn on_context_menu_command(
            &self,
            browser: &mut Browser,
            _frame: &mut Frame,
            _params: &mut ContextMenuParams,
            command_id: i32,
            _event_flags: EventFlags,
        ) -> i32 {
            let (id, ask) = app_browser(&self.app, browser);
            if !ask {
                return 0;
            }
            context_menu::chosen(&self.app, browser, id, command_id) as i32
        }
    }
}

//
// FRAME HANDLER
//
wrap_frame_handler! {
    pub struct KuroganeFrameHandler {
        app: AppHandle,
        offscreen: Option<OffscreenClient>,
    }

    impl FrameHandler {
        // A frame's document ends with its last notification
        fn on_frame_destroyed(&self, _browser: &mut Browser, frame: &mut Frame) {
            if let Some(offscreen) = &self.offscreen {
                crate::offscreen::field::frame_gone(offscreen, frame);
            }
            self.app.router().frame_gone(frame);
        }
    }
}

//
// LOAD HANDLER
//
wrap_load_handler! {
    pub struct KuroganeLoadHandler {
        app: AppHandle,
    }

    impl LoadHandler {
        fn on_load_start(
            &self,
            browser: &mut Browser,
            frame: &mut Frame,
            _transition_type: TransitionType,
        ) {
            let u: CefString = (&frame.url()).into();
            debug!("[LoadHandler] START {}", u.to_string());
            // A browser the runtime does not know sends nothing it keeps
            let browser_id = self.app.registry().browsers.find_id_by_browser(browser);
            if let Some(browser_id) = browser_id {
                self.app.router().document_committed(frame, browser_id);
            }
        }

        fn on_load_end(
            &self,
            _browser: &mut Browser,
            frame: &mut Frame,
            http_status_code: i32,
        ) {
            let u: CefString = (&frame.url()).into();
            debug!("[LoadHandler] END {} status={}", u.to_string(), http_status_code);
        }

        fn on_load_error(
            &self,
            _browser: &mut Browser,
            _frame: &mut Frame,
            error_code: Errorcode,
            error_text: Option<&CefString>,
            failed_url: &CefString,
        ) {
            let err = error_text.map(|s| s.to_string()).unwrap_or_default();
            let url = failed_url.to_string();
            debug!("[LoadHandler] ERROR {:?} '{}' {}", error_code, err, url);
        }
    }
}

//
// DISPLAY HANDLER
//
// Every other method keeps CEF's default as tanso's defaults return it
wrap_display_handler! {
    pub struct KuroganeDisplayHandler {
        app: AppHandle,
        // The host of an offscreen browser showing its cursor and tooltip
        offscreen: Option<OffscreenClient>,
    }

    impl DisplayHandler {
        fn on_tooltip(&self, _browser: &mut Browser, text: Option<&mut CefString>) -> ::std::os::raw::c_int {
            let Some(offscreen) = &self.offscreen else {
                return 0;
            };
            let text = text.map(|text| text.to_string()).filter(|text| !text.is_empty());
            offscreen.push(OffscreenEvent::Tooltip(text));
            1
        }

        #[cfg(target_os = "windows")]
        fn on_cursor_change(
            &self,
            _browser: &mut Browser,
            _cursor: sys::HCURSOR,
            type_: CursorType,
            custom_cursor_info: &CursorInfo,
        ) -> ::std::os::raw::c_int {
            offscreen_cursor(self.offscreen.as_ref(), type_, custom_cursor_info)
        }

        #[cfg(target_os = "linux")]
        fn on_cursor_change(
            &self,
            _browser: &mut Browser,
            _cursor: ::std::os::raw::c_ulong,
            type_: CursorType,
            custom_cursor_info: &CursorInfo,
        ) -> ::std::os::raw::c_int {
            offscreen_cursor(self.offscreen.as_ref(), type_, custom_cursor_info)
        }

        #[cfg(target_os = "macos")]
        fn on_cursor_change(
            &self,
            _browser: &mut Browser,
            _cursor: *mut u8,
            type_: CursorType,
            custom_cursor_info: &CursorInfo,
        ) -> ::std::os::raw::c_int {
            offscreen_cursor(self.offscreen.as_ref(), type_, custom_cursor_info)
        }

        // A window takes its page's title as a browser tab does unless the
        // application's options fixed one (crate::window). CEF never titles
        // a Views window by itself
        fn on_title_change(&self, browser: &mut Browser, title: Option<&CefString>) {
            let Some(title) = title else {
                return;
            };
            // The guard ends with the block before the window is titled and
            // the application told. Every window follows its page including
            // DevTools'; the application hears of its own browsers
            let (window, change) = {
                let reg = self.app.registry();
                let window = reg
                    .browsers
                    .find_id_by_browser(browser)
                    .and_then(|id| reg.windows.window_id_for_browser(id))
                    .and_then(|id| reg.windows.get(id))
                    .filter(|state| state.follows_title)
                    .map(|state| state.window.clone());
                let change = application_browser(&reg, browser)
                    .map(|(id, window)| TitleChange::new(title.to_string(), Some(id), window));
                (window, change)
            };
            if let Some(window) = window {
                window.set_title(Some(title));
            }
            if let Some(change) = change {
                page_events::report_title(&self.app, &change);
            }
        }

        // CEF's window enters and leaves fullscreen with the page (Chrome
        // style); the application hears of it
        fn on_fullscreen_mode_change(
            &self,
            browser: &mut Browser,
            fullscreen: ::std::os::raw::c_int,
        ) {
            // The guard ends with the statement
            let place = application_browser(&self.app.registry(), browser);
            if let Some((id, window)) = place {
                let change = FullscreenChange::new(fullscreen != 0, Some(id), window);
                page_events::report_fullscreen(&self.app, &change);
            }
        }
    }
}

//
// FILE DIALOGS
//
// A page's file chooser asks the application's hook (crate::file_dialog).
// Kurogane's own Save As for a download, DevTools' and Chromium's own
// browsers' dialogs keep CEF's default
wrap_dialog_handler! {
    pub struct KuroganeDialogHandler {
        app: AppHandle,
    }

    impl DialogHandler {
        fn on_file_dialog(
            &self,
            browser: &mut Browser,
            mode: FileDialogMode,
            title: Option<&CefString>,
            default_file_path: Option<&CefString>,
            accept_filters: Option<&mut CefStringList>,
            _accept_extensions: Option<&mut CefStringList>,
            _accept_descriptions: Option<&mut CefStringList>,
            callback: &mut FileDialogCallback,
        ) -> ::std::os::raw::c_int {
            let Some(kind) = FileDialogKind::from_cef(mode) else {
                return 0;
            };
            // The guard ends with the block before the hook runs
            let id = {
                let reg = self.app.registry();
                let Some((id, _)) = application_browser(&reg, browser) else {
                    return 0;
                };
                // One Save As at a time is open per browser; a Save dialog
                // while a download's is open is that one
                let saving = reg
                    .browsers
                    .get(id)
                    .is_some_and(|state| state.downloads.is_asking());
                if kind == FileDialogKind::Save && saving {
                    return 0;
                }
                id
            };
            // The frame with the focus is the one whose control the user
            // activated
            let frame = browser.focused_frame().or_else(|| browser.main_frame());
            let origin_url = frame
                .map(|frame| CefString::from(&frame.url()).to_string())
                .unwrap_or_default();
            let request = FileDialogRequest::new(
                &self.app,
                kind,
                title.map(CefString::to_string).unwrap_or_default(),
                default_file_path.map(CefString::to_string).unwrap_or_default(),
                file_dialog::lent_strings(accept_filters),
                &origin_url,
                Some(id),
            );
            match file_dialog::decide(&self.app, &request) {
                file_dialog::Answer::Default => 0,
                file_dialog::Answer::Files(files) => {
                    file_dialog::complete(callback, &files);
                    1
                }
                file_dialog::Answer::Later => {
                    if let Err(callback) = file_dialog::hold(&self.app, &request, callback.clone()) {
                        callback.cancel();
                    }
                    1
                }
            }
        }
    }
}

//
// DRAGS
//
// A drag from another application asks the application's hook as it enters
// (crate::drag). DevTools' and Chromium's own browsers' drags go on
wrap_drag_handler! {
    pub struct KuroganeDragHandler {
        app: AppHandle,
    }

    impl DragHandler {
        fn on_drag_enter(
            &self,
            browser: &mut Browser,
            data: &mut DragData,
            _mask: DragOperationsMask,
        ) -> ::std::os::raw::c_int {
            // The guard ends with the statement before the hook runs
            let Some((id, _)) = application_browser(&self.app.registry(), browser) else {
                return 0;
            };
            let mut paths = CefStringList::new();
            let files = if data.is_file() != 0 && data.file_paths(&mut paths) != 0 {
                paths.into_iter().filter_map(drag::non_empty).collect()
            } else {
                Vec::new()
            };
            let present = |value: String| (!value.is_empty()).then_some(value);
            let link = (data.is_link() != 0)
                .then(|| CefString::from(&data.link_url()).to_string())
                .and_then(present);
            let text = (data.is_fragment() != 0)
                .then(|| CefString::from(&data.fragment_text()).to_string())
                .and_then(present);
            let page = browser
                .main_frame()
                .map(|frame| CefString::from(&frame.url()).to_string())
                .unwrap_or_default();
            let drag = DragEnter::new(files, link, text, &page, Some(id));
            drag::refused(&self.app, &drag).into()
        }
    }
}

/// Returns the id and window of `browser` when it is a registered browser
/// of the application's rather than DevTools or one of Chromium's own.
fn application_browser(
    reg: &crate::registry::Registry,
    browser: &Browser,
) -> Option<(BrowserId, Option<crate::window_registry::WindowId>)> {
    let id = reg.browsers.find_id_by_browser(browser)?;
    let kind = reg.browsers.get(id)?.metadata.browser_type;
    if matches!(kind, BrowserType::DevTools | BrowserType::ChromeUi) {
        return None;
    }
    Some((id, reg.windows.window_id_for_browser(id)))
}

//
// JS DIALOGS
//
// A page's beforeunload goes to the application's hook unless no page may
// cancel. Every other dialog keeps CEF's default
wrap_jsdialog_handler! {
    pub struct KuroganeJsdialogHandler {
        app: AppHandle,
    }

    impl JsdialogHandler {
        fn on_before_unload_dialog(
            &self,
            browser: &mut Browser,
            _message_text: Option<&CefString>,
            is_reload: ::std::os::raw::c_int,
            callback: &mut JsdialogCallback,
        ) -> ::std::os::raw::c_int {
            // The guard ends with the block, before the hook runs
            let (known, id, forced, offscreen) = {
                let reg = self.app.registry();
                let known = reg.browsers.find_id_by_browser(browser);
                let state = known.and_then(|id| reg.browsers.get(id));
                (
                    known,
                    application_browser(&reg, browser).map(|(id, _)| id),
                    state.is_some_and(|state| state.force_closed),
                    state.is_some_and(|state| state.metadata.rendering == Rendering::Offscreen),
                )
            };
            let decision = match id {
                _ if forced || self.app.is_ending() => UnloadDecision::Leave,
                Some(id) => before_unload::decide(&self.app, &BeforeUnload::new(id, is_reload != 0)),
                None => UnloadDecision::Default,
            };
            let leaves = match decision {
                UnloadDecision::Leave => true,
                UnloadDecision::Stay => false,
                // On macOS CEF would prompt for a browser with no window and
                // never finish its close
                UnloadDecision::Default if offscreen => true,
                UnloadDecision::Default => {
                    debug!("[Close] beforeunload cef_id={} asks the user", browser.identifier());
                    if let Some(id) = known {
                        self.app.registry().browsers.asks_user(id, true);
                    }
                    return 0;
                }
            };
            debug!("[Close] beforeunload answered cef_id={} leaves={leaves}", browser.identifier());
            callback.cont(leaves.into(), None);
            1
        }
    }
}

//
// CLIENT
//
wrap_client! {
    pub struct KuroganeClient {
        app: AppHandle,
        // What the browsers of this client are aside from popups
        browser_type: BrowserType,
        // The browser a DevTools browser inspects (on_before_dev_tools_popup)
        inspects: Option<BrowserId>,
        surface: Surface,
    }

    impl Client {
        fn command_handler(&self) -> Option<CommandHandler> {
            Some(KuroganeCommandHandler::new(self.app.clone()))
        }

        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(KuroganeDisplayHandler::new(self.app.clone(), self.surface.offscreen().cloned()))
        }

        // Only for an offscreen browser whose handler CEF asks on every paint
        fn render_handler(&self) -> Option<RenderHandler> {
            self.surface.offscreen().map(OffscreenClient::render_handler)
        }

        fn download_handler(&self) -> Option<DownloadHandler> {
            Some(KuroganeDownloadHandler::new(self.app.clone()))
        }

        fn frame_handler(&self) -> Option<FrameHandler> {
            Some(KuroganeFrameHandler::new(
                self.app.clone(),
                self.surface.offscreen().cloned(),
            ))
        }

        fn load_handler(&self) -> Option<LoadHandler> {
            Some(KuroganeLoadHandler::new(self.app.clone()))
        }

        fn permission_handler(&self) -> Option<PermissionHandler> {
            Some(KuroganePermissionHandler::new(self.app.clone()))
        }

        fn context_menu_handler(&self) -> Option<ContextMenuHandler> {
            Some(KuroganeContextMenuHandler::new(self.app.clone()))
        }

        fn jsdialog_handler(&self) -> Option<JsdialogHandler> {
            Some(KuroganeJsdialogHandler::new(self.app.clone()))
        }

        // Only for an application that answers file dialogs
        fn dialog_handler(&self) -> Option<DialogHandler> {
            let wanted = self.app.hooks().is_some_and(|hooks| hooks.file_dialog.is_some());
            wanted.then(|| KuroganeDialogHandler::new(self.app.clone()))
        }

        // Only for an application that decides drags
        fn drag_handler(&self) -> Option<DragHandler> {
            let wanted = self.app.hooks().is_some_and(|hooks| hooks.drag_enter.is_some());
            wanted.then(|| KuroganeDragHandler::new(self.app.clone()))
        }

        // Kurogane's shortcuts run from it in every application
        // (crate::shortcuts)
        fn keyboard_handler(&self) -> Option<KeyboardHandler> {
            Some(KuroganeKeyboardHandler::new(self.app.clone()))
        }

        // Only OnBeforeBrowse and OnOpenURLFromTab are answered; every other
        // method keeps CEF's default as tanso's defaults return it
        fn request_handler(&self) -> Option<RequestHandler> {
            Some(KuroganeRequestHandler::new(
                self.app.clone(),
                self.surface.offscreen().is_some(),
            ))
        }

        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(KuroganeLifeSpanHandler::new(self.app.clone(), self.browser_type, self.inspects, self.surface.clone()))
        }

        fn on_process_message_received(
            &self,
            browser: &mut Browser,
            frame: &mut Frame,
            source_process: ProcessId,
            msg: &mut ProcessMessage,
        ) -> i32 {
            // Only handle messages from renderer
            if source_process != ProcessId::RENDERER {
                return 0;
            }

            // Renderer-controlled bytes drive everything below; a panic must
            // not unwind across this CEF callback and abort the process
            let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // Resolve browser identity from the registry
                let browser_id = {
                    let reg = self.app.registry();
                    reg.browsers.find_id_by_browser(browser)
                };
                crate::ipc::handle_ipc_message(&self.app, browser, frame, msg, browser_id)
            }));
            match handled {
                Ok(true) => 1,
                // Not IPC. A document's opacity comes here; IPC's own
                // messages carry it with them so their path never does
                Ok(false) => {
                    (context_menu::opaque_document(&self.app, browser, frame, msg)
                        || self.focused_field(browser, frame, msg)) as i32
                }
                Err(_) => {
                    debug!("[IPC Browser] dispatch panicked; message dropped");
                    1
                }
            }
        }
    }
}

impl KuroganeClient {
    /// Takes the focused-field report `message` of `frame` in `browser` for
    /// an offscreen browser's events; another browser hears nothing of it.
    /// Returns whether `message` was one.
    fn focused_field(&self, browser: &Browser, frame: &Frame, message: &ProcessMessage) -> bool {
        match &self.surface {
            Surface::Offscreen(offscreen) => {
                crate::offscreen::field::take(offscreen, browser, frame, message)
            }
            _ => crate::offscreen::field::is_report(message),
        }
    }
}

impl Drop for KuroganeClient {
    fn drop(&mut self) {
        debug!("KuroganeClient dropped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_disposition_names_the_kind_of_window_asked_for() {
        for (disposition, kind) in [
            (
                WindowOpenDisposition::NEW_FOREGROUND_TAB,
                NewWindowKind::Tab,
            ),
            (WindowOpenDisposition::SINGLETON_TAB, NewWindowKind::Tab),
            (WindowOpenDisposition::SWITCH_TO_TAB, NewWindowKind::Tab),
            (
                WindowOpenDisposition::NEW_BACKGROUND_TAB,
                NewWindowKind::BackgroundTab,
            ),
            (WindowOpenDisposition::NEW_POPUP, NewWindowKind::Popup),
            (WindowOpenDisposition::NEW_WINDOW, NewWindowKind::Window),
            (WindowOpenDisposition::OFF_THE_RECORD, NewWindowKind::Window),
            (
                WindowOpenDisposition::NEW_PICTURE_IN_PICTURE,
                NewWindowKind::PictureInPicture,
            ),
        ] {
            assert_eq!(new_window_kind(disposition), kind, "{disposition:?}");
        }
    }

    #[test]
    fn new_tabs_and_windows_are_new_windows_and_nothing_else_is() {
        for disposition in [
            WindowOpenDisposition::NEW_FOREGROUND_TAB,
            WindowOpenDisposition::NEW_BACKGROUND_TAB,
            WindowOpenDisposition::NEW_WINDOW,
            WindowOpenDisposition::NEW_POPUP,
            WindowOpenDisposition::OFF_THE_RECORD,
            WindowOpenDisposition::SINGLETON_TAB,
        ] {
            assert!(opens_new_window(disposition), "{disposition:?}");
        }
        for disposition in [
            WindowOpenDisposition::CURRENT_TAB,
            WindowOpenDisposition::SAVE_TO_DISK,
            WindowOpenDisposition::IGNORE_ACTION,
            WindowOpenDisposition::UNKNOWN,
        ] {
            assert!(!opens_new_window(disposition), "{disposition:?}");
        }
    }

    #[test]
    fn page_first_keys_are_shortcuts_and_the_rest_are_left_as_cef_set_them() {
        for (route, handled, shortcut) in [
            (Route::On, 0, 7),
            (Route::Taken, 1, 7),
            (Route::Run(c"IDC_CLOSE_TAB"), 1, 7),
            (Route::PageFirst, 0, 1),
        ] {
            // 7 stands for whatever CEF passed in
            let mut is_keyboard_shortcut = 7;
            assert_eq!(
                answer_key(route, &mut is_keyboard_shortcut),
                handled,
                "{route:?}"
            );
            assert_eq!(is_keyboard_shortcut, shortcut, "{route:?}");
        }
    }
}
