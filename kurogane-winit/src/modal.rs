//! Pumps inside a Windows modal loop.
//!
//! winit holds its events while one of its handlers runs. A modal loop a host
//! opens there (a native menu, a message box, a file dialog) takes no wake.
//! Each of Kurogane's requests also reaches a message-only window of the
//! pump's. Its timer keeps the longest wait. Every modal loop dispatches both;
//! cefclient's message window relies on that too.

use std::cell::RefCell;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use kurogane::PumpRequest;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_MESSAGE, KillTimer, PostMessageW,
    RegisterClassW, SetTimer, WM_APP, WM_TIMER, WNDCLASSW,
};

use crate::pump::{MAX_PUMP_DELAY, Shared};

/// Message of a request, its delay in milliseconds and the microseconds from
/// [`epoch`] it was made at.
const WM_PUMP: u32 = WM_APP + 1;
/// Timer of the longest wait.
const LONGEST: usize = 1;
/// Timer of a delayed request's deadline.
const DEADLINE: usize = 2;

thread_local! {
    /// Pumps of this thread's windows keyed by window.
    static PUMPS: RefCell<Vec<(usize, Rc<Shared>)>> = const { RefCell::new(Vec::new()) };
}

/// Returns the instant requests count their time from.
fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Returns the NUL-terminated name of the window class.
fn class_name() -> Vec<u16> {
    "KuroganeWinitPump\0".encode_utf16().collect()
}

/// Message-only window of a pump. None where Windows made none; the winit
/// loop alone pumps then.
pub(crate) struct MessageWindow(Option<usize>);

impl MessageWindow {
    /// Makes the window of the pump of `shared` on this thread.
    pub(crate) fn new(shared: Rc<Shared>) -> Self {
        let class = class_name();
        // SAFETY: the class and its name live through the calls; a second
        // registration of the same class is merely refused. A message-only
        // window takes no parent, menu or creation data
        let window = unsafe {
            let instance = GetModuleHandleW(null());
            let class_info = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&raw const class_info);
            CreateWindowExW(
                0,
                class.as_ptr(),
                null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                instance,
                null(),
            )
        };
        if window.is_null() {
            return Self(None);
        }
        let id = window as usize;
        PUMPS.with_borrow_mut(|pumps| pumps.push((id, shared)));
        // SAFETY: the window is this thread's
        unsafe { SetTimer(window, LONGEST, millis(MAX_PUMP_DELAY), None) };
        Self(Some(id))
    }

    /// Poster of requests to the window from any thread.
    pub(crate) fn poster(&self) -> Poster {
        Poster(self.0)
    }
}

impl Drop for MessageWindow {
    fn drop(&mut self) {
        let Some(id) = self.0 else {
            return;
        };
        PUMPS.with_borrow_mut(|pumps| pumps.retain(|(window, _)| *window != id));
        // SAFETY: the window is this thread's; its timers go with it
        unsafe { DestroyWindow(id as HWND) };
    }
}

/// Sender of requests to a pump's window from any thread.
#[derive(Clone, Copy)]
pub(crate) struct Poster(Option<usize>);

impl Poster {
    /// Posts `request` to the window with the time it was made.
    pub(crate) fn post(self, request: PumpRequest) {
        let Some(id) = self.0 else {
            return;
        };
        let delay = match request {
            PumpRequest::Now => 0,
            PumpRequest::After(delay) => millis(delay) as usize,
        };
        let made = Instant::now()
            .saturating_duration_since(epoch())
            .as_micros();
        let made = isize::try_from(made).unwrap_or(isize::MAX);
        // SAFETY: posting takes plain values; a window that went refuses it
        unsafe { PostMessageW(id as HWND, WM_PUMP, delay, made) };
    }
}

/// Returns `time` in whole milliseconds as a Win32 timer takes them (one at
/// the least).
fn millis(time: Duration) -> u32 {
    u32::try_from(time.as_millis()).unwrap_or(u32::MAX).max(1)
}

/// Window procedure of the pumps' windows. A request moves the pump's
/// deadline; either message pumps when due.
unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message != WM_PUMP && message != WM_TIMER {
        // SAFETY: the system's own handling of a message it sent
        return unsafe { DefWindowProcW(window, message, wparam, lparam) };
    }
    let id = window as usize;
    let shared = PUMPS.with_borrow(|pumps| {
        pumps
            .iter()
            .find(|(of, _)| *of == id)
            .map(|(_, shared)| Rc::clone(shared))
    });
    let Some(shared) = shared else {
        return 0;
    };
    match message {
        WM_PUMP => {
            let made = epoch() + Duration::from_micros(lparam.max(0) as u64);
            let delay = Duration::from_millis(wparam as u64);
            shared.take(made + delay);
            if wparam > 0 {
                // SAFETY: the window is this thread's
                unsafe { SetTimer(window, DEADLINE, millis(delay), None) };
            }
        }
        _ if wparam == DEADLINE => {
            // SAFETY: the window is this thread's
            unsafe { KillTimer(window, DEADLINE) };
        }
        _ => {}
    }
    if let Some(handle) = shared.handle() {
        shared.pump_if_due(|| handle.pump());
    }
    0
}
