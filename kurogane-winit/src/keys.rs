//! winit's keys as Kurogane's.
//!
//! winit names a key's place and meaning by their W3C values but for the
//! Windows and Command keys and the space bar. A key winit leaves unnamed takes
//! its place from the OS's own code.

mod names;

use kurogane::{KeyInput, LogicalKey, Modifiers, PhysicalCode};
use winit::event::KeyEvent;
use winit::keyboard::{Key, ModifiersState, NativeKeyCode, PhysicalKey};

/// Returns the key winit reports as `event` with its text when it types into a
/// page.
pub fn key_input(event: &KeyEvent) -> KeyInput {
    let key = KeyInput::new(
        physical_code(event.physical_key),
        logical_key(&event.logical_key),
    )
    .repeat(event.repeat);
    match event.text.as_deref().filter(|text| types_text(text)) {
        Some(text) => key.text(text),
        None => key,
    }
}

/// Returns the place on the keyboard of winit's `key`.
pub fn physical_code(key: PhysicalKey) -> PhysicalCode {
    match key {
        PhysicalKey::Code(code) => names::code(code),
        PhysicalKey::Unidentified(native) => native_code(native),
    }
}

/// Returns what winit's `key` means in the layout.
pub fn logical_key(key: &Key) -> LogicalKey {
    match key {
        Key::Named(named) => names::named(*named),
        Key::Character(text) => LogicalKey::Character(text.to_string()),
        Key::Dead(_) => LogicalKey::Dead,
        Key::Unidentified(_) => LogicalKey::Unidentified,
    }
}

/// Returns the modifier keys held in winit's `state`. winit reports neither
/// AltGr nor the locks; a [`Pane`](crate::Pane) adds those itself.
pub fn modifiers(state: ModifiersState) -> Modifiers {
    [
        (ModifiersState::SHIFT, Modifiers::SHIFT),
        (ModifiersState::CONTROL, Modifiers::CONTROL),
        (ModifiersState::ALT, Modifiers::ALT),
        (ModifiersState::SUPER, Modifiers::META),
    ]
    .into_iter()
    .filter(|(winit, _)| state.contains(*winit))
    .fold(Modifiers::NONE, |held, (_, modifier)| held | modifier)
}

/// Returns the OS's code `native` as the place of a key winit leaves unnamed.
fn native_code(native: NativeKeyCode) -> PhysicalCode {
    let code = match native {
        NativeKeyCode::Windows(scan_code) => PhysicalCode::from_windows_scan_code(scan_code),
        // The Linux kernel's code winit gives sits 8 below XKB's
        NativeKeyCode::Xkb(code) => u16::try_from(code)
            .ok()
            .and_then(|code| code.checked_add(8))
            .and_then(PhysicalCode::from_xkb_keycode),
        NativeKeyCode::MacOS(keycode) => PhysicalCode::from_mac_keycode(keycode),
        _ => None,
    };
    code.unwrap_or(PhysicalCode::Unidentified)
}

/// Returns whether winit's `text` types into a page. Enter's carriage return
/// does; other control characters do not.
fn types_text(text: &str) -> bool {
    text == "\r" || !text.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use winit::keyboard::{KeyCode, NamedKey};

    use super::*;

    #[test]
    fn codes_follow_w3c_names() {
        assert_eq!(
            physical_code(PhysicalKey::Code(KeyCode::KeyA)),
            PhysicalCode::KeyA
        );
        assert_eq!(
            physical_code(PhysicalKey::Code(KeyCode::NumpadEnter)),
            PhysicalCode::NumpadEnter
        );
        assert_eq!(
            physical_code(PhysicalKey::Code(KeyCode::SuperLeft)),
            PhysicalCode::MetaLeft
        );
        assert_eq!(
            physical_code(PhysicalKey::Code(KeyCode::Meta)),
            PhysicalCode::Unidentified
        );
    }

    #[test]
    fn unnamed_keys_take_their_place_from_the_os_code() {
        let native = |code| physical_code(PhysicalKey::Unidentified(code));
        assert_eq!(native(NativeKeyCode::Windows(0x001e)), PhysicalCode::KeyA);
        assert_eq!(
            native(NativeKeyCode::Windows(0xe01d)),
            PhysicalCode::ControlRight
        );
        // The kernel's KEY_A
        assert_eq!(native(NativeKeyCode::Xkb(30)), PhysicalCode::KeyA);
        assert_eq!(native(NativeKeyCode::MacOS(0x00)), PhysicalCode::KeyA);
        assert_eq!(
            native(NativeKeyCode::Unidentified),
            PhysicalCode::Unidentified
        );
    }

    #[test]
    fn keys_follow_w3c_names() {
        assert_eq!(logical_key(&Key::Named(NamedKey::Enter)), LogicalKey::Enter);
        assert_eq!(
            logical_key(&Key::Named(NamedKey::Space)),
            LogicalKey::Character(" ".to_owned())
        );
        assert_eq!(logical_key(&Key::Named(NamedKey::Super)), LogicalKey::Meta);
        assert_eq!(
            logical_key(&Key::Character("é".into())),
            LogicalKey::Character("é".to_owned())
        );
        assert_eq!(logical_key(&Key::Dead(Some('´'))), LogicalKey::Dead);
    }

    #[test]
    fn text_types_unless_it_is_a_control_character() {
        assert!(types_text("a"));
        assert!(types_text("é"));
        assert!(types_text("\r"));
        assert!(!types_text("\u{8}"));
        assert!(!types_text("\t"));
        assert!(!types_text("\u{1b}"));
    }

    #[test]
    fn modifiers_name_super_meta() {
        assert_eq!(
            modifiers(ModifiersState::SHIFT | ModifiersState::SUPER),
            Modifiers::SHIFT | Modifiers::META
        );
        assert_eq!(modifiers(ModifiersState::empty()), Modifiers::NONE);
    }
}
