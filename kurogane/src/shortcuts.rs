//! Kurogane's key shortcuts.
//!
//! One table per OS with the same commands on each. Closing the window and
//! quitting run before the page sees the key so that no page keeps them.
//! The page's commands (reload, find, print, zoom, back and forward,
//! fullscreen and DevTools) run once the page lets the key through. Each
//! runs as the Chromium command it names and asks `App::on_chrome_command`
//! as any other command does. Chromium's own shortcuts differ by OS and by
//! window state.
//!
//! Chromium's reserved keys for commands Kurogane refuses (new tabs, new
//! windows and switching tabs) are ordinary keys the page gets first.
//!
//! Keys in Chromium's find bar reach no page. The window's accelerators and
//! the default macOS menu's key equivalents send the shortcuts run before
//! the page through the same decision.

use std::ffi::CStr;

#[cfg(not(target_os = "macos"))]
use tanso::ImplWindow;

use crate::chrome_commands::{self, ChromeCommand};
use crate::keys::{Modifiers, flag};

/// Kurogane shortcut of a key press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shortcut {
    /// Chromium command run before the page sees the key.
    BeforePage(&'static CStr),
    /// Chromium command run once the page lets the key through.
    AfterPage(&'static CStr),
    /// Key Chromium reserves for a command Kurogane refuses. The page gets it
    /// first as any key.
    Refused,
}

impl Shortcut {
    /// Name of the Chromium command it runs.
    pub(crate) fn name(self) -> Option<&'static CStr> {
        match self {
            Self::BeforePage(name) | Self::AfterPage(name) => Some(name),
            Self::Refused => None,
        }
    }

    /// Returns the command it runs as `App::on_chrome_command` names it.
    /// macOS's Quit has none.
    pub(crate) fn command(self) -> Option<ChromeCommand> {
        self.name().and_then(chrome_commands::command_named)
    }
}

/// Returns the shortcut of `key` pressed with exactly `modifiers`.
pub(crate) fn shortcut_for(key: VirtualKey, modifiers: Modifiers) -> Option<Shortcut> {
    let chord = modifiers.chord();
    let named = |table: &[(VirtualKey, u32, &'static CStr)]| {
        table
            .iter()
            .find(|&&(k, m, _)| k == key && m == chord)
            .map(|&(_, _, name)| name)
    };
    if let Some(name) = named(BEFORE_PAGE) {
        return Some(Shortcut::BeforePage(name));
    }
    if let Some(name) = named(AFTER_PAGE) {
        return Some(Shortcut::AfterPage(name));
    }
    REFUSED
        .iter()
        .any(|&(k, m)| k == key && m == chord)
        .then_some(Shortcut::Refused)
}

const NONE: u32 = 0;
const SHIFT: u32 = flag::SHIFT_DOWN;
const CTRL: u32 = flag::CONTROL_DOWN;
const ALT: u32 = flag::ALT_DOWN;
#[cfg(target_os = "macos")]
const CMD: u32 = flag::COMMAND_DOWN;

/// Windows virtual-key code CEF reports on every OS. Chromium's shortcuts
/// match on it. A letter's code follows the keyboard layout.
type VirtualKey = u32;

/// Shortcut chord as a Windows virtual-key code and CEF modifier flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Chord {
    key: u32,
    modifiers: u32,
}

impl Chord {
    /// Windows virtual-key code of the chord.
    pub(crate) fn key(self) -> u32 {
        self.key
    }

    /// CEF event flags of the keys held with the chord.
    pub(crate) fn modifiers(self) -> u32 {
        self.modifiers
    }

    /// Returns the shortcut the chord runs.
    pub(crate) fn shortcut(self) -> Option<Shortcut> {
        shortcut_for(self.key, Modifiers::from_flags(self.modifiers))
    }
}

/// Returns the virtual key of uppercase ASCII letter `letter`.
const fn letter(letter: char) -> VirtualKey {
    letter as VirtualKey
}

/// Returns the virtual key of function key F`number`.
const fn function_key(number: u32) -> VirtualKey {
    0x6F + number
}

