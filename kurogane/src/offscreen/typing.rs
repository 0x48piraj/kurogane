//! Key and IME input to an offscreen browser.
//!
//! A key goes to CEF as each OS's own events make it. Windows and Linux read
//! the virtual key and the native code; macOS reads the characters and the
//! native code. Text of one UTF-16 unit follows the key-down as a character
//! event; longer text is committed whole.

use std::os::raw::c_int;

use tanso::{CompositionUnderline, CompositionUnderlineStyle, KeyEvent, KeyEventType, Range};

use crate::keyboard::{LogicalKey, PhysicalCode};
use crate::keys::flag;

/// Key for [`OffscreenBrowser::key_down`](crate::OffscreenBrowser::key_down)
/// and [`key_up`](crate::OffscreenBrowser::key_up) by its place and its
/// meaning in the layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyInput {
    code: PhysicalCode,
    key: LogicalKey,
    text: Option<String>,
    repeat: bool,
}

impl KeyInput {
    /// Key at `code` meaning `key` in the layout that types nothing.
    pub fn new(code: PhysicalCode, key: LogicalKey) -> Self {
        Self {
            code,
            key,
            text: None,
            repeat: false,
        }
    }

    /// Returns the key typing `text` when pressed. `text` is what the OS
    /// reports with the key. An empty text types nothing.
    pub fn text(self, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            text: (!text.is_empty()).then_some(text),
            ..self
        }
    }

    /// Returns the key as a repeat of one held down.
    pub fn repeat(self, repeat: bool) -> Self {
        Self { repeat, ..self }
    }

    /// Returns CEF's events of pressing the key with the held `modifiers`. A
    /// modifier key holds its own flag in them like Chromium's own key events.
    pub(crate) fn press(&self, modifiers: u32) -> Press {
        let modifiers = modifiers | self.modifier_flag();
        let down = self.event(KeyEventType::RAWKEYDOWN, modifiers);
        let ends_drag = self.key == LogicalKey::Escape;
        let Some(text) = self.text.as_deref() else {
            return Press {
                down,
                character: None,
                commit: None,
                ends_drag,
            };
        };
        match single_unit(text) {
            Some(unit) => Press {
                character: Some(self.character_event(unit, modifiers)),
                down,
                commit: None,
                ends_drag,
            },
            None => Press {
                down,
                character: None,
                commit: Some(text.to_owned()),
                ends_drag,
            },
        }
    }

    /// Returns CEF's event of releasing the key with the held `modifiers`. A
    /// modifier key's own flag is gone from it.
    pub(crate) fn release(&self, modifiers: u32) -> KeyEvent {
        self.event(KeyEventType::KEYUP, modifiers & !self.modifier_flag())
    }

    /// Returns CEF's flag of the modifier the key is or 0 for any other key.
    fn modifier_flag(&self) -> u32 {
        match self.key {
            LogicalKey::Shift => flag::SHIFT_DOWN,
            LogicalKey::Control => flag::CONTROL_DOWN,
            LogicalKey::Alt => flag::ALT_DOWN,
            LogicalKey::Meta => flag::COMMAND_DOWN,
            _ => 0,
        }
    }

    /// Returns whether the key is a modifier, which macOS reports as a flags
    /// change instead of a key event.
    #[cfg(target_os = "macos")]
    fn is_modifier(&self) -> bool {
        self.modifier_flag() != 0
            || matches!(
                self.key,
                LogicalKey::AltGraph | LogicalKey::CapsLock | LogicalKey::Fn | LogicalKey::FnLock
            )
    }

    /// Returns the key's event of `kind`.
    fn event(&self, kind: KeyEventType, modifiers: u32) -> KeyEvent {
        let virtual_key = self.virtual_key();
        let flags = modifiers | self.location() | if self.repeat { flag::IS_REPEAT } else { 0 };
        let text_unit = self.text.as_deref().and_then(single_unit);
        let key_unit = match &self.key {
            LogicalKey::Character(text) => single_unit(text),
            _ => None,
        };
        // macOS builds an NSEvent of the characters. A named key types its
        // function key's character; one of no characters is a modifier. Another
        // key without one takes a placeholder so CEF keeps a key event rather
        // than FlagsChanged
        #[cfg(target_os = "macos")]
        let key_unit = key_unit
            .or_else(|| crate::keyboard::mac_character(virtual_key))
            .or_else(|| (!self.is_modifier()).then_some(REPLACEMENT_CHARACTER));
        let character = text_unit.or(key_unit).unwrap_or(0);
        KeyEvent {
            type_: kind,
            modifiers: flags,
            windows_key_code: virtual_key as c_int,
            native_key_code: self.native_code(),
            is_system_key: system_key(flags).into(),
            character,
            unmodified_character: key_unit.unwrap_or(character),
            ..Default::default()
        }
    }

    /// Returns the character event of the text's one UTF-16 unit `unit`.
    /// Windows takes it in the virtual key's place; text typed with Ctrl and
    /// Alt both held is AltGr's.
    fn character_event(&self, unit: u16, modifiers: u32) -> KeyEvent {
        let mut event = self.event(KeyEventType::CHAR, modifiers);
        event.character = unit;
        if cfg!(target_os = "windows") {
            event.windows_key_code = c_int::from(unit);
        }
        let ctrl_alt = flag::CONTROL_DOWN | flag::ALT_DOWN;
        if event.modifiers & ctrl_alt == ctrl_alt {
            event.modifiers = event.modifiers & !ctrl_alt | flag::ALTGR_DOWN;
            event.is_system_key = 0;
        }
        event
    }

    /// Returns the key's Windows virtual key. A keypad character has its
    /// place's, any other letter or digit its own and a named key its name's.
    /// Another character and a dead key have their place's in the thread's
    /// keyboard layout on Windows and in the US layout elsewhere. CEF reads
    /// the key through that Windows layout.
    fn virtual_key(&self) -> u32 {
        let from_key = match &self.key {
            LogicalKey::Character(_) if self.on_keypad() => None,
            LogicalKey::Character(text) => match text.as_bytes() {
                &[c] if c.is_ascii_alphanumeric() => Some(u32::from(c.to_ascii_uppercase())),
                _ => self.layout_virtual_key(),
            },
            LogicalKey::Dead => self.layout_virtual_key(),
            named => named.virtual_key(),
        };
        from_key.or_else(|| self.code.us_virtual_key()).unwrap_or(0)
    }

    /// Returns the virtual key of the key's place in the thread's keyboard
    /// layout or `None` for a place the layout lacks.
    #[cfg(windows)]
    fn layout_virtual_key(&self) -> Option<u32> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            GetKeyboardLayout, MAPVK_VSC_TO_VK_EX, MapVirtualKeyExW,
        };

        let scan = self.code.windows_scan_code()?;
        // SAFETY: both calls take plain values
        let key =
            unsafe { MapVirtualKeyExW(u32::from(scan), MAPVK_VSC_TO_VK_EX, GetKeyboardLayout(0)) };
        (key != 0).then_some(key)
    }

    /// Returns `None`; the US layout's place stands for every layout here.
    #[cfg(not(windows))]
    fn layout_virtual_key(&self) -> Option<u32> {
        None
    }

    /// Returns whether the key sits on the keypad.
    fn on_keypad(&self) -> bool {
        self.code.as_str().starts_with("Numpad")
    }

    /// Returns CEF's flags of where the key sits (a side for a modifier and
    /// the keypad for a keypad key).
    fn location(&self) -> u32 {
        match self.code {
            PhysicalCode::ShiftLeft
            | PhysicalCode::ControlLeft
            | PhysicalCode::AltLeft
            | PhysicalCode::MetaLeft => flag::IS_LEFT,
            PhysicalCode::ShiftRight
            | PhysicalCode::ControlRight
            | PhysicalCode::AltRight
            | PhysicalCode::MetaRight => flag::IS_RIGHT,
            _ if self.on_keypad() => flag::IS_KEY_PAD,
            _ => 0,
        }
    }

    /// Returns the OS's native code of the key's place.
    fn native_code(&self) -> c_int {
        #[cfg(target_os = "windows")]
        let code = self.code.windows_scan_code().unwrap_or(0);
        #[cfg(target_os = "linux")]
        let code = self.code.xkb_keycode().unwrap_or(0);
        // A Mac key without a code takes none of the Mac's since 0 is A's
        #[cfg(target_os = "macos")]
        let code = self.code.mac_keycode().unwrap_or(u16::MAX);
        c_int::from(code)
    }
}

