//! Chromium's GPU report at `chrome://gpu`.
//!
//! It shows the GPU Chromium uses, its driver and the status of each graphics
//! feature.

use kurogane::App;

fn main() {
    kurogane_suite::logging();
    App::url("chrome://gpu").run_or_exit();
}