const DIGIT_0: VirtualKey = 0x30;
#[cfg(not(target_os = "macos"))]
const PAGE_UP: VirtualKey = 0x21;
#[cfg(not(target_os = "macos"))]
const PAGE_DOWN: VirtualKey = 0x22;
#[cfg(not(target_os = "macos"))]
const ARROW_LEFT: VirtualKey = 0x25;
#[cfg(not(target_os = "macos"))]
const ARROW_RIGHT: VirtualKey = 0x27;
const PLUS: VirtualKey = 0xBB;
const MINUS: VirtualKey = 0xBD;
#[cfg(not(target_os = "macos"))]
const PAD_PLUS: VirtualKey = 0x6B;
#[cfg(not(target_os = "macos"))]
const PAD_MINUS: VirtualKey = 0x6D;
#[cfg(not(target_os = "macos"))]
const PAD_0: VirtualKey = 0x60;
#[cfg(target_os = "macos")]
const PERIOD: VirtualKey = 0xBE;
#[cfg(target_os = "macos")]
const LEFT_BRACKET: VirtualKey = 0xDB;
#[cfg(target_os = "macos")]
const RIGHT_BRACKET: VirtualKey = 0xDD;

/// Shortcuts run before the page. These are Close and macOS's Quit.
#[cfg(not(target_os = "macos"))]
const BEFORE_PAGE: &[(VirtualKey, u32, &CStr)] = &[
    (letter('W'), CTRL, c"IDC_CLOSE_TAB"),
    (function_key(4), CTRL, c"IDC_CLOSE_TAB"),
    (letter('W'), CTRL | SHIFT, c"IDC_CLOSE_WINDOW"),
    (function_key(4), ALT, c"IDC_CLOSE_WINDOW"),
];
#[cfg(target_os = "macos")]
const BEFORE_PAGE: &[(VirtualKey, u32, &CStr)] = &[
    (letter('W'), CMD, c"IDC_CLOSE_TAB"),
    (letter('W'), CMD | SHIFT, c"IDC_CLOSE_WINDOW"),
    (letter('Q'), CMD, c"IDC_EXIT"),
];

/// Chord of the default macOS menu's Close item.
#[cfg(target_os = "macos")]
pub(crate) const MACOS_CLOSE_CHORD: Chord = Chord {
    key: letter('W'),
    modifiers: CMD,
};

/// Chord of the default macOS menu's Quit item.
#[cfg(target_os = "macos")]
pub(crate) const MACOS_QUIT_CHORD: Chord = Chord {
    key: letter('Q'),
    modifiers: CMD,
};

/// Shortcuts run once the page lets the key through. Their keys are
/// Chromium's on Windows and Linux and Chrome's main menu's on macOS.
#[cfg(not(target_os = "macos"))]
const AFTER_PAGE: &[(VirtualKey, u32, &CStr)] = &[
    (letter('R'), CTRL, c"IDC_RELOAD"),
    (function_key(5), NONE, c"IDC_RELOAD"),
    (letter('R'), CTRL | SHIFT, c"IDC_RELOAD_BYPASSING_CACHE"),
    (function_key(5), CTRL, c"IDC_RELOAD_BYPASSING_CACHE"),
    (function_key(5), SHIFT, c"IDC_RELOAD_BYPASSING_CACHE"),
    (letter('F'), CTRL, c"IDC_FIND"),
    (letter('G'), CTRL, c"IDC_FIND_NEXT"),
    (function_key(3), NONE, c"IDC_FIND_NEXT"),
    (letter('G'), CTRL | SHIFT, c"IDC_FIND_PREVIOUS"),
    (function_key(3), SHIFT, c"IDC_FIND_PREVIOUS"),
    (letter('P'), CTRL, c"IDC_PRINT"),
    (PLUS, CTRL, c"IDC_ZOOM_PLUS"),
    (PLUS, CTRL | SHIFT, c"IDC_ZOOM_PLUS"),
    (PAD_PLUS, CTRL, c"IDC_ZOOM_PLUS"),
    (MINUS, CTRL, c"IDC_ZOOM_MINUS"),
    (MINUS, CTRL | SHIFT, c"IDC_ZOOM_MINUS"),
    (PAD_MINUS, CTRL, c"IDC_ZOOM_MINUS"),
    (DIGIT_0, CTRL, c"IDC_ZOOM_NORMAL"),
    (PAD_0, CTRL, c"IDC_ZOOM_NORMAL"),
    (ARROW_LEFT, ALT, c"IDC_BACK"),
    (ARROW_RIGHT, ALT, c"IDC_FORWARD"),
    (function_key(11), NONE, c"IDC_FULLSCREEN"),
    (function_key(12), NONE, c"IDC_DEV_TOOLS_TOGGLE"),
    (letter('I'), CTRL | SHIFT, c"IDC_DEV_TOOLS"),
    (letter('J'), CTRL | SHIFT, c"IDC_DEV_TOOLS_CONSOLE"),
    (letter('C'), CTRL | SHIFT, c"IDC_DEV_TOOLS_INSPECT"),
];
#[cfg(target_os = "macos")]
const AFTER_PAGE: &[(VirtualKey, u32, &CStr)] = &[
    (letter('R'), CMD, c"IDC_RELOAD"),
    (letter('R'), CMD | SHIFT, c"IDC_RELOAD_BYPASSING_CACHE"),
    (PERIOD, CMD, c"IDC_STOP"),
    (letter('F'), CMD, c"IDC_FIND"),
    (letter('G'), CMD, c"IDC_FIND_NEXT"),
    (letter('G'), CMD | SHIFT, c"IDC_FIND_PREVIOUS"),
    (letter('P'), CMD, c"IDC_PRINT"),
    (PLUS, CMD, c"IDC_ZOOM_PLUS"),
    (PLUS, CMD | SHIFT, c"IDC_ZOOM_PLUS"),
    (MINUS, CMD, c"IDC_ZOOM_MINUS"),
    (DIGIT_0, CMD, c"IDC_ZOOM_NORMAL"),
    (LEFT_BRACKET, CMD, c"IDC_BACK"),
    (RIGHT_BRACKET, CMD, c"IDC_FORWARD"),
    (letter('F'), CMD | CTRL, c"IDC_FULLSCREEN"),
    (function_key(12), NONE, c"IDC_DEV_TOOLS_TOGGLE"),
    (letter('I'), CMD | ALT, c"IDC_DEV_TOOLS"),
    (letter('J'), CMD | ALT, c"IDC_DEV_TOOLS_CONSOLE"),
    (letter('C'), CMD | ALT, c"IDC_DEV_TOOLS_INSPECT"),
];

