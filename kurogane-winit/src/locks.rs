//! Keyboard locks winit leaves out of its modifiers.
//!
//! Windows and macOS say whether Caps Lock and Num Lock are on. A pane asks
//! them as cefclient does. Linux leaves the state to the toolkit; a pane reads
//! it from the keys. A letter's case against Shift tells Caps Lock, a keypad
//! digit's meaning tells Num Lock and each lock's own key turns it over.

use kurogane::Modifiers;
use winit::event::KeyEvent;
#[cfg(not(any(windows, target_os = "macos")))]
use winit::{
    event::ElementState,
    keyboard::{Key, KeyCode, NamedKey, PhysicalKey},
};

/// Locks as a pane reads them.
#[derive(Debug, Default)]
pub(crate) struct Locks {
    /// Whether Caps Lock is on as the keys last told.
    #[cfg(not(any(windows, target_os = "macos")))]
    caps: bool,
    /// Whether Num Lock is on as the keys last told.
    #[cfg(not(any(windows, target_os = "macos")))]
    num: bool,
}

impl Locks {
    /// Reads the locks from the press or release `key`; `shift` tells whether
    /// Shift is held. The OS tells them where it can.
    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) fn take(&mut self, _key: &KeyEvent, _shift: bool) {}

    /// Reads the locks from the press or release `key`; `shift` tells whether
    /// Shift is held.
    #[cfg(not(any(windows, target_os = "macos")))]
    pub(crate) fn take(&mut self, key: &KeyEvent, shift: bool) {
        if key.state != ElementState::Pressed {
            return;
        }
        match &key.logical_key {
            Key::Named(NamedKey::CapsLock) if !key.repeat => self.caps = !self.caps,
            Key::Named(NamedKey::NumLock) if !key.repeat => self.num = !self.num,
            _ => {}
        }
        if let Some(letter) = key.text.as_deref().and_then(cased_letter) {
            self.caps = letter.is_uppercase() != shift;
        }
        if is_keypad_digit(key.physical_key) {
            self.num = matches!(key.logical_key, Key::Character(_));
        }
    }

    /// Returns the locks on as Kurogane's modifiers.
    pub(crate) fn modifiers(&self) -> Modifiers {
        let (caps, num) = self.read();
        let on = |lock: bool, modifier: Modifiers| if lock { modifier } else { Modifiers::NONE };
        on(caps, Modifiers::CAPS_LOCK) | on(num, Modifiers::NUM_LOCK)
    }

    /// Returns Caps Lock and Num Lock as the thread's input state has them.
    #[cfg(windows)]
    fn read(&self) -> (bool, bool) {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CAPITAL, VK_NUMLOCK};
        // SAFETY: GetKeyState takes a plain value; its low bit is the toggle
        let on = |key: u16| unsafe { GetKeyState(i32::from(key)) } & 1 != 0;
        (on(VK_CAPITAL), on(VK_NUMLOCK))
    }

    /// Returns Caps Lock as the session's input state has it. A Mac keyboard
    /// has no Num Lock.
    #[cfg(target_os = "macos")]
    fn read(&self) -> (bool, bool) {
        /// `kCGEventSourceStateCombinedSessionState`.
        const COMBINED_SESSION_STATE: i32 = 0;
        /// `kCGEventFlagMaskAlphaShift`.
        const ALPHA_SHIFT: u64 = 0x0001_0000;
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventSourceFlagsState(state: i32) -> u64;
        }
        // SAFETY: the call takes a plain value and reads the session's state
        let flags = unsafe { CGEventSourceFlagsState(COMBINED_SESSION_STATE) };
        (flags & ALPHA_SHIFT != 0, false)
    }

    /// Caps Lock and Num Lock as the keys last told.
    #[cfg(not(any(windows, target_os = "macos")))]
    fn read(&self) -> (bool, bool) {
        (self.caps, self.num)
    }
}

/// Returns the one letter of `text` with an upper and a lower case or None for
/// other text.
#[cfg(not(any(windows, target_os = "macos")))]
fn cased_letter(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let letter = chars.next()?;
    (chars.next().is_none() && (letter.is_lowercase() || letter.is_uppercase())).then_some(letter)
}

/// Returns whether `key` is a keypad digit or the keypad's decimal point. These
/// type with Num Lock on and move without it.
#[cfg(not(any(windows, target_os = "macos")))]
fn is_keypad_digit(key: PhysicalKey) -> bool {
    matches!(
        key,
        PhysicalKey::Code(
            KeyCode::Numpad0
                | KeyCode::Numpad1
                | KeyCode::Numpad2
                | KeyCode::Numpad3
                | KeyCode::Numpad4
                | KeyCode::Numpad5
                | KeyCode::Numpad6
                | KeyCode::Numpad7
                | KeyCode::Numpad8
                | KeyCode::Numpad9
                | KeyCode::NumpadDecimal
        )
    )
}

#[cfg(all(test, not(any(windows, target_os = "macos"))))]
mod tests {
    use super::*;

    #[test]
    fn a_letter_s_case_against_shift_tells_caps_lock() {
        assert_eq!(cased_letter("a"), Some('a'));
        assert_eq!(cased_letter("Ä"), Some('Ä'));
        assert_eq!(cased_letter("1"), None);
        assert_eq!(cased_letter("ab"), None);
    }

    #[test]
    fn keypad_digits_tell_num_lock() {
        assert!(is_keypad_digit(PhysicalKey::Code(KeyCode::Numpad7)));
        assert!(!is_keypad_digit(PhysicalKey::Code(KeyCode::Digit7)));
    }
}
