//! An offscreen browser in a winit window.
//!
//! A [`Pane`] is a browser's place in a window. It takes the window's pointer
//! inside that place and the keys while the host gives it the focus. It shows
//! the page's cursor and drives the window's IME for the page's focused field.
//! The panes of one window share its keys, its IME and its cursor; one pane
//! holds each.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use kurogane::{
    CursorImage, InputPurpose, Modifiers, MouseCursor, OffscreenBrowser, OffscreenEvent, PixelRect,
    PointerButton,
};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, KeyEvent, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, CustomCursor, Window, WindowId};

use crate::locks::Locks;
use crate::{
    cursor_icon, custom_cursor, ime_purpose, key_input, modifiers, pointer_button, wheel_delta,
};

/// Number of the next pane made on any thread.
static NEXT_PANE: AtomicU64 = AtomicU64::new(0);

/// State the panes of one window share. One pane holds the window's keys, one
/// drives its IME and one shows its cursor.
#[derive(Debug, Default)]
struct WindowPanes {
    /// Panes in the window.
    count: usize,
    keys: Option<u64>,
    ime: Option<u64>,
    cursor: Option<u64>,
}

thread_local! {
    /// Panes' share of each window on this thread keyed by window.
    static WINDOWS: RefCell<HashMap<WindowId, WindowPanes>> = RefCell::new(HashMap::new());
}

/// Returns `f` of the share of the panes of `window`.
fn with_window<R>(window: WindowId, f: impl FnOnce(&mut WindowPanes) -> R) -> R {
    WINDOWS.with_borrow_mut(|windows| f(windows.entry(window).or_default()))
}

/// Takes `owner` from `slot` when it holds it. Returns whether it did.
fn give_up(slot: &mut Option<u64>, owner: u64) -> bool {
    let held = *slot == Some(owner);
    if held {
        *slot = None;
    }
    held
}

/// An offscreen browser in a place of a winit window.
///
/// The host passes each of the window's events to
/// [`window_event`](Self::window_event) and calls [`answer`](Self::answer)
/// once a loop turn. A window's first pane starts with its keys;
/// [`set_focused`](Self::set_focused) moves them. The pane with the keys
/// drives the window's IME and the pane under the pointer shows its cursor.
/// The pane takes the pointer inside its place; the mouse's back and forward
/// buttons stay the host's. Dropping a pane gives up its key, IME and cursor
/// ownership and resets the window's IME or cursor it held.
pub struct Pane {
    browser: OffscreenBrowser,
    /// Place in the window's pixels.
    rect: PixelRect,
    /// Pointer's last place in the window's pixels.
    pointer: Option<PhysicalPosition<f64>>,
    /// Whether the pointer is over the pane or held by it.
    hovered: bool,
    /// Buttons pressed in the pane and not yet released.
    held: Vec<PointerButton>,
    /// Number among the panes made.
    id: u64,
    /// Window the pane sits in.
    window: Arc<Window>,
    /// Whether the pane held its window's keys when it last looked.
    keys: bool,
    window_focused: bool,
    /// Modifier keys winit reports held.
    modifier_keys: ModifiersState,
    /// Whether AltGr is held. winit leaves it out of its modifiers.
    alt_graph: bool,
    locks: Locks,
    /// Whether the host shows the pane.
    visible: bool,
    occluded: bool,
    /// Page's cursor.
    cursor: MouseCursor,
    /// winit's cursor of the page's last custom image at a window scale.
    custom: Option<(CursorImage, f64, CustomCursor)>,
    /// Input purpose of the page's focused field.
    purpose: InputPurpose,
    /// Page's IME area in the pane's pixels.
    ime_area: Option<PixelRect>,
    /// Composition as winit reports it.
    composition: Composition,
}

