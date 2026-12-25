//! Filters the Chromium commands a Kurogane window runs.
//!
//! A Kurogane window has no standard browser UI (tab strips, toolbars and
//! app menus). CEF still runs Chrome's default shortcuts (Ctrl+N and Ctrl+T for
//! example). The context menu is Kurogane's own (`crate::context_menu`); its
//! standard items ask the application as these commands do.
//!
//! A strict allowlist keeps CEF from opening unmanaged native windows or tabs.
//! A command runs only when it acts on the current page. Every other command
//! is dropped on purpose. On macOS Chrome's quit command maps ⌘Q to
//! application termination.
//!
//! The application's [`App::on_chrome_command`](crate::App::on_chrome_command)
//! is asked about each command the allowlist lets run as a [`ChromeCommand`].
//! It may refuse it. It never sees a command Kurogane refuses and so never
//! allows one.
//!
//! Kurogane's own key shortcuts (`crate::shortcuts`) run as these commands.
//! The hook decides them as it decides the context menu's.

use std::ffi::{CStr, c_int};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::OnceLock;

use tanso::*;

use tracing::{debug, error};

use crate::before_unload;
use crate::browser_registry::{BrowserId, BrowserType};
use crate::runtime::AppHandle;

/// Command [`App::on_chrome_command`](crate::App::on_chrome_command) is
/// asked about before Chromium runs it in a window of the application's. It
/// comes from a key shortcut or the context menu. Chromium's own commands are
/// folded by what the user asked for. Every kind of reload is
/// [`Reload`](Self::Reload); the context menu's Copy and Ctrl+C are both
/// [`Copy`](Self::Copy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChromeCommand {
    Back,
    Forward,
    /// Reload including one bypassing or clearing the cache.
    Reload,
    Stop,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Fullscreen,
    /// Find, find next and find previous.
    Find,
    Print,
    Cut,
    Copy,
    /// Paste including paste matching the style around it.
    Paste,
    Delete,
    SelectAll,
    Undo,
    Redo,
    /// Closing the window (Ctrl+W and Ctrl+Shift+W).
    Close,
    /// DevTools, its console, inspect and the context menu's Inspect.
    DevTools,
}

/// Command about to run for
/// [`App::on_chrome_command`](crate::App::on_chrome_command).
#[derive(Debug, Clone)]
pub struct ChromeCommandRequest {
    command: ChromeCommand,
    browser: Option<BrowserId>,
}

impl ChromeCommandRequest {
    pub(crate) fn new(command: ChromeCommand, browser: Option<BrowserId>) -> Self {
        Self { command, browser }
    }

    /// Command about to run.
    pub fn command(&self) -> ChromeCommand {
        self.command
    }

    /// Browser it runs in.
    pub fn browser(&self) -> Option<BrowserId> {
        self.browser
    }
}

/// Answer of [`App::on_chrome_command`](crate::App::on_chrome_command).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum CommandDecision {
    /// The command runs.
    #[default]
    Default,
    /// The command does not run.
    Refuse,
}

/// Strict allowlist of page-local commands. Each name from
/// `cef_command_ids.h` pairs with the command it is to the application.
const ALLOWED: &[(&CStr, ChromeCommand)] = &[
    // Navigation within the page
    (c"IDC_BACK", ChromeCommand::Back),
    (c"IDC_FORWARD", ChromeCommand::Forward),
    (c"IDC_RELOAD", ChromeCommand::Reload),
    (c"IDC_RELOAD_BYPASSING_CACHE", ChromeCommand::Reload),
    (c"IDC_RELOAD_CLEARING_CACHE", ChromeCommand::Reload),
    (c"IDC_STOP", ChromeCommand::Stop),
    // Zoom, fullscreen, find and print
    (c"IDC_ZOOM_PLUS", ChromeCommand::ZoomIn),
    (c"IDC_ZOOM_NORMAL", ChromeCommand::ZoomReset),
    (c"IDC_ZOOM_MINUS", ChromeCommand::ZoomOut),
    (c"IDC_FULLSCREEN", ChromeCommand::Fullscreen),
    (c"IDC_FIND", ChromeCommand::Find),
    (c"IDC_FIND_NEXT", ChromeCommand::Find),
    (c"IDC_FIND_PREVIOUS", ChromeCommand::Find),
    (c"IDC_PRINT", ChromeCommand::Print),
    // Editing from shortcuts and from the context menu
    (c"IDC_CUT", ChromeCommand::Cut),
    (c"IDC_COPY", ChromeCommand::Copy),
    (c"IDC_PASTE", ChromeCommand::Paste),
    (c"IDC_CONTENT_CONTEXT_CUT", ChromeCommand::Cut),
    (c"IDC_CONTENT_CONTEXT_COPY", ChromeCommand::Copy),
    (c"IDC_CONTENT_CONTEXT_PASTE", ChromeCommand::Paste),
    (
        c"IDC_CONTENT_CONTEXT_PASTE_AND_MATCH_STYLE",
        ChromeCommand::Paste,
    ),
    (c"IDC_CONTENT_CONTEXT_DELETE", ChromeCommand::Delete),
    (c"IDC_CONTENT_CONTEXT_SELECTALL", ChromeCommand::SelectAll),
    (c"IDC_CONTENT_CONTEXT_UNDO", ChromeCommand::Undo),
    (c"IDC_CONTENT_CONTEXT_REDO", ChromeCommand::Redo),
    // Closing the window the command came from
    (c"IDC_CLOSE_TAB", ChromeCommand::Close),
    (c"IDC_CLOSE_WINDOW", ChromeCommand::Close),
    // Developer tools opening as Kurogane popups
    (c"IDC_DEV_TOOLS", ChromeCommand::DevTools),
    (c"IDC_DEV_TOOLS_CONSOLE", ChromeCommand::DevTools),
    (c"IDC_DEV_TOOLS_INSPECT", ChromeCommand::DevTools),
    (c"IDC_DEV_TOOLS_TOGGLE", ChromeCommand::DevTools),
    (
        c"IDC_CONTENT_CONTEXT_INSPECTELEMENT",
        ChromeCommand::DevTools,
    ),
];

