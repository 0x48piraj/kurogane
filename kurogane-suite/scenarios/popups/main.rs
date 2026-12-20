//! Many popups at once with Chromium's popup blocker off.
//!
//! The page opens one popup, a batch or a count typed into it. It puts window
//! creation and the popup lifecycle under load.

fn main() {
    kurogane_suite::logging();
    println!("Popups torture test starting...");

    kurogane::App::new("scenarios/popups/frontend")
        .chromium_flag("disable-popup-blocking")
        .run_or_exit();
}
