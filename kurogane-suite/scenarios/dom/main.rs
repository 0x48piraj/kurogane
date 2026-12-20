//! Animated DOM elements that show where DOM animation stops scaling.
//!
//! The page moves its boxes on every animation frame and shows the frame
//! rate. It is not a benchmark.

use kurogane::App;

fn main() {
    kurogane_suite::logging();
    App::new("scenarios/dom/frontend").run_or_exit();
}
