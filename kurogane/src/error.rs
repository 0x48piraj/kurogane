use std::fmt::{Display, Formatter};
use std::path::PathBuf;

use crate::capability::FsConfigError;

/// Why the application fails to start or to open a window or a browser.
#[derive(Debug)]
#[non_exhaustive]
pub enum RuntimeError {
    /// The frontend path given to [`App::new`](crate::App::new) exists but is
    /// not a directory.
    InvalidAssetRoot(PathBuf),
    /// The frontend URL could not be parsed; `source` says why.
    InvalidFrontendUrl {
        url: String,
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// The frontend directory given to [`App::new`](crate::App::new) does not
    /// exist.
    AssetRootMissing(PathBuf),
    /// The frontend directory exists but has no `index.html` to serve (there
    /// is none, a directory by that name or a link out of the directory).
    EntrypointMissing(PathBuf),
    /// The frontend directory at `path` cannot be read; `source` says why.
    AssetRootUnavailable {
        path: PathBuf,
        source: std::io::Error,
    },

    /// Chromium refused to start after Kurogane found its runtime; its log
    /// names the cause.
    CefInitializeFailed {
        /// CEF's exit code as a `cef_resultcode_t` value.
        code: i32,
    },
    /// No Chromium runtime beside the executable, no `CEF_PATH` and nothing
    /// installed at `expected`. `expected` is `None` for a user without a
    /// local data directory.
    CefNotInstalled { expected: Option<PathBuf> },
    /// `CEF_PATH` names a directory that does not exist; no other runtime
    /// runs in its place.
    CefPathMissing(PathBuf),
    /// The Chromium runtime at `path` from `location` is CEF commit `found`
    /// and not the build the application was built against (`expected`).
    CefVersionMismatch {
        path: PathBuf,
        location: CefLocation,
        found: String,
        expected: String,
    },
    /// The Chromium runtime at `path` from `location` cannot be used;
    /// `source` says why.
    InvalidCefRuntime {
        path: PathBuf,
        location: CefLocation,
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    /// The path to the running executable could not be determined.
    ExecutableUnavailable(std::io::Error),

    /// The macOS application bundle the executable belongs to has no single
    /// helper app to start Chromium's processes from; `source` says what it
    /// holds.
    BundleHelperUnavailable {
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    /// The profile directory at `path` cannot be created; `source` says why.
    CacheUnavailable {
        path: PathBuf,
        source: std::io::Error,
    },

    /// CEF created no browser.
    BrowserCreationFailed,
    /// CEF created no window.
    WindowCreationFailed,

    /// [`AppInstance::create_window`](crate::AppInstance::create_window) was
    /// given options no window can have; the variant names the problem.
    InvalidWindowOptions(&'static str),

    /// A window was asked for under `name`
    /// ([`WindowOptions::name`](crate::WindowOptions::name)). The open
    /// window `window` holds that name. The name is free once that window's
    /// close is reported ([`App::on_window_closing`](crate::App::on_window_closing)).
    WindowNameTaken {
        name: String,
        window: crate::window_registry::WindowId,
    },

    /// The application is ending and no browser may open after
    /// [`AppHandle::shutdown`](crate::AppHandle::shutdown), a forced
    /// [`AppHandle::close_all_browsers`](crate::AppHandle::close_all_browsers) or
    /// [`AppInstance::shutdown`](crate::AppInstance::shutdown) has begun.
    ShuttingDown,

    /// The window given to
    /// [`AppInstance::create_child_browser`](crate::AppInstance::create_child_browser)
    /// cannot parent a browser. CEF embeds only in a Win32 window, an AppKit
    /// view or an X11 window. A Wayland surface is not one of them.
    UnsupportedParentWindow,

    /// The X11 window given to
    /// [`AppInstance::create_child_browser`](crate::AppInstance::create_child_browser)
    /// has another visual than its screen's default. Chromium shows no page
    /// in such a window and reports nothing. A toolkit that draws with
    /// OpenGL picks a visual of its own unless told otherwise.
    UnsupportedParentVisual,

    /// [`AppInstance::create_offscreen_browser`](crate::AppInstance::create_offscreen_browser)
    /// was called in an application started without
    /// [`App::offscreen`](crate::App::offscreen).
    OffscreenNotEnabled,

    /// [`AppInstance::create_offscreen_browser`](crate::AppInstance::create_offscreen_browser)
    /// was given options no offscreen browser can have; the variant names the
    /// problem.
    InvalidOffscreenOptions(&'static str),

    /// [`FrameSink::gpu_frames`](crate::FrameSink::gpu_frames) was
    /// asked of an application started without
    /// [`App::gpu_frames`](crate::App::gpu_frames).
    #[cfg(feature = "gpu-frames")]
    GpuFramesNotEnabled,

    /// The frame ring cannot run on this machine for the reason it holds.
    #[cfg(feature = "gpu-frames")]
    GpuFramesUnavailable(crate::GpuFramesError),

    /// The requested sandbox is not supported on this platform or layout.
    SandboxUnsupported { reason: String },

    /// The requested sandbox is supported but not usable on this machine.
    SandboxUnavailable { reason: String },

    /// The [`App`](crate::App) builder was misconfigured. Every problem is
    /// listed; nothing was started.
    InvalidConfiguration(Vec<ConfigError>),

    /// The filesystem configuration passed to
    /// [`App::filesystem`](crate::App::filesystem) was rejected; nothing was
    /// started.
    InvalidFilesystem(FsConfigError),
}

/// Where the application found its Chromium runtime. The variants are in the
/// order it looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CefLocation {
    /// Application's bundle. It runs its own runtime and no other.
    Bundle,
    /// Executable's directory. It is looked at before `CEF_PATH` and the
    /// installation.
    BesideExecutable,
    /// Directory `CEF_PATH` names. It is looked at before the installation.
    CefPath,
    /// Shared installation of the CEF version the application was built
    /// against.
    Installed,
}

impl CefLocation {
    /// Returns what makes a runtime found here usable.
    fn remedy(self) -> &'static str {
        match self {
            Self::Bundle => "Reinstall the application.",
            Self::BesideExecutable => concat!(
                "A runtime beside the executable comes before CEF_PATH and the installation. ",
                "Remove it, or replace it with the CEF this application was built against."
            ),
            Self::CefPath => concat!(
                "Point CEF_PATH at the CEF this application was built against, or unset it ",
                "to run the installed one (`kurogane install`)."
            ),
            Self::Installed => "Remove it, then reinstall it with `kurogane install`.",
        }
    }
}

impl Display for CefLocation {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Bundle => "the bundle",
            Self::BesideExecutable => "beside the executable",
            Self::CefPath => "CEF_PATH",
            Self::Installed => "the shared installation",
        })
    }
}