/// Keys Chromium reserves on Windows and Linux for commands Kurogane refuses
/// (`BrowserCommandController::IsReservedCommandOrKey`). macOS has them only
/// in Chrome's main menu.
#[cfg(not(target_os = "macos"))]
const REFUSED: &[(VirtualKey, u32)] = &[
    (letter('T'), CTRL),
    (letter('N'), CTRL),
    (letter('N'), CTRL | SHIFT),
    (letter('T'), CTRL | SHIFT),
    (PAGE_DOWN, CTRL),
    (PAGE_UP, CTRL),
];
#[cfg(target_os = "macos")]
const REFUSED: &[(VirtualKey, u32)] = &[];

/// First command ID of Kurogane's window accelerators for shortcuts run
/// before the page.
#[cfg(not(target_os = "macos"))]
const ACCELERATOR_FIRST: std::os::raw::c_int = 0x4000_0000;

/// Registers Kurogane's close and quit shortcuts as window accelerators.
///
/// CEF's normal priority leaves the page's keys to the keyboard handler and
/// lets the focused find bar trigger the accelerator.
#[cfg(not(target_os = "macos"))]
pub(crate) fn register_window_accelerators(window: &mut tanso::Window) {
    fn pressed(on: bool) -> std::os::raw::c_int {
        if on { 1 } else { 0 }
    }

    for (index, &(key, modifiers, _)) in BEFORE_PAGE.iter().enumerate() {
        let Ok(index) = std::os::raw::c_int::try_from(index) else {
            continue;
        };
        let Ok(key_code) = std::os::raw::c_int::try_from(key) else {
            continue;
        };
        window.set_accelerator(
            ACCELERATOR_FIRST + index,
            key_code,
            pressed(modifiers & SHIFT != 0),
            pressed(modifiers & CTRL != 0),
            pressed(modifiers & ALT != 0),
            0,
        );
    }
}

