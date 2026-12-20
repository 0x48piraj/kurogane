//! Build-time setup for Kurogane applications.
//!
//! An application lists `kurogane-build` among its build dependencies and
//! calls [`build`] from the `main` of its `build.rs`.

/// Prepares the package's executables for Chromium on the target platform.
///
/// Windows MSVC builds get the application manifest CEF's own executables
/// carry; [`tanso_build::embed_windows_manifest`] embeds it. Without it
/// Windows tells Chromium it runs on Windows 8. Elsewhere it does nothing.
///
/// # Panics
///
/// For a call outside a build script (Cargo sets no `OUT_DIR` there) or a
/// manifest that cannot be written to `OUT_DIR`.
pub fn build() {
    tanso_build::embed_windows_manifest();
}