impl Display for RuntimeError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            RuntimeError::InvalidAssetRoot(path) => write!(
                f,
                concat!(
                    "Invalid frontend directory:\n\n",
                    "  {}\n\n",
                    "The path exists but is not a directory.\n\n",
                    "Ensure you pass a directory containing your frontend build (with index.html)."
                ),
                path.display()
            ),

            RuntimeError::InvalidFrontendUrl { url, .. } => write!(
                f,
                concat!(
                    "Invalid URL:\n\n",
                    "  {}\n\n",
                    "Use a fully qualified URL such as:\n\n",
                    "  http://localhost:3000\n",
                    "  https://example.com"
                ),
                url
            ),

            RuntimeError::AssetRootMissing(path) => write!(
                f,
                concat!(
                    "Frontend directory does not exist:\n\n",
                    "  {}\n\n",
                    "Possible fixes:\n",
                    "  - Make sure your app is using App::new(\"your-frontend-directory\")\n",
                    "  - Use a dev server URL: App::url(\"http://your-dev-server\")\n\n",
                    "Make sure your frontend build exists and contains index.html."
                ),
                path.display()
            ),

            RuntimeError::EntrypointMissing(path) => write!(
                f,
                concat!(
                    "Frontend directory has no index.html:\n\n",
                    "  {}\n\n",
                    "Build your frontend into this directory, or pass the directory ",
                    "that holds its index.html to App::new."
                ),
                path.display()
            ),

            RuntimeError::AssetRootUnavailable { path, .. } => write!(
                f,
                concat!(
                    "Unable to access the frontend:\n\n",
                    "  {}\n\n",
                    "Check filesystem permissions and ensure the path is accessible."
                ),
                path.display(),
            ),

            RuntimeError::CefInitializeFailed { code } => write!(
                f,
                concat!(
                    "Chromium failed to start (exit code {}).\n\n",
                    "Chromium's log on the application's error output names the cause, ",
                    "such as no display to open a window on."
                ),
                code
            ),

            RuntimeError::CefNotInstalled { expected } => {
                f.write_str(concat!(
                    "No Chromium runtime was found: none is beside the executable, ",
                    "CEF_PATH names none and the CEF version the application was ",
                    "built against is not installed"
                ))?;
                match expected {
                    Some(path) => write!(f, " at\n\n  {}\n\n", path.display())?,
                    None => f.write_str(", as this user has no local data directory.\n\n")?,
                }
                f.write_str(concat!(
                    "Install it with:\n\n",
                    "  kurogane install\n\n",
                    "or start the application with `kurogane run`, which installs it ",
                    "when it is missing."
                ))
            }

            RuntimeError::CefPathMissing(path) => write!(
                f,
                concat!(
                    "CEF_PATH names a Chromium runtime that does not exist:\n\n",
                    "  {}\n\n",
                    "Point CEF_PATH at a CEF distribution, or unset it to run the ",
                    "installed one (`kurogane install`)."
                ),
                path.display()
            ),

            RuntimeError::CefVersionMismatch {
                path,
                location,
                found,
                expected,
            } => write!(
                f,
                concat!(
                    "The Chromium runtime from {}, at\n\n",
                    "  {}\n\n",
                    "is CEF commit {}, not the CEF {} this application was built ",
                    "against.\n\n",
                    "{}"
                ),
                location,
                path.display(),
                found,
                expected,
                location.remedy()
            ),

            RuntimeError::InvalidCefRuntime { path, location, .. } => write!(
                f,
                concat!(
                    "The Chromium runtime from {}, at\n\n",
                    "  {}\n\n",
                    "cannot be used.\n\n",
                    "{}"
                ),
                location,
                path.display(),
                location.remedy()
            ),

            RuntimeError::BundleHelperUnavailable { source } => write!(
                f,
                concat!(
                    "The application bundle cannot start Chromium's processes:

",
                    "  {}

",
                    "Reinstall the application."
                ),
                source
            ),

            RuntimeError::ExecutableUnavailable(_) => write!(
                f,
                concat!(
                    "Unable to locate the running executable.\n\n",
                    "Kurogane finds its Chromium runtime and profile cache from the executable's path."
                )
            ),

            RuntimeError::CacheUnavailable { path, .. } => write!(
                f,
                concat!(
                    "Unable to create the profile directory:\n\n",
                    "  {}\n\n",
                    "Check filesystem permissions or free up disk space."
                ),
                path.display(),
            ),

            RuntimeError::BrowserCreationFailed => write!(
                f,
                concat!(
                    "Failed to create browser.\n\n",
                    "This usually indicates a Chromium internal error."
                )
            ),

            RuntimeError::WindowCreationFailed => write!(
                f,
                concat!(
                    "Failed to create window.\n\n",
                    "This usually indicates a Chromium internal error."
                )
            ),

            RuntimeError::InvalidWindowOptions(problem) => {
                write!(f, "Invalid window options: {problem}.")
            }

            RuntimeError::OffscreenNotEnabled => write!(
                f,
                "Offscreen browsers need App::offscreen, called before the application starts."
            ),

            RuntimeError::InvalidOffscreenOptions(problem) => {
                write!(f, "Invalid offscreen options: {problem}.")
            }

            #[cfg(feature = "gpu-frames")]
            RuntimeError::GpuFramesNotEnabled => write!(
                f,
                "GPU frames need App::gpu_frames, called before the application starts."
            ),

            #[cfg(feature = "gpu-frames")]
            RuntimeError::GpuFramesUnavailable(_) => {
                write!(f, "GPU frames are unavailable on this machine.")
            }

            RuntimeError::WindowNameTaken { name, window } => write!(
                f,
                "The window named {name:?} is still open (window {}); the name is free once it closes.",
                window.as_u32()
            ),

            RuntimeError::ShuttingDown => write!(
                f,
                "The application is shutting down and opens no browser any more."
            ),

            RuntimeError::UnsupportedParentWindow => write!(
                f,
                concat!(
                    "The window cannot host a Chromium browser.\n\n",
                    "CEF embeds a browser in a Win32 window, an AppKit view or an X11 window. ",
                    "On Linux, ask winit for X11 (with_x11()); a Wayland session runs it under XWayland."
                )
            ),

            RuntimeError::UnsupportedParentVisual => write!(
                f,
                concat!(
                    "The window's X visual is not its screen's default. Chromium shows no page in it.\n\n",
                    "Create the window with the screen's default visual. GTK 3 takes it through ",
                    "gtk_widget_set_visual, SDL through the SDL_VIDEO_X11_VISUALID hint."
                )
            ),

            RuntimeError::SandboxUnsupported { reason } => write!(
                f,
                concat!(
                    "Chromium sandbox is not supported here.\n\n",
                    "Reason:\n",
                    "  {}\n\n",
                    "Use SandboxMode::Disabled (the default) in this environment."
                ),
                reason
            ),

            RuntimeError::SandboxUnavailable { reason } => {
                write!(f, "Chromium sandbox is unavailable.\n\n{}", reason)
            }

            RuntimeError::InvalidConfiguration(problems) => {
                f.write_str("Invalid application configuration:\n\n")?;
                for problem in problems {
                    writeln!(f, "  - {problem}")?;
                }
                f.write_str("\nNothing was started. Fix the builder calls above.")
            }

            RuntimeError::InvalidFilesystem(_) => {
                f.write_str("Invalid filesystem configuration. Nothing was started.")
            }
        }
    }
}

