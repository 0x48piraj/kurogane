//! Page that runs a WebAssembly module.
//!
//! The module in `frontend/demo.rs` bounces squares around a canvas on every
//! animation frame. The page shows the frame rate.

use kurogane::App;

fn main() {
    kurogane_suite::logging();
    App::new("scenarios/wasm/frontend").run_or_exit();
}