impl Pane {
    /// Pane of `browser` at `rect` in `window`'s pixels. A window's first pane
    /// starts with the keys.
    pub fn new(window: Arc<Window>, browser: OffscreenBrowser, rect: PixelRect) -> Self {
        let id = NEXT_PANE.fetch_add(1, Ordering::Relaxed);
        let keys = with_window(window.id(), |panes| {
            panes.count += 1;
            let first = panes.count == 1 && panes.keys.is_none();
            if first {
                panes.keys = Some(id);
            }
            first
        });
        let window_focused = window.has_focus();
        let scale = window.scale_factor();
        let pane = Self {
            browser,
            rect,
            pointer: None,
            hovered: false,
            held: Vec::new(),
            id,
            window,
            keys,
            window_focused,
            modifier_keys: ModifiersState::empty(),
            alt_graph: false,
            locks: Locks::default(),
            visible: true,
            occluded: false,
            cursor: MouseCursor::Default,
            custom: None,
            purpose: InputPurpose::None,
            ime_area: None,
            composition: Composition::default(),
        };
        pane.browser.set_scale(scale);
        pane.browser.set_size(rect.width, rect.height);
        pane.place();
        pane.browser.set_focused(pane.keys && pane.window_focused);
        pane
    }

    /// Browser of the pane.
    pub fn browser(&self) -> &OffscreenBrowser {
        &self.browser
    }

    /// Place in the window's pixels.
    pub fn rect(&self) -> PixelRect {
        self.rect
    }

    /// Moves the pane to `rect` in its window's pixels.
    pub fn set_rect(&mut self, rect: PixelRect) {
        if (rect.width, rect.height) != (self.rect.width, self.rect.height) {
            self.browser.set_size(rect.width, rect.height);
        }
        self.rect = rect;
        self.place();
    }

    /// Gives the pane its window's keys or takes them away. The window's
    /// panes hold its keys one at a time; the pane that had them lets them go
    /// at its next event or answer.
    pub fn set_focused(&mut self, focused: bool) {
        let id = self.id;
        with_window(self.window.id(), |panes| {
            if focused {
                panes.keys = Some(id);
            } else {
                give_up(&mut panes.keys, id);
            }
        });
        self.follow_keys();
    }

    /// Brings the pane up to whether it holds its window's keys. Another pane
    /// may have taken them. A pane that lost them ends its composition and
    /// turns off an IME it turned on; one that got them drives the IME.
    fn follow_keys(&mut self) {
        let id = self.id;
        let keys = with_window(self.window.id(), |panes| panes.keys == Some(id));
        if keys == self.keys {
            return;
        }
        self.keys = keys;
        if keys {
            self.drive_ime();
        } else {
            self.end_clearing();
            if with_window(self.window.id(), |panes| give_up(&mut panes.ime, id)) {
                self.window.set_ime_allowed(false);
            }
        }
        self.browser.set_focused(self.keys && self.window_focused);
    }