/// `Display` names the failure and `source()` holds its cause. A report that
/// walks the chain ([`App::run_or_exit`](crate::App::run_or_exit) does)
/// shows each cause once.
impl std::error::Error for RuntimeError {
    /// Returns the underlying error that caused this runtime error when there
    /// is one.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RuntimeError::AssetRootUnavailable { source, .. }
            | RuntimeError::CacheUnavailable { source, .. } => Some(source),

            RuntimeError::ExecutableUnavailable(source) => Some(source),

            RuntimeError::InvalidFrontendUrl { source, .. }
            | RuntimeError::InvalidCefRuntime { source, .. }
            | RuntimeError::BundleHelperUnavailable { source } => Some(&**source),

            RuntimeError::InvalidFilesystem(error) => Some(error),

            #[cfg(feature = "gpu-frames")]
            RuntimeError::GpuFramesUnavailable(error) => Some(error),

            #[cfg(feature = "gpu-frames")]
            RuntimeError::GpuFramesNotEnabled => None,

            RuntimeError::InvalidAssetRoot(_)
            | RuntimeError::AssetRootMissing(_)
            | RuntimeError::EntrypointMissing(_)
            | RuntimeError::CefInitializeFailed { .. }
            | RuntimeError::CefNotInstalled { .. }
            | RuntimeError::CefPathMissing(_)
            | RuntimeError::CefVersionMismatch { .. }
            | RuntimeError::BrowserCreationFailed
            | RuntimeError::WindowCreationFailed
            | RuntimeError::InvalidWindowOptions(_)
            | RuntimeError::WindowNameTaken { .. }
            | RuntimeError::ShuttingDown
            | RuntimeError::UnsupportedParentWindow
            | RuntimeError::UnsupportedParentVisual
            | RuntimeError::OffscreenNotEnabled
            | RuntimeError::InvalidOffscreenOptions(_)
            | RuntimeError::SandboxUnsupported { .. }
            | RuntimeError::SandboxUnavailable { .. }
            | RuntimeError::InvalidConfiguration(_) => None,
        }
    }
}