/// Returns the command the Chromium command of name `name` is to the
/// application when [`ALLOWED`] lets it run.
pub(crate) fn command_named(name: &CStr) -> Option<ChromeCommand> {
    ALLOWED
        .iter()
        .find(|&&(allowed, _)| allowed == name)
        .map(|&(_, command)| command)
}

/// Returns the runtime IDs of the [`ALLOWED`] command names. CEF's command IDs
/// change between Chromium versions while the names stay stable. The IDs
/// resolve once into a [`OnceLock`].
fn allowed_ids() -> &'static [(c_int, ChromeCommand)] {
    static IDS: OnceLock<Vec<(c_int, ChromeCommand)>> = OnceLock::new();
    IDS.get_or_init(|| {
        ALLOWED
            .iter()
            .filter_map(|&(name, command)| Some((tanso::id_for_command_id_name(name)?, command)))
            .collect()
    })
}

/// Returns the ID range CEF reserves for context menu items the application
/// defines.
fn custom_context_ids() -> Option<(c_int, c_int)> {
    static RANGE: OnceLock<Option<(c_int, c_int)>> = OnceLock::new();
    *RANGE.get_or_init(|| {
        Some((
            tanso::id_for_command_id_name(c"IDC_CONTENT_CONTEXT_CUSTOM_FIRST")?,
            tanso::id_for_command_id_name(c"IDC_CONTENT_CONTEXT_CUSTOM_LAST")?,
        ))
    })
}

/// Returns the ID of Chrome's macOS quit command.
#[cfg(target_os = "macos")]
fn exit_id() -> Option<c_int> {
    static ID: OnceLock<Option<c_int>> = OnceLock::new();
    *ID.get_or_init(|| tanso::id_for_command_id_name(c"IDC_EXIT"))
}

/// Returns the ID of Chromium's command that closes a page as Ctrl+W does.
fn close_tab_id() -> Option<c_int> {
    static ID: OnceLock<Option<c_int>> = OnceLock::new();
    *ID.get_or_init(|| tanso::id_for_command_id_name(c"IDC_CLOSE_TAB"))
}

/// Closes the application window that shows `browser` as its close button
/// does. Returns false for any other browser. UI thread only.
fn close_window_of(app: &AppHandle, browser: Option<BrowserId>) -> bool {
    // The guard ends with the block; the close runs the window delegate
    let window = {
        let reg = app.registry();
        browser
            .and_then(|browser| reg.windows.window_id_for_browser(browser))
            .filter(|&id| reg.windows.closable(id).is_some())
            .and_then(|id| reg.windows.get(id))
            .map(|entry| entry.window.clone())
    };
    let Some(window) = window else {
        return false;
    };
    window.close();
    true
}

/// What Kurogane does with a command.
enum Verdict {
    /// An allowlisted command the application is asked about.
    Ask(ChromeCommand),
    /// A context menu item the application defined. It runs.
    Run,
    Refuse,
}

/// Returns what a Kurogane window does with command `id`.
fn verdict(id: c_int, disposition: WindowOpenDisposition) -> Verdict {
    if disposition != WindowOpenDisposition::CURRENT_TAB {
        return Verdict::Refuse;
    }
    if let Some(&(_, command)) = allowed_ids().iter().find(|(allowed, _)| *allowed == id) {
        return Verdict::Ask(command);
    }
    if custom_context_ids().is_some_and(|(first, last)| (first..=last).contains(&id)) {
        return Verdict::Run;
    }
    Verdict::Refuse
}