    /// Shows or hides the pane. A covered window hides it too.
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        self.browser.set_visible(self.visible && !self.occluded);
    }

    /// Takes `event` of the pane's window. Returns whether it was the pane's (the
    /// pointer over it or the keys while it has them).
    pub fn window_event(&mut self, event: &WindowEvent) -> bool {
        self.follow_keys();
        if let WindowEvent::KeyboardInput { event: key, .. } = event {
            self.read_key(key);
        }
        match event {
            WindowEvent::CursorMoved { position, .. } => self.pointer_moved(*position),
            // A held button keeps the pointer's last place for its release
            WindowEvent::CursorLeft { .. } => {
                if self.held.is_empty() {
                    self.leave();
                }
                false
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let (Some(button), Some(position)) = (pointer_button(*button), self.pointer) else {
                    return false;
                };
                self.button(*state, button, position)
            }
            WindowEvent::MouseWheel { delta, .. } if self.hovered => {
                let delta = wheel_delta(*delta);
                // A turn the OS gives as no number scrolls nothing
                if delta.is_finite() {
                    self.browser.wheel(delta);
                }
                true
            }
            WindowEvent::ModifiersChanged(held) => {
                self.modifier_keys = held.state();
                self.tell_modifiers();
                false
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } if self.keys => {
                self.end_clearing();
                let key = key_input(event);
                match event.state {
                    // A synthetic press is winit's replay of a key held as
                    // the window gains focus
                    ElementState::Pressed if !is_synthetic => self.browser.key_down(&key),
                    ElementState::Pressed => {}
                    ElementState::Released => self.browser.key_up(&key),
                }
                true
            }
            WindowEvent::Ime(ime) if self.keys => {
                self.ime(ime);
                true
            }
            WindowEvent::Focused(focused) => {
                self.window_focused = *focused;
                if !focused {
                    // A key let go elsewhere sends no release here
                    self.alt_graph = false;
                    self.tell_modifiers();
                    self.end_clearing();
                    if !self.held.is_empty() {
                        self.held.clear();
                        self.browser.pointer_cancel();
                    }
                }
                self.browser.set_focused(self.keys && self.window_focused);
                false
            }
            WindowEvent::Occluded(occluded) => {
                self.occluded = *occluded;
                self.browser.set_visible(self.visible && !self.occluded);
                false
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.browser.set_scale(*scale_factor);
                false
            }
            WindowEvent::Moved(_) => {
                self.place();
                false
            }
            _ => false,
        }
    }

    /// Answers the browser's events (its cursor and its focused field's IME)
    /// on the pane's window. Returns the others oldest first for the host. Call
    /// it once a loop turn after the pump.
    pub fn answer(&mut self, event_loop: &ActiveEventLoop) -> Vec<OffscreenEvent> {
        self.follow_keys();
        self.end_clearing();
        let mut others = Vec::new();
        for event in self.browser.events() {
            match event {
                OffscreenEvent::Cursor(cursor) => self.set_cursor(event_loop, cursor),
                OffscreenEvent::InputPurpose(purpose) => {
                    self.purpose = purpose;
                    if self.keys {
                        self.drive_ime();
                    }
                }
                OffscreenEvent::ImeArea(area) => {
                    self.ime_area = Some(area);
                    let id = self.id;
                    if self.keys && with_window(self.window.id(), |panes| panes.ime == Some(id)) {
                        self.place_ime(area);
                    }
                }
                event => others.push(event),
            }
        }
        others
    }

    /// Moves the pointer to window pixel `position`. Returns whether the pane
    /// takes it.
    fn pointer_moved(&mut self, position: PhysicalPosition<f64>) -> bool {
        self.pointer = Some(position);
        if !self.contains(position) && self.held.is_empty() {
            self.leave();
            return false;
        }
        let (x, y) = self.local(position);
        self.browser.pointer_move(x, y);
        if !self.hovered {
            self.hovered = true;
            self.show_cursor();
        }
        true
    }

    /// Presses or releases `button` at window pixel `position`. Returns
    /// whether the pane takes it.
    fn button(
        &mut self,
        state: ElementState,
        button: PointerButton,
        position: PhysicalPosition<f64>,
    ) -> bool {
        let (x, y) = self.local(position);
        match state {
            ElementState::Pressed if self.hovered && self.contains(position) => {
                self.held.push(button);
                self.browser.pointer_down(x, y, button);
                true
            }
            ElementState::Released if self.held.contains(&button) => {
                self.held.retain(|held| *held != button);
                self.browser.pointer_up(x, y, button);
                if self.held.is_empty() && !self.contains(position) {
                    self.leave();
                }
                true
            }
            _ => false,
        }
    }

    /// Reads AltGr and the locks from `key` for the browser. winit leaves
    /// both out of its modifiers.
    fn read_key(&mut self, key: &KeyEvent) {
        if key.logical_key == Key::Named(NamedKey::AltGraph) {
            self.alt_graph = key.state == ElementState::Pressed;
        }
        self.locks.take(key, self.modifier_keys.shift_key());
        self.tell_modifiers();
    }

    /// Tells the browser the modifier keys held (AltGr among them) and the
    /// locks on.
    fn tell_modifiers(&self) {
        let alt_graph = if self.alt_graph {
            Modifiers::ALT_GRAPH
        } else {
            Modifiers::NONE
        };
        self.browser
            .set_modifiers(modifiers(self.modifier_keys) | alt_graph | self.locks.modifiers());
    }

    /// Hands winit's `ime` to the browser.
    fn ime(&mut self, ime: &Ime) {
        if let Some(call) = self.composition.take(ime) {
            self.call_ime(call);
        }
    }

    /// Cancels a composition winit cleared with no commit after it.
    fn end_clearing(&mut self) {
        if let Some(call) = self.composition.end() {
            self.call_ime(call);
        }
    }

    /// Makes the browser's IME `call`.
    fn call_ime(&self, call: ImeCall<'_>) {
        match call {
            ImeCall::Preedit(text, cursor) => self.browser.ime_preedit(text, cursor),
            ImeCall::Commit(text) => self.browser.ime_commit(text),
            ImeCall::Cancel => self.browser.ime_cancel(),
        }
    }

    /// Ends the pointer's stay over the pane. The window's cursor goes back
    /// to its default unless another pane took it meanwhile.
    fn leave(&mut self) {
        if self.hovered {
            self.hovered = false;
            self.browser.pointer_leave();
            let id = self.id;
            if with_window(self.window.id(), |panes| give_up(&mut panes.cursor, id)) {
                self.window.set_cursor_visible(true);
                self.window.set_cursor(CursorIcon::Default);
            }
        }
    }

    /// Takes the page's `cursor` to show while the pointer is over the pane.
    fn set_cursor(&mut self, event_loop: &ActiveEventLoop, cursor: MouseCursor) {
        if let MouseCursor::Custom(image) = &cursor {
            let scale = self.window.scale_factor();
            let kept = self
                .custom
                .as_ref()
                .is_some_and(|(kept, at, _)| kept == image && *at == scale);
            if !kept {
                self.custom = custom_cursor(image, scale).map(|source| {
                    (
                        image.clone(),
                        scale,
                        event_loop.create_custom_cursor(source),
                    )
                });
            }
        }
        self.cursor = cursor;
        if self.hovered {
            self.show_cursor();
        }
    }

    /// Shows the page's cursor on the pane's window.
    fn show_cursor(&self) {
        let id = self.id;
        let window = &self.window;
        with_window(window.id(), |panes| panes.cursor = Some(id));
        match &self.cursor {
            MouseCursor::Hidden => window.set_cursor_visible(false),
            MouseCursor::Custom(_) => {
                window.set_cursor_visible(true);
                match &self.custom {
                    Some((_, _, custom)) => window.set_cursor(custom.clone()),
                    None => window.set_cursor(CursorIcon::Default),
                }
            }
            cursor => {
                window.set_cursor_visible(true);
                window.set_cursor(cursor_icon(cursor).unwrap_or(CursorIcon::Default));
            }
        }
    }

    /// Turns the window's IME on for the page's focused field with its
    /// purpose. It turns the IME off without a field or for a password field
    /// it cannot mark as one. The window has one IME; the pane with the keys
    /// turns it off whichever pane turned it on.
    fn drive_ime(&self) {
        let id = self.id;
        let window = &self.window;
        match ime_purpose(window, self.purpose) {
            Some(purpose) => {
                window.set_ime_allowed(true);
                window.set_ime_purpose(purpose);
                with_window(window.id(), |panes| panes.ime = Some(id));
                if let Some(area) = self.ime_area {
                    self.place_ime(area);
                }
            }
            None => {
                if with_window(window.id(), |panes| panes.ime.take().is_some()) {
                    window.set_ime_allowed(false);
                }
            }
        }
    }

    /// Places the window's IME candidates at the page's `area`.
    fn place_ime(&self, area: PixelRect) {
        self.window.set_ime_cursor_area(
            PhysicalPosition::new(
                self.rect.x.saturating_add(area.x),
                self.rect.y.saturating_add(area.y),
            ),
            PhysicalSize::new(area.width.max(1), area.height.max(1)),
        );
    }

    /// Tells the browser where its surface sits on the screen.
    fn place(&self) {
        // Wayland tells no window its place on the screen
        if let Ok(origin) = self.window.inner_position() {
            let offset = |pixels: u32| i32::try_from(pixels).unwrap_or(i32::MAX);
            self.browser.set_screen_origin(
                origin.x.saturating_add(offset(self.rect.x)),
                origin.y.saturating_add(offset(self.rect.y)),
            );
        }
    }

    /// Returns whether window pixel `position` lies in the pane.
    fn contains(&self, position: PhysicalPosition<f64>) -> bool {
        contains(self.rect, position)
    }

    /// Returns window pixel `position` in the pane's pixels.
    fn local(&self, position: PhysicalPosition<f64>) -> (f64, f64) {
        (
            position.x - f64::from(self.rect.x),
            position.y - f64::from(self.rect.y),
        )
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        let (window, id) = (self.window.id(), self.id);
        let (ime, cursor) = WINDOWS
            .try_with(|windows| {
                let mut windows = windows.borrow_mut();
                let Some(panes) = windows.get_mut(&window) else {
                    return (false, false);
                };
                panes.count = panes.count.saturating_sub(1);
                give_up(&mut panes.keys, id);
                let ime = give_up(&mut panes.ime, id);
                let cursor = give_up(&mut panes.cursor, id);
                if panes.count == 0 {
                    windows.remove(&window);
                }
                (ime, cursor)
            })
            .unwrap_or((false, false));
        if ime {
            self.window.set_ime_allowed(false);
        }
        if cursor {
            self.window.set_cursor_visible(true);
            self.window.set_cursor(CursorIcon::Default);
        }
    }
}