/// Returns the chord of window accelerator `command_id` (None for one not
/// Kurogane's).
#[cfg(not(target_os = "macos"))]
pub(crate) fn accelerator_chord(command_id: std::os::raw::c_int) -> Option<Chord> {
    let index = usize::try_from(command_id.checked_sub(ACCELERATOR_FIRST)?).ok()?;
    let &(key, modifiers, _) = BEFORE_PAGE.get(index)?;
    Some(Chord { key, modifiers })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns the shortcut of the key of virtual-key code `key` pressed with
    /// `modifiers`.
    fn shortcut(key: i32, modifiers: u32) -> Option<Shortcut> {
        let event = tanso::KeyEvent {
            windows_key_code: key,
            modifiers,
            ..Default::default()
        };
        let press = crate::keys::KeyPress::from_cef(&event, None);
        shortcut_for(press.virtual_key(), press.modifiers())
    }

    #[test]
    fn every_shortcut_is_a_command_the_application_is_asked_about() {
        for &(key, modifiers, name) in BEFORE_PAGE.iter().chain(AFTER_PAGE) {
            let quit = cfg!(target_os = "macos") && name == c"IDC_EXIT";
            assert!(
                quit || chrome_commands::command_named(name).is_some(),
                "{key:?} {modifiers:#x} runs {name:?}, which Kurogane refuses"
            );
        }
    }

    #[test]
    fn a_key_is_one_shortcut_at_most() {
        let all: Vec<(VirtualKey, u32)> = BEFORE_PAGE
            .iter()
            .chain(AFTER_PAGE)
            .map(|&(k, m, _)| (k, m))
            .chain(REFUSED.iter().copied())
            .collect();
        for (i, chord) in all.iter().enumerate() {
            assert!(!all[i + 1..].contains(chord), "{chord:?} is listed twice");
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn every_before_page_shortcut_has_one_window_accelerator() {
        for (index, &(key, modifiers, name)) in BEFORE_PAGE.iter().enumerate() {
            let command_id = ACCELERATOR_FIRST + std::os::raw::c_int::try_from(index).unwrap();
            let chord = accelerator_chord(command_id).expect("registered");
            assert_eq!(chord.key(), key);
            assert_eq!(chord.modifiers(), modifiers);
            assert_eq!(chord.shortcut(), Some(Shortcut::BeforePage(name)));
        }
        assert_eq!(accelerator_chord(ACCELERATOR_FIRST - 1), None);
        let end = ACCELERATOR_FIRST + std::os::raw::c_int::try_from(BEFORE_PAGE.len()).unwrap();
        assert_eq!(accelerator_chord(end), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_macos_menu_chords_run_the_before_page_shortcuts() {
        assert_eq!(
            MACOS_CLOSE_CHORD.shortcut(),
            Some(Shortcut::BeforePage(c"IDC_CLOSE_TAB"))
        );
        assert_eq!(
            MACOS_QUIT_CHORD.shortcut(),
            Some(Shortcut::BeforePage(c"IDC_EXIT"))
        );
    }

    #[test]
    fn closing_runs_before_the_page_and_the_page_s_commands_after() {
        let primary = if cfg!(target_os = "macos") {
            flag::COMMAND_DOWN
        } else {
            CTRL
        };
        let close = shortcut(0x57, primary);
        assert_eq!(close, Some(Shortcut::BeforePage(c"IDC_CLOSE_TAB")));
        assert_eq!(
            close.and_then(Shortcut::command),
            Some(ChromeCommand::Close)
        );
        assert_eq!(
            shortcut(0x52, primary).and_then(Shortcut::command),
            Some(ChromeCommand::Reload)
        );
        assert!(matches!(
            shortcut(0x46, primary),
            Some(Shortcut::AfterPage(_))
        ));
        // AltGr arrives as Ctrl+Alt on Windows and makes no shortcut
        assert_eq!(shortcut(0x57, primary | ALT), None);
        assert_eq!(shortcut(0x57, NONE), None);
        assert_eq!(shortcut(0x41, primary), None);
    }

    #[test]
    fn devtools_has_the_platform_s_keys() {
        let devtools = if cfg!(target_os = "macos") {
            shortcut(0x49, flag::COMMAND_DOWN | ALT)
        } else {
            shortcut(0x49, CTRL | SHIFT)
        };
        assert_eq!(
            devtools.and_then(Shortcut::command),
            Some(ChromeCommand::DevTools)
        );
        assert_eq!(
            shortcut(0x7B, NONE).and_then(Shortcut::command),
            Some(ChromeCommand::DevTools)
        );
    }

    #[test]
    fn chromium_s_tab_and_window_keys_are_refused_where_chromium_reserves_them() {
        let new_tab = shortcut(0x54, CTRL);
        if cfg!(target_os = "macos") {
            assert_eq!(new_tab, None);
            assert_eq!(
                shortcut(0x51, flag::COMMAND_DOWN),
                Some(Shortcut::BeforePage(c"IDC_EXIT"))
            );
            assert_eq!(Shortcut::BeforePage(c"IDC_EXIT").command(), None);
        } else {
            assert_eq!(new_tab, Some(Shortcut::Refused));
            assert_eq!(shortcut(0x22, CTRL), Some(Shortcut::Refused));
            assert_eq!(Shortcut::Refused.name(), None);
        }
    }
}