/// Returns whether the application refuses `command` in `browser`. The
/// command comes from a key shortcut or the context menu
/// (`crate::context_menu`).
pub(crate) fn refuses(app: &AppHandle, command: ChromeCommand, browser: Option<BrowserId>) -> bool {
    decide(app, command, browser) == CommandDecision::Refuse
}

/// Asks the application's hook about `command` in `browser`. A hook that
/// panics refuses the command; the hook is there to restrict what runs.
fn decide(app: &AppHandle, command: ChromeCommand, browser: Option<BrowserId>) -> CommandDecision {
    let Some(hooks) = app.hooks() else {
        return CommandDecision::Default;
    };
    let Some(hook) = hooks.chrome_command.as_ref() else {
        return CommandDecision::Default;
    };
    // The guard ends with the statement
    let kind = browser.and_then(|id| {
        app.registry()
            .browsers
            .get(id)
            .map(|state| state.metadata.browser_type)
    });
    // Chromium's own browsers (DevTools' included) are not the application's
    if matches!(kind, Some(BrowserType::DevTools | BrowserType::ChromeUi)) {
        return CommandDecision::Default;
    }
    let request = ChromeCommandRequest::new(command, browser);
    match catch_unwind(AssertUnwindSafe(|| hook(&request, app))) {
        Ok(decision) => decision,
        Err(_) => {
            error!("on_chrome_command panicked; {command:?} is refused");
            CommandDecision::Refuse
        }
    }
}

// Leave CEF's four `is_chrome_*` callbacks at their defaults. tanso returns
// 0 for them where CEF's C++ defaults return true. That keeps the app menu
// items, page actions and toolbar buttons of a Chrome-style window hidden
// when Chromium creates them itself
wrap_command_handler! {
    pub struct KuroganeCommandHandler {
        app: AppHandle,
    }

    impl CommandHandler {
        fn on_chrome_command(
            &self,
            browser: &mut Browser,
            command_id: c_int,
            disposition: WindowOpenDisposition,
        ) -> c_int {
            // Allow macOS's quit command to terminate the application
            #[cfg(target_os = "macos")]
            if Some(command_id) == exit_id() {
                debug!("[Commands] Chrome's quit command: quitting as the menu's Quit does");
                crate::platform::macos::quit();
                return 1;
            }

            match verdict(command_id, disposition) {
                Verdict::Ask(command) => {
                    let browser_id = self.app.registry().browsers.find_id_by_browser(browser);
                    match decide(&self.app, command, browser_id) {
                        CommandDecision::Default
                            if command == ChromeCommand::Close
                                && browser_id
                                    .is_some_and(|id| before_unload::asks_user(&self.app, id)) =>
                        {
                            debug!("[Commands] {command:?} ({command_id}): the page is asking");
                            1
                        }
                        // Chromium would close the page without asking the
                        // window
                        CommandDecision::Default
                            if Some(command_id) == close_tab_id()
                                && close_window_of(&self.app, browser_id) =>
                        {
                            debug!("[Commands] {command:?} ({command_id}) closes the window");
                            1
                        }
                        CommandDecision::Default => {
                            debug!("[Commands] {command:?} ({command_id}) runs");
                            0 // Not handled; CEF runs the command
                        }
                        CommandDecision::Refuse => {
                            debug!("[Commands] {command:?} ({command_id}) refused by the application");
                            1
                        }
                    }
                }
                Verdict::Run => 0,
                Verdict::Refuse => {
                    debug!("[Commands] refused Chrome command {command_id} ({disposition:?})");
                    1 // Handled; CEF drops the command
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_allowed_command_has_one_name_and_every_command_is_reachable() {
        let mut names: Vec<&CStr> = ALLOWED.iter().map(|&(name, _)| name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), ALLOWED.len(), "a name is listed twice");
        for command in [
            ChromeCommand::Back,
            ChromeCommand::Forward,
            ChromeCommand::Reload,
            ChromeCommand::Stop,
            ChromeCommand::ZoomIn,
            ChromeCommand::ZoomOut,
            ChromeCommand::ZoomReset,
            ChromeCommand::Fullscreen,
            ChromeCommand::Find,
            ChromeCommand::Print,
            ChromeCommand::Cut,
            ChromeCommand::Copy,
            ChromeCommand::Paste,
            ChromeCommand::Delete,
            ChromeCommand::SelectAll,
            ChromeCommand::Undo,
            ChromeCommand::Redo,
            ChromeCommand::Close,
            ChromeCommand::DevTools,
        ] {
            assert!(
                ALLOWED.iter().any(|&(_, allowed)| allowed == command),
                "{command:?} names no allowed command"
            );
        }
    }
}
