use std::collections::HashMap;
use tanso::{Browser, DownloadItemCallback, ImplBrowser};
use tracing::debug;
use crate::acl::Origin;
use crate::downloads::{Downloads, SavePrompt};
use crate::context_menu::OpenMenu;
use crate::ipc::FrameId;
use crate::file_dialog::PendingFileDialogs;
use crate::permissions::PendingPermissions;
use crate::window::PendingPopups;

/// Identifier of a browser. It is never reused while the application runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BrowserId(u32);

impl BrowserId {
    /// Identifier as a number.
    pub fn as_u32(&self) -> u32 {
        self.0
    }

    #[cfg(test)]
    pub(crate) fn new(id: u32) -> Self {
        Self(id)
    }
}

/// Kind of a browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BrowserType {
    /// Start window's browser, a browser of
    /// [`AppInstance::create_window`](crate::AppInstance::create_window) or one
    /// embedded with
    /// [`AppInstance::create_child_browser`](crate::AppInstance::create_child_browser).
    Main,
    /// A window a page opened. Its parent is the browser that opened it.
    Popup,
    /// Chromium's developer tools. Its parent is the browser it inspects.
    DevTools,
    /// A browser Chromium opened on its own (a window restored from an
    /// earlier session for example). It closes with the application rather
    /// than keeping it running.
    ChromeUi,
}

/// Where a browser draws its pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rendering {
    /// A window of its own (Kurogane's, a popup's or DevTools').
    Window,
    /// Application's own window for
    /// [`AppInstance::create_child_browser`](crate::AppInstance::create_child_browser).
    Embedded,
    /// Frames handed to the application for
    /// [`AppInstance::create_offscreen_browser`](crate::AppInstance::create_offscreen_browser).
    Offscreen,
}

/// What the runtime knows about an open browser as
/// [`AppHandle::browsers`](crate::AppHandle::browsers) lists it.
#[derive(Debug, Clone)]
pub struct BrowserMetadata {
    /// Browser identifier.
    pub id: BrowserId,
    /// Kind of browser.
    pub browser_type: BrowserType,
    /// Where the browser draws.
    pub rendering: Rendering,
    /// Browser that opened a popup or that DevTools inspects. None for a
    /// `Main` or `ChromeUi` browser.
    pub parent_id: Option<BrowserId>,
    /// Same browser as `parent_id`.
    pub opener_id: Option<BrowserId>,
    /// When the runtime first saw the browser.
    pub created_at: std::time::Instant,
}

pub(crate) struct BrowserEntry {
    pub browser: Browser,
    pub metadata: BrowserMetadata,
    /// Popups this browser opened that are not shown yet; they go with it.
    pub pending_popups: PendingPopups,
    /// Origins let into this browser besides the application's own. The
    /// application's loads, the popup it is and the navigation hook let them
    /// in (see [`crate::navigation`]).
    admitted: Vec<Origin>,
    /// Ids of the popups this browser's page was allowed and the origin each
    /// was opened to. The popup's own navigation there takes the entry and
    /// lets that origin into the popup.
    popup_origins: Vec<(i32, Origin)>,
    /// This browser's downloads Kurogane holds, those asking the user (one
    /// Save As dialog at a time) and those refused; they go with the browser.
    pub downloads: Downloads<SavePrompt, DownloadItemCallback>,
    /// This browser's permission requests waiting for the application's
    /// answer (see [`crate::permissions`]); its close denies them.
    pub permissions: PendingPermissions,
    /// This browser's file dialogs waiting for the application's answer
    /// (see [`crate::file_dialog`]); its close cancels them.
    pub file_dialogs: PendingFileDialogs,
    /// Last context menu this browser showed and what its items run
    /// (see [`crate::context_menu`]).
    pub context_menu: Option<OpenMenu>,
    /// Frames whose document's own origin is opaque (a sandboxed document)
    /// as their renderer reports them
    /// ([`crate::context_menu::opaque_document`]).
    pub opaque_documents: Vec<FrameId>,
    /// Whether the application closed this browser with `force`.
    pub force_closed: bool,
    /// Whether Chromium asked the user about this browser's `beforeunload`
    /// and may still be asking ([`crate::before_unload::asks_user`]).
    pub asks_user: bool,
}

impl BrowserEntry {
    /// Returns whether `origin` was let into this browser. An opaque origin
    /// never is.
    pub(crate) fn admits(&self, origin: &Origin) -> bool {
        !origin.is_opaque() && self.admitted.contains(origin)
    }

    /// Lets `origin` into this browser; an opaque one is not let in.
    pub(crate) fn admit(&mut self, origin: Origin) {
        if !origin.is_opaque() && !self.admitted.contains(&origin) {
            self.admitted.push(origin);
        }
    }

    /// Records that popup `popup_id` this browser's page asked for opens to
    /// `origin`.
    pub(crate) fn opens_popup(&mut self, popup_id: i32, origin: Origin) {
        self.popup_origins.push((popup_id, origin));
    }

    /// Forgets popup `popup_id` once CEF gives up on it.
    pub(crate) fn popup_aborted(&mut self, popup_id: i32) {
        self.popup_origins.retain(|(id, _)| *id != popup_id);
    }

    /// Takes the entry of a popup opened to `origin`. Returns whether there
    /// was one.
    pub(crate) fn take_popup_origin(&mut self, origin: &Origin) -> bool {
        match self
            .popup_origins
            .iter()
            .position(|(_, opened)| opened == origin)
        {
            Some(index) => {
                self.popup_origins.remove(index);
                true
            }
            None => false,
        }
    }
}

