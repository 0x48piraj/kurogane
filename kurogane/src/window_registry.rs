use std::collections::HashMap;
use tanso::{Rect, Window};
use crate::browser_registry::BrowserId;
use crate::window_closing::Closing;
use crate::window_options::WindowState;
use tracing::debug;

/// Window identifier never reused while the application runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowId(u32);

impl WindowId {
    /// Identifier as a number.
    pub fn as_u32(&self) -> u32 {
        self.0
    }
}

/// What the runtime knows about an open window as
/// [`AppHandle::windows`](crate::AppHandle::windows) reports it.
#[derive(Debug, Clone)]
pub struct WindowMetadata {
    /// Window identifier.
    pub id: WindowId,
    /// When the runtime first saw the window.
    pub created_at: std::time::Instant,
}

pub(crate) struct WindowEntry {
    pub window: Window,
    pub browser_id: Option<BrowserId>,
    pub metadata: WindowMetadata,
    /// Whether the window takes its page's title (crate::window).
    pub follows_title: bool,
    pub kind: WindowKind,
    /// Where the window is in its normal state (neither maximized, minimized
    /// nor fullscreen) and restores to (crate::window).
    pub restored: Option<Rect>,
    /// Normal size the window last showed at that waits to settle before it
    /// becomes `restored` (`SIZES_SETTLE`).
    settling: Option<Settling>,
    /// State the window last showed in while not minimized and comes back as
    /// once restored (crate::window_closing).
    pub shown: WindowState,
}

/// Whether a window's normal size waits to settle before it counts as where
/// the window restores to. On macOS each frame of a zoom's animation shows a
/// normal size; only a size the window holds counts. Elsewhere a maximize is
/// one report that carries its state.
const SIZES_SETTLE: bool = cfg!(target_os = "macos");

/// Normal size a window showed at that is waiting to settle.
struct Settling {
    bounds: Rect,
    /// Report it came from; a later report replaces it.
    generation: u64,
}

/// What opened a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowKind {
    /// Application window (the start window, create_window's or one a page
    /// opened as the application's). The application hears of its close
    /// (crate::window_closing).
    Application,
    /// A page's popup or DevTools.
    Popup,
}

pub(crate) struct WindowRegistry {
    windows: HashMap<WindowId, WindowEntry>,
    lookup: HashMap<BrowserId, WindowId>,
    /// Names the application gave its windows (WindowOptions::name). Each
    /// window holds its name from its ID on until its close is reported.
    names: HashMap<String, WindowId>,
    next_id: u32,
    /// Number of the last bounds report; a settling size waits under it.
    generation: u64,
}

impl WindowRegistry {
    pub fn new() -> Self {
        Self {
            windows: HashMap::new(),
            lookup: HashMap::new(),
            names: HashMap::new(),
            next_id: 1,
            generation: 0,
        }
    }

    pub fn allocate_id(&mut self) -> WindowId {
        let id = WindowId(self.next_id);
        self.next_id += 1;
        id
    }

    /// Allocates an ID for a new window named `name` that holds the name from
    /// now on. The error is the open window holding the name already.
    pub fn allocate_named(&mut self, name: &str) -> Result<WindowId, WindowId> {
        if let Some(&holder) = self.names.get(name) {
            return Err(holder);
        }
        let id = self.allocate_id();
        self.names.insert(name.to_owned(), id);
        Ok(id)
    }

    /// Lets go of the name window `id` holds and returns it.
    pub fn release_name(&mut self, id: WindowId) -> Option<String> {
        let name = self
            .names
            .iter()
            .find_map(|(name, holder)| (*holder == id).then(|| name.clone()))?;
        self.names.remove(&name);
        Some(name)
    }

    /// Returns the window that holds `name`.
    pub fn window_named(&self, name: &str) -> Option<WindowId> {
        self.names.get(name).copied()
    }

    pub fn insert(
        &mut self,
        id: WindowId,
        window: Window,
        browser_id: Option<BrowserId>,
        follows_title: bool,
        kind: WindowKind,
        shown: WindowState,
    ) {
        let entry = WindowEntry {
            window,
            browser_id,
            metadata: WindowMetadata {
                id,
                created_at: std::time::Instant::now(),
            },
            follows_title,
            kind,
            restored: None,
            settling: None,
            shown,
        };

        debug!(
            "[WindowRegistry] registered window {} (browser={:?})",
            id.as_u32(),
            browser_id
        );

        if let Some(bid) = browser_id {
            self.lookup.insert(bid, id);
        }

        self.windows.insert(id, entry);
    }

    pub fn unregister(&mut self, id: WindowId) -> bool {
        // A window let go of its name when its browser closed; one that never
        // had a browser still holds it
        self.release_name(id);
        if let Some(entry) = self.windows.remove(&id) {
            if let Some(bid) = entry.browser_id {
                self.lookup.remove(&bid);
            }
            debug!("[WindowRegistry] unregistered window {}", id.0);
            true
        } else {
            false
        }
    }

