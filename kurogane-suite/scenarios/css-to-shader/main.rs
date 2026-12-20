//! HTML drawn into a canvas and post-processed by shaders.
//!
//! The application turns on Chromium's HTML-in-Canvas feature. The page runs
//! its live DOM scene through a chain of WebGL fragment shaders on every
//! frame. The scene stays interactive under the effect.

use kurogane::App;

fn main() {
    kurogane_suite::logging();
    App::new("scenarios/css-to-shader/frontend")
        .chromium_flag_with_value("enable-blink-features", "CanvasDrawElement")
        .run_or_exit();
}