pub(crate) struct BrowserRegistry {
    browsers: HashMap<BrowserId, BrowserEntry>,
    lookup: HashMap<i32, BrowserId>,
    next_id: u32,
}

impl BrowserRegistry {
    pub fn new() -> Self {
        Self {
            browsers: HashMap::new(),
            lookup: HashMap::new(),
            next_id: 1,
        }
    }

    /// Registers `browser` when it is new and returns its id.
    ///
    /// CEF reports a browser to more than one handler and does not promise
    /// their order. Each handler registers it and the first one wins. The
    /// popup path then refines it with [`Self::classify`].
    pub fn ensure_registered(
        &mut self,
        browser: &Browser,
        browser_type: BrowserType,
        parent_id: Option<BrowserId>,
        rendering: Rendering,
    ) -> BrowserId {
        match self.find_id_by_browser(browser) {
            Some(id) => id,
            None => self.insert(browser.clone(), browser_type, parent_id, rendering),
        }
    }

    /// Notes that the application closes browser `id` with `force`. CEF still
    /// asks its page.
    pub fn force_closed(&mut self, id: BrowserId) {
        if let Some(state) = self.browsers.get_mut(&id) {
            state.force_closed = true;
        }
    }

    /// Notes whether Chromium's `beforeunload` prompt is open over browser
    /// `id`.
    pub fn asks_user(&mut self, id: BrowserId, asks: bool) {
        if let Some(state) = self.browsers.get_mut(&id) {
            state.asks_user = asks;
        }
    }

    /// Sets the type of a registered browser and the browser that opened it.
    pub fn classify(
        &mut self,
        id: BrowserId,
        browser_type: BrowserType,
        parent_id: Option<BrowserId>,
    ) {
        if let Some(state) = self.browsers.get_mut(&id) {
            state.metadata.browser_type = browser_type;
            state.metadata.parent_id = parent_id;
            state.metadata.opener_id = parent_id;
        }
    }

    fn insert(
        &mut self,
        browser: Browser,
        browser_type: BrowserType,
        parent_id: Option<BrowserId>,
        rendering: Rendering,
    ) -> BrowserId {
        let id = BrowserId(self.next_id);
        self.next_id += 1;
        let cef_id = browser.identifier();
        let state = BrowserEntry {
            browser,
            metadata: BrowserMetadata {
                id,
                browser_type,
                rendering,
                parent_id,
                opener_id: parent_id,
                created_at: std::time::Instant::now(),
            },
            pending_popups: PendingPopups::default(),
            admitted: Vec::new(),
            popup_origins: Vec::new(),
            downloads: Downloads::default(),
            permissions: PendingPermissions::default(),
            file_dialogs: PendingFileDialogs::default(),
            context_menu: None,
            opaque_documents: Vec::new(),
            force_closed: false,
            asks_user: false,
        };
        debug!(
            "[BrowserRegistry] registered browser {} (type={:?})",
            id.0, browser_type
        );
        self.lookup.insert(cef_id, id);
        self.browsers.insert(id, state);
        id
    }

    /// Removes browser `id` and returns its entry. The caller releases it
    /// outside the registry's lock.
    pub fn unregister(&mut self, id: BrowserId) -> Option<BrowserEntry> {
        let state = self.browsers.remove(&id)?;
        self.lookup.remove(&state.browser.identifier());
        debug!("[BrowserRegistry] unregistered browser {}", id.0);
        Some(state)
    }

    pub fn count(&self) -> usize {
        self.browsers.len()
    }

    /// Returns whether any browser besides those Chromium opened on its own
    /// is left.
    pub fn has_app_browsers(&self) -> bool {
        self.browsers
            .values()
            .any(|state| state.metadata.browser_type != BrowserType::ChromeUi)
    }

    /// Returns the browsers Chromium opened on its own.
    pub fn chrome_ui_browsers(&self) -> Vec<Browser> {
        self.browsers
            .values()
            .filter(|state| state.metadata.browser_type == BrowserType::ChromeUi)
            .map(|state| state.browser.clone())
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.browsers.is_empty()
    }

    pub fn get(&self, id: BrowserId) -> Option<&BrowserEntry> {
        self.browsers.get(&id)
    }

    pub fn get_mut(&mut self, id: BrowserId) -> Option<&mut BrowserEntry> {
        self.browsers.get_mut(&id)
    }

    pub fn find_id_by_cef_id(&self, cef_id: i32) -> Option<BrowserId> {
        self.lookup.get(&cef_id).copied()
    }

    pub fn find_id_by_browser(&self, browser: &Browser) -> Option<BrowserId> {
        self.find_id_by_cef_id(browser.identifier())
    }

    pub fn browser_parent(&self, id: BrowserId) -> Option<BrowserId> {
        self.browsers.get(&id).and_then(|s| s.metadata.parent_id)
    }

    pub fn browser_opener(&self, id: BrowserId) -> Option<BrowserId> {
        self.browsers.get(&id).and_then(|s| s.metadata.opener_id)
    }

    pub fn children_of(&self, parent_id: BrowserId) -> Vec<BrowserId> {
        self.browsers
            .iter()
            .filter(|(_, s)| s.metadata.parent_id == Some(parent_id))
            .map(|(id, _)| *id)
            .collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&BrowserId, &BrowserEntry)> {
        self.browsers.iter()
    }
}
