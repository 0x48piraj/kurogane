//! In-page drags of an offscreen browser.
//!
//! A page starts a drag (CEF's StartDragging) while a button is held. Kurogane
//! runs it as its target and its source from the host's pointer calls. The
//! OS's drag loop does the same for a windowed browser. The pointer's moves and
//! its release drive the drag in place of mouse events. The drag stays inside
//! the page.

use std::cell::RefCell;
use std::collections::HashMap;

use tanso::*;
use tracing::debug;

use super::paint::PainterKey;

thread_local! {
    /// Drags under way in this thread's offscreen browsers. Only CEF's UI
    /// thread has any.
    static DRAGS: RefCell<HashMap<PainterKey, Drag>> = RefCell::new(HashMap::new());
}

/// Drag under way.
struct Drag {
    /// Writable copy of the page's drag data.
    data: DragData,
    allowed: DragOperationsMask,
    /// Operation the page last accepted.
    operation: DragOperationsMask,
    /// Whether the pointer is over the view and the drag has entered it.
    inside: bool,
    /// View size in DIPs: a move or release outside it leaves the drag.
    width: i32,
    height: i32,
    /// Pointer's last event where a cancel ends the drag.
    last: MouseEvent,
}

impl Drag {
    /// Returns whether `event` lies inside the view the drag started in.
    fn contains(&self, event: &MouseEvent) -> bool {
        event.x >= 0 && event.y >= 0 && event.x < self.width && event.y < self.height
    }
}

/// Starts the drag of `data` the page of the browser of `key` began. The drag
/// enters at `event` once CEF's StartDragging returns. A drag whose button was
/// released before CEF asked (`held` false) ends there without a drop. Returns
/// whether Kurogane runs it.
pub(crate) fn start(
    key: PainterKey,
    browser: &Browser,
    data: &DragData,
    allowed: DragOperationsMask,
    event: MouseEvent,
    held: bool,
    view: (i32, i32),
) -> bool {
    let Some(data) = data.copy() else {
        return false;
    };
    let drag = Drag {
        data,
        allowed,
        operation: DragOperationsMask::NONE,
        inside: false,
        width: view.0,
        height: view.1,
        last: event,
    };
    DRAGS.with_borrow_mut(|drags| drags.insert(key, drag));
    // CEF holds the drag data's lock through StartDragging
    let mut task = EnterTask::new(browser.clone(), key, event, held);
    if !crate::pump::post_ui(&mut task) {
        debug!("CEF refused to start an offscreen browser's drag");
        forget(key);
        return false;
    }
    true
}

/// Notes `operation` as the one the page accepts for the drag of `key`.
pub(crate) fn accept(key: PainterKey, operation: DragOperationsMask) {
    DRAGS.with_borrow_mut(|drags| {
        if let Some(drag) = drags.get_mut(&key) {
            drag.operation = operation;
        }
    });
}

/// Moves the drag of `key` to `event` or out of the view when `leave`. Returns
/// whether a drag took the move.
pub(crate) fn moved(key: PainterKey, host: &BrowserHost, event: &MouseEvent, leave: bool) -> bool {
    // Copied out of the storage since CEF's calls may reach it again
    let state = DRAGS.with_borrow(|drags| {
        drags.get(&key).map(|drag| {
            (
                drag.data.clone(),
                drag.allowed,
                drag.inside,
                drag.contains(event),
            )
        })
    });
    let Some((mut data, allowed, inside, over)) = state else {
        return false;
    };
    let enter = !leave && over;
    match (enter, inside) {
        (true, false) => host.drag_target_drag_enter(&mut data, event, allowed),
        (true, true) => host.drag_target_drag_over(event, allowed),
        (false, true) => host.drag_target_drag_leave(),
        (false, false) => {}
    }
    DRAGS.with_borrow_mut(|drags| {
        if let Some(drag) = drags.get_mut(&key) {
            drag.inside = enter;
            drag.last = *event;
        }
    });
    true
}

/// Drops the drag of `key` at `event` and ends it. The drop goes nowhere when
/// the pointer is out of the view. Returns whether a drag took the release.
pub(crate) fn released(key: PainterKey, host: &BrowserHost, event: &MouseEvent) -> bool {
    let Some(drag) = DRAGS.with_borrow_mut(|drags| drags.remove(&key)) else {
        return false;
    };
    let inside = drag.inside && drag.contains(event);
    let operation = if inside {
        host.drag_target_drop(event);
        drag.operation
    } else {
        if drag.inside {
            host.drag_target_drag_leave();
        }
        DragOperationsMask::NONE
    };
    end(host, event, operation);
    true
}

/// Ends the drag of `key` without a drop at the pointer's last place. An OS's
/// drag loop ends a windowed browser's drag the same way on Escape. Returns
/// whether a drag was under way.
pub(crate) fn cancel(key: PainterKey, host: &BrowserHost) -> bool {
    let Some(drag) = DRAGS.with_borrow_mut(|drags| drags.remove(&key)) else {
        return false;
    };
    if drag.inside {
        host.drag_target_drag_leave();
    }
    end(host, &drag.last, DragOperationsMask::NONE);
    true
}

/// Tells the page's drag source that its drag ended with `operation` at `event`.
fn end(host: &BrowserHost, event: &MouseEvent, operation: DragOperationsMask) {
    host.drag_source_ended_at(event.x, event.y, operation);
    host.drag_source_system_drag_ended();
}

/// Forgets the drag of the closed browser of `key`.
pub(crate) fn forget(key: PainterKey) {
    // Dropped outside the borrow
    let drag = DRAGS.with_borrow_mut(|drags| drags.remove(&key));
    drop(drag);
}

// Enters a drag the page started once CEF's StartDragging returns; ends it
// instead when its button went up first and no release is left to end it
wrap_task! {
    struct EnterTask {
        browser: Browser,
        key: PainterKey,
        event: MouseEvent,
        held: bool,
    }

    impl Task {
        fn execute(&self) {
            if let Some(host) = self.browser.host() {
                if self.held {
                    moved(self.key, &host, &self.event, false);
                } else {
                    cancel(self.key, &host);
                }
            }
        }
    }
}
