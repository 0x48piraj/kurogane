//! Linux-specific pumping.

use std::ffi::{c_int, c_void};
use std::sync::OnceLock;

/// glib's `g_main_context_iteration`.
type ContextIteration = unsafe extern "C" fn(context: *mut c_void, may_block: c_int) -> c_int;

/// Most glib iterations of one pump (past Chromium's bursts of hundreds). A
/// source that is always ready would otherwise hold the pump for good.
const MAX_ITERATIONS: usize = 1024;

/// Dispatches everything ready on glib's default main context without
/// waiting.
///
/// Chromium reads its X11 and Wayland connections from glib sources on that
/// context. CEF's external message pump never iterates it. An application
/// pumping CEF itself gets no input, window close or resize unless its pump
/// does; cefclient's Linux pump is a glib loop for the same reason. One
/// iteration is not enough. It dispatches only the sources ready at the
/// highest priority and Chromium's come ready in bursts of hundreds.
pub(crate) fn dispatch_glib_events() {
    static ITERATION: OnceLock<Option<ContextIteration>> = OnceLock::new();
    let iteration = ITERATION.get_or_init(|| {
        // The libglib that libcef links is loaded already
        // SAFETY: RTLD_DEFAULT searches the libraries already loaded; the
        // name is NUL-terminated
        let symbol =
            unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"g_main_context_iteration".as_ptr()) };
        // SAFETY: a non-null result is glib's g_main_context_iteration with the
        // signature ContextIteration
        (!symbol.is_null())
            .then(|| unsafe { std::mem::transmute::<*mut c_void, ContextIteration>(symbol) })
    });
    if let Some(iteration) = iteration {
        // Drain until nothing is ready as GTK applications do
        for _ in 0..MAX_ITERATIONS {
            // SAFETY: a null context is the default one and belongs to this
            // thread (CEF's UI thread); may_block 0 returns at once
            if unsafe { iteration(std::ptr::null_mut(), 0) } == 0 {
                break;
            }
        }
    }
}