/// A browser's IME call for winit's IME events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImeCall<'a> {
    Preedit(&'a str, Option<(usize, usize)>),
    Commit(&'a str),
    Cancel,
}

/// A composition as winit reports it. winit clears the composition before
/// each commit; a clear no commit follows ends the composition.
#[derive(Debug, Default)]
struct Composition {
    /// Whether winit cleared the composition and no commit has followed.
    clearing: bool,
}

impl Composition {
    /// Returns the browser's call for winit's `ime` or None while a clear waits
    /// for its commit.
    fn take<'a>(&mut self, ime: &'a Ime) -> Option<ImeCall<'a>> {
        let call = match ime {
            Ime::Preedit(text, _) if text.is_empty() => {
                self.clearing = true;
                return None;
            }
            Ime::Preedit(text, cursor) => ImeCall::Preedit(text, *cursor),
            Ime::Commit(text) => ImeCall::Commit(text),
            Ime::Disabled => ImeCall::Cancel,
            Ime::Enabled => return None,
        };
        self.clearing = false;
        Some(call)
    }

    /// Returns the cancel of a clear no commit followed.
    fn end(&mut self) -> Option<ImeCall<'static>> {
        std::mem::take(&mut self.clearing).then_some(ImeCall::Cancel)
    }
}