    pub fn count(&self) -> usize {
        self.windows.len()
    }

    pub fn get(&self, id: WindowId) -> Option<&WindowEntry> {
        self.windows.get(&id)
    }

    /// Records that window `id` restores to `bounds` (crate::window).
    pub fn set_restored(&mut self, id: WindowId, bounds: Rect) {
        if let Some(entry) = self.windows.get_mut(&id) {
            entry.restored = Some(bounds);
        }
    }

    /// Records that window `id` shows in `state` at `bounds` while not
    /// minimized (crate::window). Bounds it shows normally at are where it
    /// restores to either at once or once they settle (`SIZES_SETTLE`). A
    /// maximized or fullscreen window's bounds are its display's. Returns the
    /// generation [`WindowRegistry::settle`] takes when the bounds settle.
    pub fn shown(&mut self, id: WindowId, state: WindowState, bounds: &Rect) -> Option<u64> {
        self.generation += 1;
        let generation = self.generation;
        let entry = self.windows.get_mut(&id)?;
        entry.shown = state;
        entry.settling = None;
        match state {
            WindowState::Normal if SIZES_SETTLE => {
                entry.settling = Some(Settling {
                    bounds: *bounds,
                    generation,
                });
                Some(generation)
            }
            WindowState::Normal => {
                entry.restored = Some(*bounds);
                None
            }
            WindowState::Minimized
            | WindowState::Maximized
            | WindowState::Fullscreen
            | WindowState::Hidden => None,
        }
    }

    /// Makes the normal size window `id` showed at in report `generation`
    /// where it restores to. It counts when no later report replaced it and
    /// `normal` says the window still shows normally; otherwise it drops.
    pub fn settle(&mut self, id: WindowId, generation: u64, normal: bool) {
        let Some(entry) = self.windows.get_mut(&id) else {
            return;
        };
        let Some(settled) = entry
            .settling
            .take_if(|settling| settling.generation == generation)
        else {
            return;
        };
        if normal {
            entry.restored = Some(settled.bounds);
        }
    }

    /// Returns the close report of application window `id` once its browser
    /// has closed (crate::window_closing). The window lets go of its name.
    /// None for a popup's window.
    pub fn closing(&mut self, id: WindowId) -> Option<Closing> {
        let entry = self.windows.get(&id)?;
        let (window, restored, shown) = match entry.kind {
            WindowKind::Application => (entry.window.clone(), entry.restored, entry.shown),
            WindowKind::Popup => return None,
        };
        Some(Closing {
            id,
            name: self.release_name(id),
            window,
            restored,
            shown,
        })
    }

    /// Returns the open browser and the name of application window `id`. None
    /// for a popup's window.
    pub fn closable(&self, id: WindowId) -> Option<(BrowserId, Option<String>)> {
        let entry = self.windows.get(&id)?;
        if entry.kind != WindowKind::Application {
            return None;
        }
        let name = self
            .names
            .iter()
            .find(|&(_, named)| *named == id)
            .map(|(name, _)| name.clone());
        Some((entry.browser_id?, name))
    }

    /// Every registered window.
    pub fn all(&self) -> Vec<Window> {
        self.windows.values().map(|s| s.window.clone()).collect()
    }

    /// Returns windows whose browser is still being created or has already gone.
    pub fn unlinked(&self) -> Vec<Window> {
        self.windows
            .values()
            .filter(|s| s.browser_id.is_none())
            .map(|s| s.window.clone())
            .collect()
    }

    pub fn window_id_for_browser(&self, browser_id: BrowserId) -> Option<WindowId> {
        self.lookup.get(&browser_id).copied()
    }

    /// Records that `browser_id` is the browser shown in window `id`.
    ///
    /// Returns false when no such window is registered.
    pub fn link(&mut self, id: WindowId, browser_id: BrowserId) -> bool {
        let Some(entry) = self.windows.get_mut(&id) else {
            return false;
        };
        entry.browser_id = Some(browser_id);
        self.lookup.insert(browser_id, id);
        true
    }

    /// Forgets that a window shows the closed browser `browser_id`. The
    /// window stays registered until CEF destroys it.
    pub fn unlink_browser(&mut self, browser_id: BrowserId) {
        if let Some(id) = self.lookup.remove(&browser_id)
            && let Some(entry) = self.windows.get_mut(&id)
            && entry.browser_id == Some(browser_id)
        {
            entry.browser_id = None;
            debug!(
                "[WindowRegistry] unlinked browser {} from window {}",
                browser_id.as_u32(),
                id.as_u32()
            );
        }
    }

    pub fn browser_for_window(&self, id: WindowId) -> Option<BrowserId> {
        self.windows.get(&id).and_then(|s| s.browser_id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&WindowId, &WindowEntry)> {
        self.windows.iter()
    }
}