/// CEF's events of a key press.
#[derive(Clone, Debug)]
pub(crate) struct Press {
    pub(crate) down: KeyEvent,
    /// Character event of text of one UTF-16 unit.
    pub(crate) character: Option<KeyEvent>,
    /// Longer text committed whole.
    pub(crate) commit: Option<String>,
    /// Whether the key ends a drag under way in place of reaching the page.
    /// Escape ends an OS's drag loop the same way.
    pub(crate) ends_drag: bool,
}

/// Returns whether a key with `flags` is a system key (Cmd on macOS and Alt
/// without Ctrl elsewhere).
fn system_key(flags: u32) -> bool {
    if cfg!(target_os = "macos") {
        flags & flag::COMMAND_DOWN != 0
    } else {
        flags & flag::ALT_DOWN != 0 && flags & flag::CONTROL_DOWN == 0
    }
}

/// Returns the one UTF-16 unit `text` is made of or `None` for more or none.
fn single_unit(text: &str) -> Option<u16> {
    let mut units = text.encode_utf16();
    match (units.next(), units.next()) {
        (Some(unit), None) => Some(unit),
        _ => None,
    }
}

/// CEF's range for no range.
pub(crate) const NO_RANGE: Range = Range {
    from: u32::MAX,
    to: u32::MAX,
};

