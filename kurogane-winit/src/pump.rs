//! Kurogane's pump in a winit loop.
//!
//! Chromium asks for work through Kurogane's scheduler from any thread. Each
//! request reaches the loop as a [`Wake`] inside the host's own user event. The
//! loop pumps at the earliest deadline asked for and at least every 33 ms as
//! cefclient does. On Windows each request also reaches a message window of
//! the pump's. That window keeps the pumps going through a modal loop the host
//! opens inside one of winit's handlers.

use std::cell::Cell;
#[cfg(windows)]
use std::cell::OnceCell;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[cfg(windows)]
use kurogane::AppHandle;
use kurogane::{AppInstance, PumpRequest};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};

/// Longest wait between two pumps (cefclient's kMaxTimerDelay). CEF does not
/// promise to ask again after every pump.
pub(crate) const MAX_PUMP_DELAY: Duration = Duration::from_millis(1000 / 30);

/// Sender of wakes into a connected loop.
type WakeSender = Box<dyn Fn(Wake) + Send + Sync>;

/// Kurogane's wake of a winit loop carried by the host's user event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wake {
    /// Instant Chromium asks to be pumped at or None for an offscreen browser's
    /// news.
    deadline: Option<Instant>,
}

/// State a pump and its window share on the UI thread.
pub(crate) struct Shared {
    /// Earliest deadline not yet pumped. It is never later than the longest
    /// wait after the last pump.
    next: Cell<Instant>,
    /// Start of the last pump. That pump serves every request made before it.
    started: Cell<Option<Instant>>,
    /// Pumps run so far.
    pumps: Cell<u64>,
    /// Kurogane's handle for the window's pumps from the loop's first pump on.
    #[cfg(windows)]
    handle: OnceCell<AppHandle>,
}

impl Shared {
    fn new() -> Self {
        Self {
            next: Cell::new(Instant::now()),
            started: Cell::new(None),
            pumps: Cell::new(0),
            #[cfg(windows)]
            handle: OnceCell::new(),
        }
    }

    /// Keeps `deadline` when it comes before the next one and after the last
    /// pump began. That pump served any request before it.
    pub(crate) fn take(&self, deadline: Instant) {
        if self
            .started
            .get()
            .is_some_and(|started| deadline <= started)
        {
            return;
        }
        // Keep the earliest; pumping early does no harm and pumping late
        // stalls Chromium
        self.next.set(self.next.get().min(deadline));
    }

    /// Pumps Chromium through `pump` when the next deadline has passed. A pump
    /// Kurogane refused (one inside another) leaves the deadline due.
    pub(crate) fn pump_if_due(&self, pump: impl FnOnce() -> bool) {
        let now = Instant::now();
        if now < self.next.get() || !pump() {
            return;
        }
        self.started.set(Some(now));
        self.pumps.set(self.pumps.get() + 1);
        // The longest wait counts from the pump's end; a pump longer than it
        // would leave the next one due at once
        self.next.set(Instant::now() + MAX_PUMP_DELAY);
    }

    /// Kurogane's handle once the loop has pumped.
    #[cfg(windows)]
    pub(crate) fn handle(&self) -> Option<&AppHandle> {
        self.handle.get()
    }
}

/// Kurogane's pump in a winit loop.
///
/// The pump comes first. Kurogane starts with its
/// [`scheduler`](Self::scheduler) before winit's loop exists as macOS
/// requires. [`connect`](Self::connect) then gives it the loop. On macOS the
/// loop keeps Kurogane's menus when built with
/// `EventLoopBuilderExtMacOS::with_default_menu(false)`. Make it on the thread
/// that runs the loop.
pub struct Pump {
    /// Sender set once the loop exists and read by Chromium's threads.
    sender: Arc<OnceLock<WakeSender>>,
    shared: Rc<Shared>,
    /// Window whose messages every modal loop dispatches.
    #[cfg(windows)]
    window: crate::modal::MessageWindow,
}

impl Pump {
    /// Pump that pumps at once when its loop first waits.
    pub fn new() -> Self {
        let shared = Rc::new(Shared::new());
        Self {
            sender: Arc::default(),
            #[cfg(windows)]
            window: crate::modal::MessageWindow::new(Rc::clone(&shared)),
            shared,
        }
    }

