//! Focused field's input purpose as winit's IME purpose.

use kurogane::InputPurpose;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{ImePurpose, Window};

/// Returns winit's IME purpose for a field of `purpose` in `window` or None where
/// the IME stays off. It stays off without a field. It stays off for a password
/// field where winit passes the OS no purpose (everywhere but Wayland).
pub fn ime_purpose(window: &Window, purpose: InputPurpose) -> Option<ImePurpose> {
    purpose_where(purpose, takes_purpose(window))
}

/// Returns whether winit passes `window`'s IME purpose to the OS (on Wayland
/// alone).
fn takes_purpose(window: &Window) -> bool {
    window
        .window_handle()
        .is_ok_and(|handle| matches!(handle.as_raw(), RawWindowHandle::Wayland(_)))
}

/// Returns winit's IME purpose for a field of `purpose`. `passed` tells whether
/// winit passes it to the OS.
fn purpose_where(purpose: InputPurpose, passed: bool) -> Option<ImePurpose> {
    match purpose {
        InputPurpose::None => None,
        InputPurpose::Password if passed => Some(ImePurpose::Password),
        InputPurpose::Password => None,
        _ => Some(ImePurpose::Normal),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_password_field_asks_for_more_than_text() {
        assert_eq!(purpose_where(InputPurpose::None, true), None);
        assert_eq!(
            purpose_where(InputPurpose::Password, true),
            Some(ImePurpose::Password)
        );
        assert_eq!(
            purpose_where(InputPurpose::Email, true),
            Some(ImePurpose::Normal)
        );
    }

    #[test]
    fn a_password_field_turns_the_ime_off_where_winit_passes_no_purpose() {
        assert_eq!(purpose_where(InputPurpose::Password, false), None);
        assert_eq!(
            purpose_where(InputPurpose::Text, false),
            Some(ImePurpose::Normal)
        );
    }
}