/// Returns whether window pixel `position` lies in `rect`.
fn contains(rect: PixelRect, position: PhysicalPosition<f64>) -> bool {
    let left = f64::from(rect.x);
    let top = f64::from(rect.y);
    (left..left + f64::from(rect.width)).contains(&position.x)
        && (top..top + f64::from(rect.height)).contains(&position.y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clear_before_a_commit_sends_the_commit_alone() {
        let mut composition = Composition::default();
        let clear = Ime::Preedit(String::new(), None);
        let commit = Ime::Commit("é".to_owned());
        assert_eq!(composition.take(&clear), None);
        assert_eq!(composition.take(&commit), Some(ImeCall::Commit("é")));
        assert_eq!(composition.end(), None);
    }

    #[test]
    fn a_clear_with_no_commit_cancels_at_the_turn_end() {
        let mut composition = Composition::default();
        let preedit = Ime::Preedit("か".to_owned(), Some((0, 3)));
        assert_eq!(
            composition.take(&preedit),
            Some(ImeCall::Preedit("か", Some((0, 3))))
        );
        assert_eq!(composition.take(&Ime::Preedit(String::new(), None)), None);
        assert_eq!(composition.end(), Some(ImeCall::Cancel));
        assert_eq!(composition.end(), None);
    }

    #[test]
    fn disabling_the_ime_cancels() {
        let mut composition = Composition::default();
        assert_eq!(composition.take(&Ime::Disabled), Some(ImeCall::Cancel));
        assert_eq!(composition.take(&Ime::Enabled), None);
    }

    #[test]
    fn a_rect_holds_its_left_and_top_edges() {
        let rect = PixelRect {
            x: 10,
            y: 20,
            width: 100,
            height: 50,
        };
        assert!(contains(rect, PhysicalPosition::new(10.0, 20.0)));
        assert!(contains(rect, PhysicalPosition::new(109.5, 69.5)));
        assert!(!contains(rect, PhysicalPosition::new(110.0, 40.0)));
        assert!(!contains(rect, PhysicalPosition::new(50.0, 19.9)));
    }
}
