//! Vite production build served over `app://`.
//!
//! The page loads its module script and stylesheet from the custom scheme as
//! CORS requests. It runs from the frontend's build in `frontend/dist`.

use kurogane::App;

fn main() {
    kurogane_suite::logging();
    App::new("scenarios/files-cors/frontend/dist").run_or_exit();
}