    /// Returns the scheduler that sends Chromium's requests to the loop for
    /// [`App::scheduler`](kurogane::App::scheduler). A request before
    /// [`connect`](Self::connect) goes nowhere; the first pump covers it.
    pub fn scheduler(&self) -> impl Fn(PumpRequest) + Send + Sync + 'static {
        let sender = Arc::clone(&self.sender);
        #[cfg(windows)]
        let window = self.window.poster();
        move |request: PumpRequest| {
            if let Some(send) = sender.get() {
                send(Wake {
                    deadline: Some(request.deadline(Instant::now())),
                });
            }
            #[cfg(windows)]
            window.post(request);
        }
    }

    /// Returns the wake that ends the loop's wait for an offscreen browser's
    /// news for [`OffscreenOptions::wake`](kurogane::OffscreenOptions::wake).
    pub fn browser_wake(&self) -> impl Fn() + Send + Sync + 'static {
        let sender = Arc::clone(&self.sender);
        move || {
            if let Some(send) = sender.get() {
                send(Wake { deadline: None });
            }
        }
    }

    /// Connects the pump to the loop of `proxy`. Each wake travels in the
    /// host's event that `wrap` makes. The first connection holds; a later one
    /// changes nothing.
    pub fn connect<T: Send + 'static>(
        &self,
        proxy: EventLoopProxy<T>,
        wrap: impl Fn(Wake) -> T + Send + Sync + 'static,
    ) {
        let _ = self.sender.set(Box::new(move |wake| {
            // A loop that ended takes no more wakes
            let _ = proxy.send_event(wrap(wake));
        }));
    }

    /// Takes `wake` from the host's user event and pumps Chromium when due.
    /// Windows runs a loop of its own while the user moves or resizes a window
    /// and calls no `about_to_wait` there; Chromium's requests keep it pumped.
    pub fn wake(&mut self, runtime: &AppInstance, wake: Wake) {
        self.take(wake);
        self.pump_if_due(runtime);
    }

    /// Keeps `wake`'s deadline when it has one. An offscreen browser's news has
    /// none.
    fn take(&self, wake: Wake) {
        if let Some(deadline) = wake.deadline {
            self.shared.take(deadline);
        }
    }

    /// Pumps Chromium when the next deadline has passed.
    fn pump_if_due(&mut self, runtime: &AppInstance) {
        #[cfg(windows)]
        self.shared.handle.get_or_init(|| runtime.handle().clone());
        self.shared.pump_if_due(|| runtime.pump());
    }

    /// Instant of the next pump at the latest.
    pub fn deadline(&self) -> Instant {
        self.shared.next.get()
    }

    /// Number of times the pump has pumped Chromium.
    pub fn pumps(&self) -> u64 {
        self.shared.pumps.get()
    }

    /// Pumps Chromium when due and has the loop wait for the next deadline or
    /// exit once Kurogane shuts down. Call it from
    /// `ApplicationHandler::about_to_wait`. A host pacing its own frames sets
    /// its control flow after this call and wakes by
    /// [`deadline`](Self::deadline).
    pub fn about_to_wait(&mut self, runtime: &AppInstance, event_loop: &ActiveEventLoop) {
        self.pump_if_due(runtime);
        if runtime.should_shutdown() {
            event_loop.exit();
            return;
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.deadline()));
    }
}

impl Default for Pump {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_earliest_deadline_holds() {
        let shared = Shared::new();
        let start = Instant::now();
        shared.next.set(start + Duration::from_secs(1));

        let soon = start + Duration::from_millis(10);
        shared.take(soon);
        assert_eq!(shared.next.get(), soon);

        shared.take(start + Duration::from_millis(500));
        assert_eq!(shared.next.get(), soon);
    }

    #[test]
    fn a_pump_serves_the_requests_made_before_it() {
        let shared = Shared::new();
        let asked = Instant::now();
        shared.pump_if_due(|| true);
        let next = shared.next.get();
        shared.take(asked);
        assert_eq!(shared.next.get(), next);
        assert_eq!(shared.pumps.get(), 1);
    }

    #[test]
    fn a_browser_wake_moves_no_deadline() {
        let pump = Pump::new();
        let deadline = pump.deadline();
        pump.take(Wake { deadline: None });
        assert_eq!(pump.deadline(), deadline);
    }

    #[test]
    fn requests_before_connecting_go_nowhere() {
        let pump = Pump::new();
        pump.scheduler()(PumpRequest::Now);
        pump.browser_wake()();
        assert!(pump.sender.get().is_none());
    }
}