/// Why the [`App`](crate::App) builder configuration is invalid. `build()`,
/// `run()` and `start_embedded()` report each problem in
/// [`RuntimeError::InvalidConfiguration`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConfigError {
    /// Two handlers share a name. Commands, async and binary commands,
    /// streams and capability commands share one namespace.
    DuplicateHandler(String),
    /// A custom scheme name is invalid or reserved.
    InvalidScheme { name: String, reason: &'static str },
    /// Two custom schemes share a name.
    DuplicateScheme(String),
    /// An ACL rule and a native capability both claim a command.
    CapabilityCommand(String),
    /// An ACL rule names the opaque origin. It would match every frame
    /// without a host.
    OpaqueOrigin(String),
    /// [`App::run`](crate::App::run) was given a pump scheduler. A scheduler
    /// needs the application to drive CEF's message loop itself.
    SchedulerWithRunLoop,
    /// [`App::window`](crate::App::window) was given options no window can
    /// have; the variant names the problem.
    InvalidWindowOptions(&'static str),
    /// [`App::window`](crate::App::window) was given to an application
    /// started with [`App::start_embedded`](crate::App::start_embedded).
    /// Such an application has no start window.
    WindowWhenEmbedded,
    /// [`App::window_class`](crate::App::window_class) was given a class no
    /// window manager can take; the variant names the problem.
    InvalidWindowClass(&'static str),
    /// [`App::window_icon`](crate::App::window_icon) was given bytes that
    /// are not a PNG.
    InvalidWindowIcon,
    /// [`App::profile_dir`](crate::App::profile_dir) was given a directory
    /// no profile can be in; the variant names the problem.
    InvalidProfileDir(&'static str),
}

impl Display for ConfigError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::DuplicateHandler(name) => {
                write!(f, "handler '{name}' is registered twice")
            }
            ConfigError::InvalidScheme { name, reason } => {
                write!(f, "invalid custom scheme '{name}': {reason}")
            }
            ConfigError::DuplicateScheme(name) => {
                write!(f, "custom scheme '{name}' is registered twice")
            }
            ConfigError::CapabilityCommand(name) => write!(
                f,
                "'{name}' is authorized by a native capability: grant access with \
                 Filesystem::grant, not App::permit"
            ),
            ConfigError::OpaqueOrigin(name) => write!(
                f,
                "the rule for '{name}' names the opaque origin, which matches every frame without a host"
            ),
            ConfigError::SchedulerWithRunLoop => f.write_str(
                "App::scheduler is for an application that pumps CEF from its own loop: \
                 start it with App::start or App::start_embedded, not App::run",
            ),
            ConfigError::InvalidWindowOptions(problem) => {
                write!(f, "App::window: {problem}")
            }
            ConfigError::WindowWhenEmbedded => f.write_str(
                "App::window describes the start window, which an application started \
                 with App::start_embedded does not have",
            ),
            ConfigError::InvalidWindowClass(problem) => {
                write!(f, "App::window_class: {problem}")
            }
            ConfigError::InvalidWindowIcon => {
                f.write_str("App::window_icon takes a PNG, and these bytes are not one")
            }
            ConfigError::InvalidProfileDir(problem) => {
                write!(f, "App::profile_dir: {problem}")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn a_cause_is_reported_once() {
        let denied = || std::io::Error::new(std::io::ErrorKind::PermissionDenied, "no entry");
        let errors = [
            RuntimeError::AssetRootUnavailable {
                path: "web".into(),
                source: denied(),
            },
            RuntimeError::ExecutableUnavailable(denied()),
            RuntimeError::CacheUnavailable {
                path: "cache".into(),
                source: denied(),
            },
            RuntimeError::InvalidCefRuntime {
                path: "cef".into(),
                location: CefLocation::Bundle,
                source: Box::new(denied()),
            },
            RuntimeError::InvalidFrontendUrl {
                url: "not a url".into(),
                source: Box::new(denied()),
            },
            #[cfg(feature = "gpu-frames")]
            RuntimeError::GpuFramesUnavailable(crate::GpuFramesError::failed("no entry")),
        ];
        for error in errors {
            assert!(!error.to_string().contains("no entry"), "{error}");
            assert_eq!(
                error.source().map(ToString::to_string).as_deref(),
                Some("no entry"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_runtime_s_fix_follows_where_it_was_found() {
        let mismatch = |location| {
            RuntimeError::CefVersionMismatch {
                path: "cef".into(),
                location,
                found: "a03e714".into(),
                expected: "156.0.35".into(),
            }
            .to_string()
        };

        assert!(mismatch(CefLocation::Bundle).contains("Reinstall the application"));
        let beside = mismatch(CefLocation::BesideExecutable);
        assert!(beside.contains("Remove it") && !beside.contains("kurogane install"));
        assert!(mismatch(CefLocation::CefPath).contains("Point CEF_PATH at"));
        assert!(mismatch(CefLocation::Installed).contains("kurogane install"));
    }
}
