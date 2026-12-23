//! Pumps of CEF's external message pump.
//!
//! An application with a scheduler pumps CEF itself; CEF asks for pumps
//! through the scheduler. CEF stays silent about a task posted while it holds
//! immediate work. It drops what a pump's slice leaves undone. Kurogane asks
//! for both. A task Kurogane posts to CEF's UI thread asks for a pump once
//! until the next pump begins. A pump that used its whole slice asks for one
//! more.
//!
//! A pump inside another does nothing. Chromium runs none of its tasks inside
//! a running one; a nested pump paints nothing and dispatches no message.
//! Under the external pump it would only spin out its slice.

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tanso::*;

use crate::app::{PumpRequest, PumpScheduler};

/// Time a pump of CEF's external pump works through before it returns with
/// work left (CEF's kMaxTimeSlice).
const SLICE: Duration = Duration::from_millis(10);

/// Application's scheduler kept as CEF starts under its external pump.
static SCHEDULER: OnceLock<PumpScheduler> = OnceLock::new();

/// Whether Kurogane asked for a pump since the last one began.
static ASKED: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Whether a pump runs on this thread.
    static PUMPING: Cell<bool> = const { Cell::new(false) };
    /// Whether the last pump was the one a full slice asked for.
    static AFTER_FULL_SLICE: Cell<bool> = const { Cell::new(false) };
}

/// Keeps `scheduler` for Kurogane's own requests. A process runs one runtime;
/// the first one holds.
pub(crate) fn keep_scheduler(scheduler: PumpScheduler) {
    let _ = SCHEDULER.set(scheduler);
}

/// Posts `task` to CEF's UI thread and asks for a pump to run it. Returns
/// whether CEF took it. Both may run the application's scheduler before this
/// returns; the caller holds no lock the scheduler could wait for.
pub(crate) fn post_ui(task: &mut Task) -> bool {
    let posted = post_task(ThreadId::UI, task) != 0;
    if posted {
        ask();
    }
    posted
}

/// Posts `task` to CEF's UI thread to run after `delay` and asks for a pump
/// then. Returns whether CEF took it.
pub(crate) fn post_ui_after(task: &mut Task, delay: Duration) -> bool {
    let delay_ms = i64::try_from(delay.as_millis()).unwrap_or(i64::MAX);
    let posted = post_delayed_task(ThreadId::UI, task, delay_ms) != 0;
    if let Some(scheduler) = SCHEDULER.get().filter(|_| posted) {
        scheduler(PumpRequest::After(delay));
    }
    posted
}

/// Asks the scheduler for a pump now. It asks once until the next pump begins.
fn ask() {
    if let Some(scheduler) = SCHEDULER.get()
        && !ASKED.swap(true, Ordering::AcqRel)
    {
        scheduler(PumpRequest::Now);
    }
}

/// Pumps CEF once. On Linux under the external pump the glib sources CEF
/// leaves alone are dispatched before it. Returns whether it pumped; a pump
/// inside another does not.
pub(crate) fn pump() -> bool {
    let Some(_pumping) = Pumping::begin() else {
        return false;
    };
    ASKED.store(false, Ordering::Release);
    // CEF's external pump leaves them to the application
    #[cfg(target_os = "linux")]
    if SCHEDULER.get().is_some() {
        crate::platform::linux::dispatch_glib_events();
    }
    let start = Instant::now();
    do_message_loop_work();
    // One more pump takes what a full slice left and asks for none itself; a
    // CEF that stays busy waits for its own requests and the host's longest
    // wait
    let again = start.elapsed() >= SLICE && !AFTER_FULL_SLICE.get();
    AFTER_FULL_SLICE.set(again);
    if again {
        ask();
    }
    true
}

/// A pump running on this thread while held.
struct Pumping(());

impl Pumping {
    /// Returns the pump begun or None inside another.
    fn begin() -> Option<Self> {
        // Made only when begun; a guard made and dropped would end the outer
        // pump's
        (!PUMPING.replace(true)).then(|| Self(()))
    }
}

impl Drop for Pumping {
    fn drop(&mut self) {
        PUMPING.set(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pump_inside_a_pump_does_nothing() {
        let outer = Pumping::begin();
        assert!(outer.is_some());
        assert!(!pump());
        assert!(PUMPING.get(), "the outer pump still runs");
        assert!(!pump());
        drop(outer);
        assert!(!PUMPING.get());
    }
}