/// Character a macOS key without one carries so CEF keeps its key event.
#[cfg(target_os = "macos")]
const REPLACEMENT_CHARACTER: u16 = 0xfffd;

/// Returns the UTF-16 offset of the character boundary at or before byte
/// offset `byte` into `text`.
fn utf16_offset(text: &str, byte: usize) -> u32 {
    let byte = text.floor_char_boundary(byte);
    u32::try_from(text[..byte].encode_utf16().count()).unwrap_or(u32::MAX)
}

/// Returns CEF's selection of a composition of `text` with the cursor at byte
/// offsets `cursor` or at its end for `None`.
pub(crate) fn preedit_selection(text: &str, cursor: Option<(usize, usize)>) -> Range {
    let (start, end) = cursor.unwrap_or((text.len(), text.len()));
    let (start, end) = if start <= end {
        (start, end)
    } else {
        (end, start)
    };
    Range {
        from: utf16_offset(text, start),
        to: utf16_offset(text, end),
    }
}

/// Returns the thin, black and solid underline across a composition of
/// `text`. An IME without styles of its own shows the same.
pub(crate) fn preedit_underline(text: &str) -> CompositionUnderline {
    CompositionUnderline {
        range: Range {
            from: 0,
            to: utf16_offset(text, text.len()),
        },
        color: 0xFF00_0000,
        background_color: 0,
        thick: 0,
        style: CompositionUnderlineStyle::SOLID,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(code: PhysicalCode, key: &str) -> KeyInput {
        KeyInput::new(code, LogicalKey::from_w3c(key))
    }

    #[test]
    fn letters_digits_and_named_keys_have_their_virtual_keys() {
        assert_eq!(input(PhysicalCode::KeyA, "a").virtual_key(), 0x41);
        assert_eq!(input(PhysicalCode::KeyQ, "A").virtual_key(), 0x41);
        assert_eq!(input(PhysicalCode::Digit1, "1").virtual_key(), 0x31);
        assert_eq!(input(PhysicalCode::Enter, "Enter").virtual_key(), 0x0d);
        assert_eq!(
            input(PhysicalCode::ArrowLeft, "ArrowLeft").virtual_key(),
            0x25
        );
        // Any other character takes its place's US virtual key on systems
        // without Windows' thread layout
        #[cfg(not(windows))]
        assert_eq!(input(PhysicalCode::Digit2, "é").virtual_key(), 0x32);
        #[cfg(not(windows))]
        assert_eq!(input(PhysicalCode::Equal, "=").virtual_key(), 0xbb);
        // The keypad's digits and named keys
        assert_eq!(input(PhysicalCode::Numpad1, "1").virtual_key(), 0x61);
        assert_eq!(input(PhysicalCode::Numpad1, "End").virtual_key(), 0x23);
        assert_eq!(
            input(PhysicalCode::NumpadEnter, "Enter").virtual_key(),
            0x0d
        );
    }

    #[test]
    fn escape_ends_a_drag_and_other_keys_reach_the_page() {
        assert!(input(PhysicalCode::Escape, "Escape").press(0).ends_drag);
        assert!(!input(PhysicalCode::KeyA, "a").text("a").press(0).ends_drag);
    }

    #[test]
    fn text_of_one_unit_is_a_character_event_and_longer_text_a_commit() {
        let a = input(PhysicalCode::KeyA, "a").text("a").press(0);
        assert_eq!(a.down.type_, KeyEventType::RAWKEYDOWN);
        assert_eq!(
            a.character.map(|event| event.character),
            Some(u16::from(b'a'))
        );
        assert_eq!(a.commit, None);

        let emoji = input(PhysicalCode::KeyA, "😀").text("😀").press(0);
        assert!(emoji.character.is_none());
        assert_eq!(emoji.commit.as_deref(), Some("😀"));

        let arrow = input(PhysicalCode::ArrowLeft, "ArrowLeft")
            .text("")
            .press(0);
        assert!(arrow.character.is_none() && arrow.commit.is_none());
    }

    #[test]
    fn flags_tell_side_keypad_repeat_and_altgr() {
        let shift = input(PhysicalCode::ShiftRight, "Shift").press(flag::SHIFT_DOWN);
        assert_eq!(shift.down.modifiers, flag::SHIFT_DOWN | flag::IS_RIGHT);
        let pad = input(PhysicalCode::Numpad1, "1").repeat(true).release(0);
        assert_eq!(pad.modifiers, flag::IS_KEY_PAD | flag::IS_REPEAT);
        let altgr = input(PhysicalCode::KeyE, "€")
            .text("€")
            .press(flag::CONTROL_DOWN | flag::ALT_DOWN);
        assert_eq!(
            altgr.character.map(|event| event.modifiers),
            Some(flag::ALTGR_DOWN)
        );
    }

    #[test]
    fn a_modifier_key_holds_its_own_flag_while_down() {
        let modifiers = [
            (PhysicalCode::ShiftLeft, "Shift", flag::SHIFT_DOWN),
            (PhysicalCode::ControlLeft, "Control", flag::CONTROL_DOWN),
            (PhysicalCode::AltLeft, "Alt", flag::ALT_DOWN),
            (PhysicalCode::MetaLeft, "Meta", flag::COMMAND_DOWN),
        ];
        for (code, name, own) in modifiers {
            let key = input(code, name);
            // A host may learn of the modifier after its key
            assert_eq!(key.press(0).down.modifiers, own | flag::IS_LEFT, "{name}");
            assert_eq!(key.release(own).modifiers, flag::IS_LEFT, "{name}");
            // Other modifiers and locks stay as the host holds them
            let held = flag::CAPS_LOCK_ON | (flag::SHIFT_DOWN & !own);
            assert_eq!(
                key.release(own | held).modifiers,
                held | flag::IS_LEFT,
                "{name}"
            );
        }
        // Any other key carries the host's modifiers alone
        let a = input(PhysicalCode::KeyA, "a");
        assert_eq!(a.press(0).down.modifiers, 0);
        assert_eq!(a.release(flag::SHIFT_DOWN).modifiers, flag::SHIFT_DOWN);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_key_without_a_character_keeps_a_placeholder() {
        let emoji = input(PhysicalCode::Unidentified, "\u{1f600}")
            .text("\u{1f600}")
            .press(0);
        assert_eq!(emoji.down.character, 0xfffd);
        assert_eq!(emoji.down.unmodified_character, 0xfffd);
        let menu = input(PhysicalCode::ContextMenu, "ContextMenu").press(0);
        assert_eq!(menu.down.character, 0xfffd);
        let shift = input(PhysicalCode::ShiftLeft, "Shift").press(0);
        assert_eq!(shift.down.character, 0);
        assert_eq!(shift.down.unmodified_character, 0);
    }

    #[test]
    fn preedit_ranges_count_utf16_units() {
        // "aé😀" is 1 + 2 + 4 bytes and 1 + 1 + 2 units
        let text = "aé😀";
        let range = |from, to| Range { from, to };
        assert_eq!(preedit_selection(text, None), range(4, 4));
        assert_eq!(preedit_selection(text, Some((1, 3))), range(1, 2));
        // Inside a character counts from its start
        assert_eq!(preedit_selection(text, Some((2, 5))), range(1, 2));
        // A reversed selection is normalized
        assert_eq!(preedit_selection(text, Some((5, 1))), range(1, 2));
        assert_eq!(preedit_underline(text).range, range(0, 4));
    }
}
