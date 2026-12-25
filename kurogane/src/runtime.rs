use tanso::{args::Args, sys::cef_window_handle_t, *};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::acl::Origin;
use crate::before_unload;
use crate::cef_app::KuroganeApp;
use crate::client::{KuroganeClient, Surface};
use crate::close_request;
use crate::error::{CefLocation, RuntimeError};
use crate::hooks::Hooks;
use crate::browser_registry::{BrowserId, BrowserMetadata, BrowserType};
use crate::registry::Registry;
use crate::window_registry::{WindowId, WindowMetadata};
use crate::window::{Opening, WindowIdentity, open_browser_window};
use kurogane_layout::{bundle_cef_root, validate_cef_runtime, profile_dir};
use crate::ipc::IpcRouter;
use crate::ipc::envelope::{PAYLOAD_BINARY, PAYLOAD_JSON};
use crate::ipc::transport::message::RendererSandbox;
use crate::spec::{RuntimeMode, RuntimeSpec, SandboxMode};
use tracing::{debug, warn};

struct RuntimeLayout {
    cef_root: std::path::PathBuf,
    /// Profile CEF keeps (`cache_path` and `root_cache_path`).
    profile_dir: std::path::PathBuf,
    /// Executable CEF starts helper processes from when it is named.
    subprocess: Option<std::path::PathBuf>,
}

/// Returns the runtime's layout around the CEF it loaded. The profile is
/// `chosen` (App::profile_dir) or the one Kurogane names from `profile_id`
/// or the executable.
fn resolve_layout(
    cef_root: std::path::PathBuf,
    profile_id: Option<String>,
    chosen: Option<std::path::PathBuf>,
) -> Result<RuntimeLayout, RuntimeError> {
    debug!("Resolving runtime layout");

    let exe = std::env::current_exe().map_err(RuntimeError::ExecutableUnavailable)?;

    let profile_dir = chosen.unwrap_or_else(|| profile_dir(&profile_name(profile_id, &exe)));
    debug!("Profile dir: {}", profile_dir.display());

    std::fs::create_dir_all(&profile_dir).map_err(|e| RuntimeError::CacheUnavailable {
        path: profile_dir.clone(),
        source: e,
    })?;

    debug!("CEF root: {}", cef_root.display());

    Ok(RuntimeLayout {
        cef_root,
        profile_dir,
        subprocess: subprocess_path(&exe)?,
    })
}

/// Returns the name of the application's profile.
///
/// The name is the identity given to [`App::profile_id`](crate::App::profile_id)
/// or else the executable's. `kurogane run`, bundles and the sandbox bootstrap
/// all share the executable's name; it survives the application moving or
/// being updated. CEF runs one instance per profile. The name also decides which
/// launches hand over to a running instance. Debug builds keep a profile of
/// their own; a development run never hands its launch to an installed copy.
fn profile_name(profile_id: Option<String>, exe: &std::path::Path) -> String {
    let id = profile_id
        .or_else(|| {
            exe.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "kurogane-app".to_owned());

    if cfg!(debug_assertions) {
        format!("{id}-dev")
    } else {
        id
    }
}

/// Finds the application's CEF. A bundle runs its own CEF and no other.
/// Otherwise tanso finds one beside the executable, in `CEF_PATH` or in the
/// shared installation of the CEF version it was built against.
fn locate_cef() -> Result<(std::path::PathBuf, CefLocation), RuntimeError> {
    if let Some(root) = bundle_cef_root().map_err(RuntimeError::ExecutableUnavailable)? {
        return Ok((root, CefLocation::Bundle));
    }

    let found = sys::find_cef_dir().map_err(cef_not_found)?;
    let location = match found.found_in {
        sys::FoundIn::AppBundle => CefLocation::Bundle,
        sys::FoundIn::BesideExecutable => CefLocation::BesideExecutable,
        sys::FoundIn::CefPath => CefLocation::CefPath,
        sys::FoundIn::Installed => CefLocation::Installed,
    };

    Ok((found.path, location))
}

/// Loads libcef from the runtime the application resolves before any other
/// call into CEF. The macOS executables `kurogane bundle` builds link their
/// framework at launch; loading takes it as it is. On macOS `init_ns_app`
/// loads it after a sandboxed helper enters its sandbox. Returns the
/// runtime's canonical directory.
pub(crate) fn load_libcef() -> Result<std::path::PathBuf, RuntimeError> {
    let (root, location) = locate_cef()?;
    let invalid =
        |source: Box<dyn std::error::Error + Send + Sync>| RuntimeError::InvalidCefRuntime {
            path: root.clone(),
            location,
            source,
        };
    validate_cef_runtime(&root).map_err(|e| invalid(Box::new(e)))?;
    // Its own DLLs load from its directory; that takes an absolute path
    let libcef =
        std::path::absolute(root.join(sys::LIBCEF_FILE)).map_err(|e| invalid(Box::new(e)))?;

    // SAFETY: no call into CEF precedes this one
    unsafe { sys::load_libcef(&libcef) }.map_err(|e| match e {
        sys::LoadError::VersionMismatch {
            path,
            found,
            expected,
        } => RuntimeError::CefVersionMismatch {
            path,
            location,
            found,
            expected,
        },
        other => invalid(Box::new(other)),
    })?;
    debug!("Loaded {} from {location}", libcef.display());

    root.canonicalize().map_err(|e| invalid(Box::new(e)))
}

/// Maps a failure to find the Chromium runtime onto what the user can act on.
fn cef_not_found(error: sys::FindError) -> RuntimeError {
    match error {
        sys::FindError::CurrentExe(source) => RuntimeError::ExecutableUnavailable(source),
        sys::FindError::CefPathMissing(path) => RuntimeError::CefPathMissing(path),
        sys::FindError::NotInstalled { installed } => RuntimeError::CefNotInstalled {
            expected: installed,
        },
    }
}

/// Returns the executable CEF should start helper processes from.
///
/// Windows names none. CEF reads any value there as "the helpers are a
/// separate executable". Its Windows sandbox does not support that and CEF
/// turns the sandbox off without saying so. Helpers relaunch this executable
/// either way. That is what the setting would have named.
#[cfg(target_os = "windows")]
fn subprocess_path(_exe: &std::path::Path) -> Result<Option<std::path::PathBuf>, RuntimeError> {
    Ok(None)
}

/// Returns the executable CEF should start helper processes from.
#[cfg(target_os = "linux")]
fn subprocess_path(exe: &std::path::Path) -> Result<Option<std::path::PathBuf>, RuntimeError> {
    Ok(Some(exe.to_path_buf()))
}

/// Returns the executable CEF should start helper processes from (the
/// bundle's helper app or this executable when running unbundled). A bundle
/// without one helper app is an error; Chromium would look for the
/// renderer's beside the bundle and start none.
#[cfg(target_os = "macos")]
fn subprocess_path(exe: &std::path::Path) -> Result<Option<std::path::PathBuf>, RuntimeError> {
    let helper = kurogane_layout::bundled_helper_path_for(exe).map_err(|source| {
        RuntimeError::BundleHelperUnavailable {
            source: Box::new(source),
        }
    })?;

    Ok(Some(helper.unwrap_or_else(|| exe.to_path_buf())))
}

fn build_settings(
    layout: &RuntimeLayout,
    external_message_pump: bool,
    sandbox: SandboxMode,
    offscreen: bool,
) -> Settings {
    // A persistent profile instead of CEF's default incognito mode enables
    // cookies, storage APIs and service workers
    let mut settings = Settings {
        external_message_pump: external_message_pump.into(),
        cache_path: cef_path(&layout.profile_dir),
        root_cache_path: cef_path(&layout.profile_dir),
        // Off so CEF starts each run without the last session's windows.
        // Chrome keeps session cookies only by restoring those; they are
        // stale after an unclean exit
        persist_session_cookies: 0,
        no_sandbox: crate::sandbox::cef_no_sandbox(sandbox),
        windowless_rendering_enabled: offscreen.into(),
        ..Default::default()
    };

    if let Some(subprocess) = &layout.subprocess {
        debug!("Browser subprocess path: {}", subprocess.display());
        settings.browser_subprocess_path = cef_path(subprocess);
    }

    // CEF resolves resources, locales and V8 snapshots from the framework bundle
    #[cfg(target_os = "macos")]
    {
        let framework = layout
            .cef_root
            .join("Chromium Embedded Framework.framework");
        settings.framework_dir_path = cef_path(&framework);
    }

    #[cfg(not(target_os = "macos"))]
    {
        settings.resources_dir_path = cef_path(&layout.cef_root);
        settings.locales_dir_path = cef_path(&layout.cef_root.join("locales"));
    }

    settings
}

fn cef_path(path: &std::path::Path) -> CefString {
    CefString::from(path.to_string_lossy().as_ref())
}

/// Returns whether this process is Chromium's browser process rather than
/// one of its helper processes (renderer, GPU or utility) which run this same
/// binary again with a `--type=` argument.
///
/// Code before [`App::run`](crate::App::run) runs in every process. Use this
/// to guard one-time side effects:
///
/// ```no_run
/// if kurogane::is_browser_process() {
///     // Create files, print or open sockets once rather than once per helper
/// }
/// kurogane::App::new("content").run_or_exit();
/// ```
pub fn is_browser_process() -> bool {
    browser_process_from_args(std::env::args_os())
}

/// Returns whether `args` identify the browser process rather than a
/// subprocess.
fn browser_process_from_args<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    !args
        .into_iter()
        .any(|arg| arg.as_ref().to_string_lossy().starts_with("--type="))
}

fn execute_subprocesses(args: &Args, app: &mut App, sandbox_info: *mut u8) {
    debug!("Dispatching CEF process selection");

    // CEF internally determines process role here
    let exit_code = execute_process(args.as_main_args(), Some(app), sandbox_info);

    // This was a subprocess and should exit now
    if exit_code >= 0 {
        debug!(
            "CEF subprocess completed startup; exiting with code {}",
            exit_code
        );

        std::process::exit(exit_code);
    }
    debug!("Continuing as browser process");
}

/// Time within which a second signal is the first one again. `npm run` passes
/// on a Ctrl+C the terminal has already sent to the application.
const SAME_SIGNAL: Duration = Duration::from_millis(500);

/// Installs a Ctrl+C handler that closes every browser as closing the
/// windows by hand would. A page may cancel that. A second Ctrl+C ends the
/// application as [`AppHandle::shutdown`] does.
///
/// ctrlc keeps the handler until the process exits. The handler holds the
/// runtime weakly and keeps no application state alive once it has ended.
fn install_ctrlc_handler(app: &AppHandle) {
    let runtime = app.downgrade();
    // ctrlc runs the handler on its one "ctrl-c" thread one signal at a
    // time; a plain variable is enough
    let mut first: Option<Instant> = None;

    let installed = ctrlc::set_handler(move || {
        debug!("SIGINT received");

        let force = match first {
            Some(first) if first.elapsed() < SAME_SIGNAL => {
                debug!("Shutdown already in progress");
                return;
            }
            Some(_) => true,
            None => {
                first = Some(Instant::now());
                false
            }
        };
        debug!("Scheduling browser shutdown on UI thread, force={force}");

        // Unload handlers still run as for a window closed by hand; nothing
        // to close once the application has ended
        if let Some(app) = AppHandle::upgrade(&runtime) {
            app.request(Close::Everything { force });
        }
    });

    // A host that installed its own handler keeps it; the app still closes
    // normally but not on Ctrl+C
    if let Err(err) = installed {
        warn!("Ctrl+C will not close the app: {err}");
    }
}

/// Closes all browsers and then any remaining Views windows. UI thread only.
///
/// Shutdown completes from the last browser's `OnBeforeClose` callback. It
/// completes immediately without browsers or windows. A window whose browser
/// is still being created remains open for this purpose.
///
/// `force` uses `CloseBrowser(true)`. Without it a window the application
/// keeps ([`crate::close_request`]) leaves everything open. Unlinked Views
/// windows (those whose browser is not created yet or has closed) close
/// directly; linked windows close with their browser.
///
/// A forced close cannot be canceled. No browser can outlive shutdown.
/// Cancelable closes provide no equivalent signal from CEF.
fn close_all(app: &AppHandle, force: bool) {
    if force {
        app.services.ending.store(true, Ordering::Release);
    }
    let no_browsers = app.registry().browsers.is_empty();
    let no_windows = app.registry().windows.count() == 0;
    if no_browsers && no_windows {
        // No browser's close is coming to end the application
        app.all_browsers_closed();
        return;
    }

    // Every window is asked before anything closes; one that stays keeps the
    // application whole
    if !force {
        let mut windows = app.window_ids();
        windows.sort_by_key(WindowId::as_u32);
        if windows
            .into_iter()
            .any(|window| close_request::keeps(app, window, true))
        {
            return;
        }
    }

    // Close all browsers first; in Views mode this cascades to close their parent windows.
    // Embedded mode has no Views windows
    close_browsers(app, force);

    // Linked windows close with their browser. The guard ends with the
    // statement
    let unlinked = app.registry().windows.unlinked();
    close_windows(unlinked);
}

/// Closes the given Views windows. UI thread only.
///
/// Copy the windows before calling `Window::close` so the registry is not
/// held while the window delegate runs.
fn close_windows(windows: Vec<Window>) {
    for window in windows {
        window.close();
    }
}

/// Asks every live browser to close. UI thread only; [`AppHandle::request`]
/// brings it there.
///
/// A forced close of every open browser begins application shutdown like
/// [`AppHandle::shutdown`]. See [`close_all`].
fn close_browsers(app: &AppHandle, force: bool) {
    let browsers: Vec<(BrowserId, Browser)> = {
        let reg = app.registry();
        reg.browsers
            .iter()
            .map(|(id, s)| (*id, s.browser.clone()))
            .collect()
    };
    if force && !browsers.is_empty() {
        app.services.ending.store(true, Ordering::Release);
    }

    for (id, browser) in browsers {
        if !force && before_unload::asks_user(app, id) {
            debug!("browser cef_id={} is asking its user", browser.identifier());
            continue;
        }
        if let Some(host) = browser.host() {
            debug!("closing browser cef_id={}", browser.identifier());
            host.close_browser(force as i32);
        }
    }
}

/// What a close request closes.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Close {
    /// Every browser and then the windows `close_all` closes directly. The
    /// last `OnBeforeClose` ends the application; the request itself ends it
    /// when nothing is open.
    Everything { force: bool },
    /// Every browser; `force` skips the pages' unload handlers. With none
    /// open it closes as `Everything` does.
    Browsers { force: bool },
    /// Every Views window. Each asks its browser to close first.
    Windows,
    /// One browser. Its page may cancel the close.
    Browser(BrowserId),
}

wrap_task! {
    struct CloseTask {
        app: AppHandle,
        what: Close,
    }

    impl Task {
        fn execute(&self) {
            // CEF runs this on its UI thread; request acts at once after it
            // has checked again that CEF has not begun shutting down since
            self.app.request(self.what);
        }
    }
}

/// Closes `what`. UI thread only; [`AppHandle::request`] brings it there.
fn close(app: &AppHandle, what: Close) {
    match what {
        Close::Everything { force } => close_all(app, force),
        Close::Browsers { force } => {
            // No browser's close is coming to end the application
            if app.registry().browsers.is_empty() {
                close_all(app, force);
            } else {
                close_browsers(app, force);
            }
        }
        Close::Windows => {
            // The guard ends with the statement because Window::close runs
            // CanClose
            let windows = app.registry().windows.all();
            close_windows(windows);
        }
        Close::Browser(id) => {
            if before_unload::asks_user(app, id) {
                debug!("browser {} is asking its user", id.as_u32());
                return;
            }
            // The guard ends with the statement because CEF may close at once
            let browser = app.registry().browsers.get(id).map(|s| s.browser.clone());
            if let Some(host) = browser.and_then(|browser| browser.host()) {
                host.close_browser(0);
            }
        }
    }
}

/// What the running application shares between CEF's callbacks, tasks and
/// the application's handles. The handles hold it through an [`AppHandle`].
/// The Ctrl+C handler and the macOS `terminate:` override last as long as
/// the process. They hold it weakly; it goes with the last handle.
pub(crate) struct RuntimeServices {
    router: IpcRouter,
    registry: Mutex<Registry>,
    /// Thread that initialized CEF. It is CEF's UI thread because Kurogane
    /// never sets `multi_threaded_message_loop`.
    ui_thread: std::thread::ThreadId,
    /// Whether AppInstance::run is inside CEF's message loop (the only loop
    /// Kurogane may quit). Only the UI thread reads and writes it.
    in_run_loop: AtomicBool,
    /// Whether every browser has closed. The final `OnBeforeClose` sets it.
    ended: AtomicBool,
    /// Whether a mandatory end has begun.
    ending: AtomicBool,
    /// Whether AppInstance::shutdown has begun.
    cef_shut_down: AtomicBool,
    /// Whether the renderers run in Chromium's sandbox. That decides whether
    /// the browser copies their shared memory.
    renderer_sandbox: RendererSandbox,
    /// Application's hooks the spec holds; see [`crate::hooks`].
    hooks: Weak<Hooks>,
    /// What the system shows of every window Kurogane opens.
    identity: WindowIdentity,
    /// Whether CEF renders windowless browsers (App::offscreen).
    offscreen: bool,
    /// GPU of the frame rings (App::gpu_frames) found as the browser process
    /// started.
    #[cfg(feature = "gpu-frames")]
    gpu_adapter: Option<Result<crate::GpuAdapter, crate::GpuFramesError>>,
}

impl RuntimeServices {
    /// Services with nothing open on the UI thread `ui_thread`.
    fn new(
        router: IpcRouter,
        ui_thread: std::thread::ThreadId,
        renderer_sandbox: RendererSandbox,
        hooks: Weak<Hooks>,
        identity: WindowIdentity,
        offscreen: bool,
        #[cfg(feature = "gpu-frames")] gpu_adapter: Option<
            Result<crate::GpuAdapter, crate::GpuFramesError>,
        >,
    ) -> Self {
        Self {
            router,
            registry: Mutex::new(Registry::new()),
            ui_thread,
            in_run_loop: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            ending: AtomicBool::new(false),
            cef_shut_down: AtomicBool::new(false),
            renderer_sandbox,
            hooks,
            identity,
            offscreen,
            #[cfg(feature = "gpu-frames")]
            gpu_adapter,
        }
    }
}

/// A browser's place inside its parent window for
/// [`AppInstance::create_child_browser`] and [`BrowserHandle::set_bounds`].
/// It is a position and a size in that window's own coordinates; CEF applies
/// them unconverted. On Windows and X11 they are pixels from the top-left of
/// the client area. On macOS they are points in the parent `NSView`. Its
/// origin is its top-left corner when the view is flipped (winit's is) and
/// its bottom-left corner otherwise.
///
/// A window's place on the screen is a
/// [`WindowPlacement`](crate::WindowPlacement).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BrowserBounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Shared lifecycle handle for a running Kurogane application.
///
/// Obtain one with [`AppInstance::handle`]; clones share the application.
///
/// # Threads
///
/// Usable from any thread. Queries copy what is open under a short lock.
/// A broadcast sends to its subscribers on the calling thread; CEF allows
/// that for frames in the browser process. Closing and ending run on CEF's
/// UI thread. They run at once when called there and are posted there
/// otherwise.
///
/// Calls that would reach CEF do nothing once [`AppInstance::shutdown`] has
/// begun because CEF takes no call after it has shut down.
#[derive(Clone)]
pub struct AppHandle {
    services: Arc<RuntimeServices>,
}

// Send and Sync come from the fields; this stops compiling if a field of
// either handle is not both
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<AppHandle>();
    assert_send_sync::<BrowserHandle>();
};

impl AppHandle {
    /// Open browsers and windows.
    ///
    /// Only the UI thread changes them; any thread may read them. Copy out
    /// what is needed and let the guard go before any CEF call that can run
    /// Kurogane's callbacks (creating a browser or a window, adding a
    /// browser's view to a window or closing either). CEF may run those
    /// callbacks on this thread before the call returns. They take this lock
    /// again; that deadlocks or panics. No other Kurogane lock is taken
    /// while the guard is held.
    ///
    /// A poisoned lock is recovered rather than turned into another panic. A
    /// panic under the guard can come only from a debug line and never from
    /// the middle of a map update. The maps stay usable.
    pub(crate) fn registry(&self) -> MutexGuard<'_, Registry> {
        self.services
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// IPC router.
    pub(crate) fn router(&self) -> &IpcRouter {
        &self.services.router
    }

    /// Whether the renderers run in Chromium's sandbox.
    pub(crate) fn renderer_sandbox(&self) -> RendererSandbox {
        self.services.renderer_sandbox
    }

    /// What the system shows of every window Kurogane opens.
    pub(crate) fn window_identity(&self) -> &WindowIdentity {
        &self.services.identity
    }

    /// Whether CEF renders windowless browsers (App::offscreen).
    pub(crate) fn offscreen_enabled(&self) -> bool {
        self.services.offscreen
    }

    /// Returns the GPU of the frame rings as the application found it at its
    /// start.
    #[cfg(feature = "gpu-frames")]
    pub(crate) fn gpu_frames_adapter(&self) -> Result<crate::GpuAdapter, RuntimeError> {
        match &self.services.gpu_adapter {
            None => Err(RuntimeError::GpuFramesNotEnabled),
            Some(found) => found.clone().map_err(RuntimeError::GpuFramesUnavailable),
        }
    }

    /// Returns whether a mandatory end has begun. No browser may open after
    /// it. That end is a forced close of every browser (see [`close_all`]) or
    /// [`AppInstance::shutdown`]; nothing may reach CEF at all after the
    /// latter.
    pub(crate) fn is_ending(&self) -> bool {
        self.services.ending.load(Ordering::Acquire) || self.cef_is_down()
    }

    /// Application's hooks; none once CEF has released them.
    pub(crate) fn hooks(&self) -> Option<Arc<Hooks>> {
        self.services.hooks.upgrade()
    }

    /// Origin of the application's start page.
    pub(crate) fn app_origin(&self) -> &Origin {
        self.services.router.app_origin()
    }

    /// Returns the runtime held weakly for what lasts as long as the process
    /// (the Ctrl+C handler and the macOS `terminate:` override).
    pub(crate) fn downgrade(&self) -> Weak<RuntimeServices> {
        Arc::downgrade(&self.services)
    }

    /// Returns the handle of a runtime held weakly while anything else still
    /// holds it.
    pub(crate) fn upgrade(runtime: &Weak<RuntimeServices>) -> Option<Self> {
        runtime.upgrade().map(|services| Self { services })
    }

    /// Ends the application once no browser is open. CEF asks an application
    /// to exit only after OnBeforeClose has run for every browser. Quits the
    /// message loop only while [`AppInstance::run`] is in it; an application
    /// that pumps CEF itself watches [`AppHandle::should_shutdown`] instead.
    /// UI thread.
    pub(crate) fn all_browsers_closed(&self) {
        debug!("No browser is open; the application has ended");
        self.services.ended.store(true, Ordering::Release);
        if self.services.in_run_loop.load(Ordering::Relaxed) {
            quit_message_loop();
        }
    }

    /// Returns whether this is CEF's UI thread (the thread that ran
    /// CefInitialize). Kurogane never sets `multi_threaded_message_loop`
    /// (cef_types.h:1753-1755). Compares thread ids and asks CEF nothing. The
    /// answer holds before CefInitialize and after CefShutdown alike.
    pub(crate) fn on_ui_thread(&self) -> bool {
        std::thread::current().id() == self.services.ui_thread
    }

    /// Whether `AppInstance::shutdown` has begun. Nothing may reach CEF after
    /// that (cef_app.h:97-103). Asks CEF nothing.
    ///
    /// A call on another thread can read false just before the flag is set
    /// and reach CEF while CefShutdown runs. Only a lock held across every
    /// CEF call would close that gap. CEF calls back into Kurogane on the
    /// same thread. Such a call can only be the post of a close request when
    /// every browser has closed first as CEF requires. A post that races
    /// CefShutdown is outside CEF's contract; CloseTask checks this flag
    /// again if it runs.
    pub(crate) fn cef_is_down(&self) -> bool {
        self.services.cef_shut_down.load(Ordering::Acquire)
    }

    /// Closes `what` on CEF's UI thread. Runs at once when called there and
    /// is posted there otherwise as cefsimple's CloseAllBrowsers does. Does
    /// nothing once CEF has begun shutting down.
    pub(crate) fn request(&self, what: Close) {
        if self.cef_is_down() {
            debug!("CEF has shut down; ignoring {what:?}");
        } else if self.on_ui_thread() {
            close(self, what);
        } else {
            let mut task = CloseTask::new(self.clone(), what);
            if !crate::pump::post_ui(&mut task) {
                debug!("CEF refused {what:?}; it did not run");
            }
        }
    }

    /// Ends the application by closing all browsers.
    ///
    /// The application ends after the last browser closes. Calling this from
    /// another thread posts the close to the UI thread. The call does not wait
    /// for the browsers to close. Does nothing once [`AppInstance::shutdown`]
    /// has begun.
    ///
    /// This end cannot be canceled and no browser may open after it begins.
    /// Popups are refused. [`AppInstance::create_window`] and
    /// [`AppInstance::create_child_browser`] return
    /// [`RuntimeError::ShuttingDown`]. Any browser CEF is already creating is
    /// closed as it appears. No context menu opens either. That includes the
    /// one whose [`App::on_context_menu`](crate::App::on_context_menu) hook
    /// began the end.
    pub fn shutdown(&self) {
        debug!("AppHandle::shutdown: closing every browser");
        self.request(Close::Everything { force: true });
    }

    /// Returns whether the application has ended.
    ///
    /// Becomes true once the last browser has closed regardless of what
    /// closed it (its window, [`AppHandle::shutdown`],
    /// [`AppHandle::close_all_browsers`], Ctrl+C or macOS asking the
    /// application to quit). Any of the others that finds nothing open ends
    /// it at once. Also true once [`AppInstance::shutdown`] has begun. An
    /// application that pumps CEF itself keeps pumping until then.
    pub fn should_shutdown(&self) -> bool {
        self.services.ended.load(Ordering::Acquire)
            || self.services.cef_shut_down.load(Ordering::Acquire)
    }

    /// Pumps CEF as [`AppInstance::pump`] does for a window procedure or a
    /// modal loop on CEF's UI thread that holds no `AppInstance`. Returns
    /// whether it pumped. It does not pump off the UI thread, inside another
    /// pump, under [`App::run`](crate::App::run)'s own loop or once
    /// [`AppInstance::shutdown`] has begun.
    pub fn pump(&self) -> bool {
        self.on_ui_thread()
            && !self.services.in_run_loop.load(Ordering::Relaxed)
            && !self.cef_is_down()
            && crate::pump::pump()
    }

    /// Broadcasts bytes to all renderers subscribed to `event`.
    ///
    /// A page's `kurogane.on` callback receives them as an `ArrayBuffer`. The
    /// event is delivered asynchronously to every active subscription for the
    /// given event name. This method is thread-safe and returns immediately after
    /// queuing the event for delivery. Does nothing once
    /// [`AppInstance::shutdown`] has begun.
    pub fn broadcast(&self, event: &str, data: &[u8]) {
        self.broadcast_payload(event, data, PAYLOAD_BINARY);
    }

    /// Broadcasts a JSON-serializable event to all renderers subscribed to
    /// `event`.
    ///
    /// The value is serialized to JSON. A page's `kurogane.on` callback receives
    /// the JSON text as a string. This is the preferred way to emit structured
    /// events.
    pub fn broadcast_json<T: serde::Serialize>(&self, event: &str, value: &T) {
        if let Ok(json) = serde_json::to_string(value) {
            self.broadcast_payload(event, json.as_bytes(), PAYLOAD_JSON);
        }
    }

    /// Broadcasts a payload of one kind unless the runtime is shutting down.
    fn broadcast_payload(&self, event: &str, data: &[u8], payload_kind: u8) {
        // Subscriptions hold CEF frames
        if self.cef_is_down() {
            return;
        }
        self.router().event.broadcast(event, data, payload_kind);
    }

    /// Returns the number of currently live browser instances.
    pub fn browser_count(&self) -> usize {
        self.registry().browsers.count()
    }

    /// Returns the number of currently open windows.
    pub fn window_count(&self) -> usize {
        self.registry().windows.count()
    }

    /// Returns the IDs of all open windows.
    pub fn window_ids(&self) -> Vec<WindowId> {
        let reg = self.registry();
        reg.windows.iter().map(|(id, _)| *id).collect()
    }

    /// Asks all open windows to close. Each may stay
    /// ([`App::on_close_requested`](crate::App::on_close_requested)) and so
    /// may its page.
    ///
    /// Safe to call from any thread. CEF's windows close only on the UI
    /// thread; a call from elsewhere is posted there. Does nothing once
    /// [`AppInstance::shutdown`] has begun.
    pub fn close_all_windows(&self) {
        self.request(Close::Windows);
    }

    /// Closes all live browser instances.
    ///
    /// The call does not wait. A browser counts in [`AppHandle::browser_count`]
    /// until CEF has finished closing it. An application that pumps CEF keeps
    /// pumping until the count is 0. A browser embedded in the
    /// application's own window closes without asking that window to close.
    /// A call from another thread is posted to the UI thread. Does nothing
    /// once [`AppInstance::shutdown`] has begun.
    ///
    /// A call that finds no browser open ends the application at once as
    /// [`AppHandle::shutdown`] does.
    ///
    /// With `force` no page can cancel the close. A call that finds a browser
    /// open then ends the application as [`AppHandle::shutdown`] does and
    /// nothing opens after it. Without it a page's `beforeunload` may keep its
    /// browser and the application running.
    pub fn close_all_browsers(&self, force: bool) {
        self.request(Close::Browsers { force });
    }

    /// Returns the window that hosts browser `browser_id`.
    ///
    /// None once the browser has closed. That holds while CEF is still
    /// closing its window.
    pub fn find_window_by_browser(&self, browser_id: BrowserId) -> Option<WindowId> {
        self.registry().windows.window_id_for_browser(browser_id)
    }

    /// Returns the open window named `name`
    /// ([`WindowOptions::name`](crate::WindowOptions::name)).
    ///
    /// None once its close has been reported
    /// ([`App::on_window_closing`](crate::App::on_window_closing)). That
    /// holds while CEF is still closing it. The name is then free for a new
    /// window.
    pub fn find_window_by_name(&self, name: &str) -> Option<WindowId> {
        self.registry().windows.window_named(name)
    }

    /// Returns the metadata of all live browsers.
    pub fn browsers(&self) -> Vec<(BrowserId, BrowserMetadata)> {
        let reg = self.registry();
        reg.browsers
            .iter()
            .map(|(id, s)| (*id, s.metadata.clone()))
            .collect()
    }

    /// Returns the metadata of all open windows.
    pub fn windows(&self) -> Vec<(WindowId, WindowMetadata)> {
        let reg = self.registry();
        reg.windows
            .iter()
            .map(|(id, s)| (*id, s.metadata.clone()))
            .collect()
    }

    /// Returns the parent of browser `id`.
    pub fn browser_parent(&self, id: BrowserId) -> Option<BrowserId> {
        self.registry().browsers.browser_parent(id)
    }

    /// Returns the opener of browser `id`.
    pub fn browser_opener(&self, id: BrowserId) -> Option<BrowserId> {
        self.registry().browsers.browser_opener(id)
    }

    /// Returns all children of browser `id`.
    pub fn children_of(&self, id: BrowserId) -> Vec<BrowserId> {
        self.registry().browsers.children_of(id)
    }

    /// Returns the browser hosted in window `id`.
    ///
    /// None until the window's browser has been created and once it has
    /// closed.
    pub fn browser_for_window(&self, id: WindowId) -> Option<BrowserId> {
        self.registry().windows.browser_for_window(id)
    }

    /// Forgets the permission answers Chromium remembers for `origin`. The
    /// site's next request then reaches
    /// [`App::on_permission`](crate::App::on_permission) again. Use it after
    /// the application's policy changed or the user took a permission back.
    ///
    /// Chromium remembers its answers to web sites (http and https) in the
    /// profile whether granted or denied. It forgets them nowhere else.
    /// Forgetting also takes back a grant the site holds now; its
    /// notifications stop. Applies to the profile of every open browser
    /// including an embedded browser's own profile. A call from another
    /// thread is posted to the UI thread. Does nothing for the opaque origin
    /// or once [`AppInstance::shutdown`] has begun.
    pub fn forget_permissions(&self, origin: &Origin) {
        crate::permissions::forget_on_ui(self, origin);
    }

    /// Creates a BrowserHandle for the registered browser `id`.
    ///
    /// Returns None when no browser `id` is registered or once
    /// [`AppInstance::shutdown`] has begun.
    pub fn get_browser_handle(&self, id: BrowserId) -> Option<BrowserHandle> {
        if self.cef_is_down() {
            return None;
        }
        let reg = self.registry();
        if reg.browsers.get(id).is_some() {
            Some(BrowserHandle {
                id,
                app: self.clone(),
            })
        } else {
            None
        }
    }
}

#[cfg(test)]
impl AppHandle {
    /// A handle to an application CEF has not seen; the calling thread is its UI thread.
    pub(crate) fn detached() -> Self {
        use std::collections::HashMap;

        let router = IpcRouter::new(
            crate::ipc::RequestResponseSubsystem::new(HashMap::new(), HashMap::new()),
            crate::ipc::EventSubsystem::new(),
            crate::ipc::StreamSubsystem::new(HashMap::new()),
            // No application origin is associated with a detached handle; only names
            // permitted one by one are reachable
            crate::acl::CommandAcl::new(crate::acl::Origin::OPAQUE),
        );
        Self {
            services: Arc::new(RuntimeServices::new(
                router,
                std::thread::current().id(),
                RendererSandbox::Sandboxed,
                Weak::new(),
                WindowIdentity::default(),
                false,
                #[cfg(feature = "gpu-frames")]
                None,
            )),
        }
    }
}

impl Drop for AppInstance {
    fn drop(&mut self) {
        // CEF requires shutdown to occur on the same thread that performed initialization.
        // The runtime must remain on its originating UI thread for its entire lifetime.
        // Do NOT move the runtime to another thread after startup
        self.shutdown();
    }
}

/// Returns `parent` as a CEF parent window (its HWND on Windows, its NSView
/// on macOS or its X11 window on Linux via Xlib or XCB). CEF parents a
/// browser in nothing else. Any other handle is refused including a Wayland
/// surface.
fn parent_window(parent: &impl HasWindowHandle) -> Result<cef_window_handle_t, RuntimeError> {
    let handle = parent
        .window_handle()
        .map_err(|_| RuntimeError::UnsupportedParentWindow)?;
    match handle.as_raw() {
        #[cfg(target_os = "windows")]
        RawWindowHandle::Win32(window) => Ok(tanso::sys::HWND(window.hwnd.get() as *mut _)),
        #[cfg(target_os = "macos")]
        RawWindowHandle::AppKit(window) => Ok(window.ns_view.as_ptr() as cef_window_handle_t),
        #[cfg(target_os = "linux")]
        RawWindowHandle::Xlib(window) => Ok(window.window),
        #[cfg(target_os = "linux")]
        RawWindowHandle::Xcb(window) => Ok(window.window.get().into()),
        _ => Err(RuntimeError::UnsupportedParentWindow),
    }
}

/// A browser of the running application.
///
/// The handle names the browser by its [`BrowserId`] and looks it up on each
/// call. The calls that would reach it do nothing once the browser has
/// closed or [`AppInstance::shutdown`] has begun. Its queries then answer
/// false or an empty URL.
///
/// # Threads
///
/// Usable from any thread as CEF allows for a browser in the browser
/// process. [`set_bounds`](Self::set_bounds) and
/// [`has_devtools`](Self::has_devtools) are the exceptions. They run only on
/// the thread that started the application (CEF's UI thread) and panic
/// elsewhere.
pub struct BrowserHandle {
    pub(crate) id: BrowserId,
    pub(crate) app: AppHandle,
}

// By hand because the AppHandle it holds has no Debug
impl std::fmt::Debug for BrowserHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserHandle")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl BrowserHandle {
    /// Panics off CEF's UI thread. CEF allows a browser, its host and its
    /// frames on any thread of the browser process unless a method says
    /// otherwise (cef_browser.h:56-59, cef_browser.h:276-279 and
    /// cef_frame.h:54-57); of the calls here only HasDevTools does
    /// (cef_browser.h:594-598). set_bounds moves the browser's native view;
    /// platform::embed touches that view only on the UI thread.
    #[track_caller]
    fn assert_ui_thread(&self) {
        assert!(
            self.app.on_ui_thread(),
            "BrowserHandle::set_bounds and has_devtools run only on CEF's UI thread, the thread that started the application"
        );
    }

    /// Returns the browser this handle names while it is open.
    fn browser(&self) -> Option<Browser> {
        // No browser is open once CEF has begun shutting down
        if self.app.cef_is_down() {
            return None;
        }
        let reg = self.app.registry();
        reg.browsers.get(self.id).map(|s| s.browser.clone())
    }

    /// Returns the host of the browser this handle names while it is open.
    fn host(&self) -> Option<BrowserHost> {
        self.browser()?.host()
    }

    /// Id of the browser this handle names.
    pub fn id(&self) -> BrowserId {
        self.id
    }

    /// Closes the browser.
    ///
    /// The page's unload handlers run first. With `force` false a page's
    /// `beforeunload` may cancel the close. With `force` true none can. The
    /// call does not wait. The browser is gone once CEF has
    /// finished closing it. A browser embedded in the application's own
    /// window closes without asking that window to close.
    pub fn close(&self, force: bool) {
        if let Some(b) = self.browser() {
            debug!(
                "close browser cef_id={} is_loading={}",
                b.identifier(),
                b.is_loading()
            );
            if !force {
                self.app.request(Close::Browser(self.id));
                return;
            }
            self.app.registry().browsers.force_closed(self.id);
            if let Some(h) = b.host() {
                h.close_browser(1);
            }
        }
    }

    /// Moves and resizes a browser made by
    /// [`AppInstance::create_child_browser`] inside its parent window.
    ///
    /// `bounds` are in the parent's coordinates as at creation (see
    /// [`BrowserBounds`]); a width or height below one counts as one. On
    /// Windows and Linux Chromium places such a browser once and does not
    /// follow its parent. The application calls this whenever the browser's
    /// place changes (on every resize for a browser that fills its window).
    /// On macOS the browser stretches with its parent by itself and this
    /// places it anywhere.
    ///
    /// Does nothing for any other browser and nothing once the browser has
    /// closed.
    ///
    /// # Panics
    ///
    /// For a call off the thread that started the application (CEF's UI
    /// thread). The browser's native window is moved only there.
    #[track_caller]
    pub fn set_bounds(&self, bounds: BrowserBounds) {
        self.assert_ui_thread();
        let Some(browser) = self.browser() else {
            return;
        };
        let Some(host) = browser.host() else {
            return;
        };
        // A browser in a window Kurogane or CEF made (the application's, a
        // popup's or DevTools') is sized with that window
        if host.has_view() != 0 || browser.is_popup() != 0 {
            return;
        }
        crate::platform::embed::set_child_window_bounds(self.id, host.window_handle(), bounds);
    }

    /// Tells the browser that the window hosting it is about to move or
    /// resize. CEF uses this on Windows and Linux only.
    pub fn notify_move_or_resize_started(&self) {
        if let Some(h) = self.host() {
            h.notify_move_or_resize_started();
        }
    }

    /// Gives the browser the keyboard focus.
    ///
    /// For a host whose toolkit keeps the focus on its own window (GTK's
    /// among them). Such a host calls this when its window gains the focus.
    /// The browser notices a loss of the focus by itself.
    ///
    /// Does nothing once the browser has closed.
    pub fn focus(&self) {
        if let Some(h) = self.host() {
            h.set_focus(1);
        }
    }

    /// Navigates the main frame to `url`.
    pub fn navigate(&self, url: &str) {
        if let Some(frame) = self.browser().and_then(|b| b.main_frame()) {
            let url = CefString::from(url);
            frame.load_url(&url);
        }
    }

    /// Reloads the current page.
    pub fn reload(&self) {
        if let Some(b) = self.browser() {
            b.reload();
        }
    }

    /// Reloads the current page and ignores cached content.
    pub fn reload_ignore_cache(&self) {
        if let Some(b) = self.browser() {
            b.reload_ignore_cache();
        }
    }

    /// Navigates back in history when possible.
    pub fn go_back(&self) {
        if let Some(b) = self.browser() {
            b.go_back();
        }
    }

    /// Navigates forward in history when possible.
    pub fn go_forward(&self) {
        if let Some(b) = self.browser() {
            b.go_forward();
        }
    }

    /// Returns whether the browser can go back.
    pub fn can_go_back(&self) -> bool {
        self.browser().is_some_and(|b| b.can_go_back() != 0)
    }

    /// Returns whether the browser can go forward.
    pub fn can_go_forward(&self) -> bool {
        self.browser().is_some_and(|b| b.can_go_forward() != 0)
    }

    /// Returns whether the browser is currently loading.
    pub fn is_loading(&self) -> bool {
        self.browser().is_some_and(|b| b.is_loading() != 0)
    }

    /// Returns the current URL of the main frame.
    pub fn url(&self) -> String {
        self.browser()
            .and_then(|b| b.main_frame())
            .map(|f| {
                let c: CefString = (&f.url()).into();
                c.to_string()
            })
            .unwrap_or_default()
    }

    /// Executes JavaScript in the main frame.
    pub fn execute_javascript(&self, code: &str, script_url: &str, start_line: i32) {
        if let Some(frame) = self.browser().and_then(|b| b.main_frame()) {
            let code = CefString::from(code);
            let script_url = CefString::from(script_url);

            frame.execute_java_script(&code, Some(&script_url), start_line);
        }
    }

    /// Opens DevTools for this browser.
    pub fn show_devtools(&self) {
        // DevTools is a browser and cannot open during shutdown
        if self.app.is_ending() {
            return;
        }
        if let Some(h) = self.host() {
            h.show_dev_tools(None, None, None, None);
        }
    }

    /// Closes DevTools when open.
    pub fn close_devtools(&self) {
        if let Some(h) = self.host() {
            h.close_dev_tools();
        }
    }

    /// Returns whether DevTools is currently open for this browser.
    ///
    /// # Panics
    ///
    /// For a call off the thread that started the application (CEF's UI
    /// thread). CEF answers this only there.
    #[track_caller]
    pub fn has_devtools(&self) -> bool {
        self.assert_ui_thread();
        self.host().is_some_and(|h| h.has_dev_tools() != 0)
    }
}

/// Running application owned by the thread that started it.
///
/// Not `Send`; CEF shuts down on the thread that initialized it and dropping
/// an `AppInstance` shuts CEF down. Use [`AppInstance::handle`] from other
/// threads.
pub struct AppInstance {
    handle: AppHandle,
    _ui_thread: PhantomData<*const ()>,
}

impl AppInstance {
    /// Shared handle usable from any thread.
    pub fn handle(&self) -> &AppHandle {
        &self.handle
    }

    /// Advances Chromium by one iteration of its internal message loop.
    ///
    /// Under external event-loop ownership through App::start this must be
    /// called repeatedly on the thread that initialized CEF.
    ///
    /// A pump inside another (from a frame callback, a handler or a modal
    /// loop one opens) does nothing. Chromium runs none of its tasks inside a
    /// running one; under the external pump CEF would only spin out its
    /// slice. Returns whether it pumped.
    pub fn pump(&self) -> bool {
        crate::pump::pump()
    }

    /// Returns whether the application has ended; see
    /// [`AppHandle::should_shutdown`].
    pub fn should_shutdown(&self) -> bool {
        self.handle.should_shutdown()
    }

    /// Opens `url` in a new window of the application's as `options` say
    /// (see [`WindowOptions`](crate::WindowOptions)).
    ///
    /// # Errors
    ///
    /// [`RuntimeError::InvalidWindowOptions`] for options no window can
    /// have; [`RuntimeError::WindowNameTaken`] when an open window has the
    /// name the options give; [`RuntimeError::ShuttingDown`] once
    /// [`AppHandle::shutdown`] has begun;
    /// [`RuntimeError::BrowserCreationFailed`] or
    /// [`RuntimeError::WindowCreationFailed`] when CEF creates neither.
    pub fn create_window(
        &self,
        url: &str,
        options: crate::WindowOptions,
    ) -> Result<WindowId, RuntimeError> {
        if let Some(problem) = options.problem() {
            return Err(RuntimeError::InvalidWindowOptions(problem));
        }
        open_browser_window(&self.handle, url, Opening::Application(options))
    }

    /// Takes ownership and blocks on the CEF message loop.
    ///
    /// The loop runs until the application's last browser has closed after
    /// [`AppHandle::shutdown`] (from any thread), its last window closing or
    /// Ctrl+C. tanso::shutdown() then runs on the current (UI) thread.
    ///
    /// Not for an application given an [`App::scheduler`](crate::App::scheduler).
    /// The scheduler turns on CEF's external message pump. Under it this loop
    /// returns at once and tanso::shutdown() would run under a window still
    /// opening. Such an application calls [`AppInstance::pump`] from its own
    /// loop until [`AppInstance::should_shutdown`] and then calls
    /// [`AppInstance::shutdown`].
    pub fn run(self) -> Result<(), RuntimeError> {
        // An application that ended with nothing open before its loop
        // started has nothing left to quit the loop
        if !self.should_shutdown() {
            let services = &self.handle.services;
            // The last browser's close quits this loop and only this one
            services.in_run_loop.store(true, Ordering::Relaxed);
            run_message_loop();
            services.in_run_loop.store(false, Ordering::Relaxed);
        }

        debug!("Message loop exited");
        self.shutdown();

        Ok(())
    }

    /// Performs an orderly CEF shutdown.
    ///
    /// Calls tanso::shutdown() on the UI thread; [`AppHandle::should_shutdown`]
    /// is true from here on. Safe to call multiple times. Subsequent calls are
    /// no-ops.
    ///
    /// This shuts down the CEF runtime itself unlike [`AppHandle::shutdown`].
    /// All browsers must already be closed; [`AppHandle::should_shutdown`] is
    /// true at that point.
    ///
    /// [`AppHandle`] and [`BrowserHandle`] calls that would reach CEF do
    /// nothing from here on. Finish using them on other threads first. A call
    /// made there at this moment can still reach CEF.
    pub fn shutdown(&self) {
        let services = &self.handle.services;
        // Set before CefShutdown so no handle reaches CEF from here
        if services.cef_shut_down.swap(true, Ordering::SeqCst) {
            return;
        }

        debug!("Shutting down Kurogane runtime");
        shutdown();
        debug!("Kurogane runtime shutdown complete");
    }

    /// Creates a Chromium browser hosted inside an existing native window.
    ///
    /// The browser is a native child window of `parent` placed at `bounds`
    /// in the parent's coordinates (see [`BrowserBounds`]).
    /// [`BrowserHandle::set_bounds`] moves it later.
    ///
    /// `parent` is the host's window as it is (anything that hands out a
    /// [`raw_window_handle`] window handle such as a winit `Window`). It must
    /// outlive the browser; the host closes the browser first
    /// (<https://kurogane-rs.org/docs/embedding/winit>).
    ///
    /// The runtime must have been started with App::start_embedded.
    /// AppInstance::pump must continue to be called regularly for Chromium
    /// to process events.
    ///
    /// # Errors
    ///
    /// [`RuntimeError::UnsupportedParentWindow`] when `parent` is not a
    /// Win32 window, an AppKit view or an X11 window (a Wayland surface for
    /// example); [`RuntimeError::UnsupportedParentVisual`] when it is an X11
    /// window of another visual than its screen's default;
    /// [`RuntimeError::ShuttingDown`] once [`AppHandle::shutdown`] has
    /// begun; [`RuntimeError::BrowserCreationFailed`] when CEF creates no
    /// browser.
    pub fn create_child_browser(
        &self,
        parent: &impl HasWindowHandle,
        bounds: BrowserBounds,
        url: &str,
    ) -> Result<BrowserHandle, RuntimeError> {
        self.create_child_browser_impl(parent, bounds, url, None)
    }

    /// Creates a child browser with a custom request context (separate cookie/cache partition).
    ///
    /// Same as create_child_browser but accepts RequestContextSettings to control
    /// the cache partition, cookie persistence and accept language for this browser.
    ///
    /// The runtime must have been started with App::start_embedded.
    ///
    /// # Errors
    ///
    /// As [`create_child_browser`](Self::create_child_browser); also
    /// [`RuntimeError::BrowserCreationFailed`] when CEF creates no request
    /// context from `rc_settings`.
    pub fn create_child_browser_with_request_context(
        &self,
        parent: &impl HasWindowHandle,
        bounds: BrowserBounds,
        url: &str,
        rc_settings: &tanso::RequestContextSettings,
    ) -> Result<BrowserHandle, RuntimeError> {
        // Nothing reaches CEF once application shutdown begins
        if self.handle.is_ending() {
            return Err(RuntimeError::ShuttingDown);
        }
        // Without its own context the browser would share the global cookie
        // and cache partition the caller asked to avoid
        let rc = tanso::request_context_create_context(rc_settings, None)
            .ok_or(RuntimeError::BrowserCreationFailed)?;
        self.create_child_browser_impl(parent, bounds, url, Some(rc))
    }

    /// Creates a browser without a window showing `url` as `options` say
    /// (see [`OffscreenOptions`](crate::OffscreenOptions)).
    ///
    /// Its frames go to the application. The application draws them, sizes
    /// the browser and shows or hides it. Works whether the application was started with
    /// [`App::build`](crate::App::build) or
    /// [`App::start_embedded`](crate::App::start_embedded). A popup its page
    /// opens is refused.
    ///
    /// # Errors
    ///
    /// [`RuntimeError::OffscreenNotEnabled`] without
    /// [`App::offscreen`](crate::App::offscreen);
    /// [`RuntimeError::InvalidOffscreenOptions`] for options no offscreen
    /// browser can have; [`RuntimeError::ShuttingDown`] once
    /// [`AppHandle::shutdown`] has begun;
    /// [`RuntimeError::BrowserCreationFailed`] when CEF creates no browser.
    #[cfg_attr(
        feature = "gpu-frames",
        doc = "With the `gpu-frames` feature, [`RuntimeError::GpuFramesNotEnabled`] without [`App::gpu_frames`](crate::App::gpu_frames) for [`FrameSink::gpu_frames`](crate::FrameSink::gpu_frames) options, and [`RuntimeError::GpuFramesUnavailable`] when the machine offers no GPU the ring runs on."
    )]
    pub fn create_offscreen_browser(
        &self,
        url: &str,
        options: crate::OffscreenOptions,
    ) -> Result<crate::OffscreenBrowser, RuntimeError> {
        crate::offscreen::create(&self.handle, url, options)
    }

    /// Returns the GPU Chromium and the frame rings run on. A host makes its
    /// device there.
    ///
    /// # Errors
    ///
    /// [`RuntimeError::GpuFramesNotEnabled`] without
    /// [`App::gpu_frames`](crate::App::gpu_frames);
    /// [`RuntimeError::GpuFramesUnavailable`] when the machine offers no GPU
    /// the ring runs on.
    #[cfg(feature = "gpu-frames")]
    pub fn gpu_adapter(&self) -> Result<crate::GpuAdapter, RuntimeError> {
        self.handle.gpu_frames_adapter()
    }

    fn create_child_browser_impl(
        &self,
        parent: &impl HasWindowHandle,
        bounds: BrowserBounds,
        url: &str,
        request_context: Option<tanso::RequestContext>,
    ) -> Result<BrowserHandle, RuntimeError> {
        if self.handle.is_ending() {
            return Err(RuntimeError::ShuttingDown);
        }
        let parent = parent_window(parent)?;
        #[cfg(target_os = "linux")]
        if !crate::platform::embed::has_default_visual(parent) {
            return Err(RuntimeError::UnsupportedParentVisual);
        }
        let info = WindowInfo {
            runtime_style: RuntimeStyle::ALLOY,
            ..WindowInfo::default()
        }
        .set_as_child(
            parent,
            &Rect {
                x: bounds.x,
                y: bounds.y,
                width: bounds.width,
                height: bounds.height,
            },
        );

        let mut client = KuroganeClient::new(
            self.handle.clone(),
            BrowserType::Main,
            None,
            Surface::Embedded,
        );

        let mut rc = request_context;
        let browser = browser_host_create_browser_sync(
            &info,
            Some(&mut client),
            Some(&CefString::from(url)),
            &Default::default(),
            None,
            rc.as_mut(),
        )
        .ok_or(RuntimeError::BrowserCreationFailed)?;

        debug!("create_child_browser_impl cef_id={}", browser.identifier());

        // on_after_created registers the browser before CreateBrowserSync
        // returns; the guard ends with the statement
        let id = self
            .handle
            .registry()
            .browsers
            .find_id_by_cef_id(browser.identifier())
            .ok_or(RuntimeError::BrowserCreationFailed)?;

        // set_bounds reaches the view through this and never through the handle
        #[cfg(target_os = "macos")]
        if let Some(host) = browser.host() {
            crate::platform::embed::remember_view(id, host.window_handle());
        }

        Ok(BrowserHandle {
            id,
            app: self.handle.clone(),
        })
    }
}

/// Initializes CEF and prepares the browser process runtime.
///
/// Executes subprocess dispatch, resolves the runtime layout,
/// configures CEF settings and initializes the browser process.
///
/// Behavior differs slightly in embedded mode; there the host application
/// owns window creation and lifecycle management.
///
/// Returns the application's handle on success.
fn initialize_cef(spec: RuntimeSpec, router: IpcRouter) -> Result<AppHandle, RuntimeError> {
    // CEF's UI thread is the thread that initializes it because Kurogane
    // never sets `multi_threaded_message_loop`
    let ui_thread = std::thread::current().id();

    // Loading fixes the CEF API version for the whole process; the Windows
    // sandbox check compares hashes under this version later
    #[cfg(target_os = "macos")]
    let cef_root = crate::platform::macos::init_ns_app(spec.sandbox_mode)?;

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    let cef_root = load_libcef()?;

    debug!("Runtime initializing");

    let args = Args::new();

    let handle = AppHandle {
        services: Arc::new(RuntimeServices::new(
            router,
            ui_thread,
            RendererSandbox::of(spec.sandbox_mode),
            Arc::downgrade(&spec.hooks),
            spec.window_identity.clone(),
            spec.offscreen,
            #[cfg(feature = "gpu-frames")]
            spec.gpu_adapter.clone(),
        )),
    };

    // ONE app for ALL processes
    let mut app: App = KuroganeApp::create(handle.clone(), spec.clone());

    // The same value has to reach both CEF entry points
    let sandbox_info = crate::sandbox::cef_sandbox_info(spec.sandbox_mode);

    debug!("Executing subprocess dispatch");
    execute_subprocesses(&args, &mut app, sandbox_info);

    let layout = resolve_layout(cef_root, spec.profile_id, spec.profile_dir)?;
    crate::sandbox::preflight(spec.sandbox_mode, &layout.cef_root)?;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    crate::platform::raise_open_file_limit();

    let external_message_pump = spec.scheduler.is_some();
    let settings = build_settings(
        &layout,
        external_message_pump,
        spec.sandbox_mode,
        spec.offscreen,
    );

    debug!("Initializing CEF");

    if initialize(args.as_main_args(), &settings, Some(&mut app), sandbox_info) != 1 {
        // CEF runs one instance per profile. A launch that finds this
        // application running has handed it its command line. Like a helper
        // process it has nothing left to do
        let notified = sys::cef_resultcode_t::CEF_RESULT_CODE_NORMAL_EXIT_PROCESS_NOTIFIED as i32;
        let code = get_exit_code();

        if code == notified {
            debug!("Application already running; this launch was handed over to it");
            std::process::exit(0);
        }

        return Err(RuntimeError::CefInitializeFailed { code });
    }

    debug!("CEF initialized");

    // Set once CEF runs so a start that fails leaves it unset
    #[cfg(target_os = "macos")]
    crate::platform::macos::set_app(&handle);

    #[cfg(target_os = "macos")]
    crate::platform::macos::setup_app_delegate();

    // Preserve an existing application or host menu
    #[cfg(target_os = "macos")]
    crate::platform::macos::install_default_menu();

    // Toolkits finish launching only an application they made themselves
    #[cfg(target_os = "macos")]
    crate::platform::macos::finish_launching();

    // Only install the Ctrl+C handler when CEF Views owns the window (non-embedded
    // mode). In embedded mode the host application manages its own lifecycle
    if spec.mode == RuntimeMode::Views {
        debug!("Installing shutdown handler");
        install_ctrlc_handler(&handle);
    }

    Ok(handle)
}

/// Initializes CEF and returns the application without entering a message
/// loop.
///
/// In [`RuntimeMode::Embedded`] the host application owns window creation
/// and lifecycle. CEF Views creates no window.
pub(crate) fn start(spec: RuntimeSpec, router: IpcRouter) -> Result<AppInstance, RuntimeError> {
    // Kurogane's own posts ask the application's scheduler for pumps
    if let Some(scheduler) = &spec.scheduler {
        crate::pump::keep_scheduler(Arc::clone(scheduler));
    }
    Ok(AppInstance {
        handle: initialize_cef(spec, router)?,
        _ui_thread: PhantomData,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_registry::Rendering;

    /// A host window whose handle is `raw`.
    struct HostWindow(RawWindowHandle);

    impl HasWindowHandle for HostWindow {
        fn window_handle(
            &self,
        ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
            // SAFETY: the handle is only mapped to CEF's parent type here and
            // never used as a window
            Ok(unsafe { raw_window_handle::WindowHandle::borrow_raw(self.0) })
        }
    }

    #[test]
    fn nothing_opens_once_a_mandatory_end_has_begun() {
        // Cancelable closes do not mark the application as ending
        let graceful = AppHandle::detached();
        graceful.request(Close::Everything { force: false });
        assert!(!graceful.is_ending());
        // A forced close of every browser that finds none ends the
        // application at once as shutdown does
        let forced = AppHandle::detached();
        forced.close_all_browsers(true);
        assert!(forced.is_ending() && forced.should_shutdown());

        // Once CEF has shut down nothing may reach it (a browser least of all)
        let down = AppHandle::detached();
        down.services.cef_shut_down.store(true, Ordering::SeqCst);
        assert!(down.is_ending());

        let handle = AppHandle::detached();
        handle.shutdown();
        assert!(handle.is_ending());
        // Refused before any call reaches CEF; a detached handle has none
        let opening = Opening::Application(crate::WindowOptions::new());
        assert!(matches!(
            open_browser_window(&handle, "app://app/index.html", opening),
            Err(RuntimeError::ShuttingDown)
        ));
    }

    #[test]
    fn a_name_an_open_window_holds_is_refused_before_anything_opens() {
        let handle = AppHandle::detached();
        let held = handle
            .registry()
            .windows
            .allocate_named("main")
            .expect("no window holds the name yet");
        // Refused before any call reaches CEF; a detached handle has none
        let opening = Opening::Application(crate::WindowOptions::new().name("main"));
        match open_browser_window(&handle, "app://app/index.html", opening) {
            Err(RuntimeError::WindowNameTaken { name, window }) => {
                assert_eq!((name.as_str(), window), ("main", held));
            }
            other => panic!("expected WindowNameTaken, got {other:?}"),
        }
        assert_eq!(handle.find_window_by_name("main"), Some(held));
    }

    #[test]
    fn a_child_browser_is_parented_only_in_a_window_cef_embeds_in() {
        let wayland = raw_window_handle::WaylandWindowHandle::new(std::ptr::NonNull::dangling());
        assert!(matches!(
            parent_window(&HostWindow(wayland.into())),
            Err(RuntimeError::UnsupportedParentWindow)
        ));
        #[cfg(target_os = "windows")]
        {
            let hwnd = std::num::NonZeroIsize::new(0x2a).unwrap();
            let window = raw_window_handle::Win32WindowHandle::new(hwnd);
            assert!(parent_window(&HostWindow(window.into())).is_ok());
        }
        #[cfg(target_os = "macos")]
        {
            let view = std::ptr::NonNull::<std::ffi::c_void>::dangling();
            let window = raw_window_handle::AppKitWindowHandle::new(view);
            assert!(parent_window(&HostWindow(window.into())).is_ok());
        }
        #[cfg(target_os = "linux")]
        {
            let xlib = raw_window_handle::XlibWindowHandle::new(0x2a);
            assert_eq!(parent_window(&HostWindow(xlib.into())).ok(), Some(0x2a));
            let xcb =
                raw_window_handle::XcbWindowHandle::new(std::num::NonZeroU32::new(0x2b).unwrap());
            assert_eq!(parent_window(&HostWindow(xcb.into())).ok(), Some(0x2b));
        }
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_names_no_subprocess_executable() {
        // On Windows CEF reads any browser_subprocess_path as "the helpers
        // are a separate executable". Its sandbox does not support that and
        // CEF turns the sandbox off without reporting it. Helpers relaunch
        // this executable regardless; the setting buys nothing and costs the
        // sandbox
        assert_eq!(
            subprocess_path(std::path::Path::new(r"C:\app\myapp.exe")).unwrap(),
            None,
            "naming a subprocess executable silently disables the Windows sandbox"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn linux_names_its_own_executable() {
        // Linux has no such rule and the helpers are this same binary
        assert_eq!(
            subprocess_path(std::path::Path::new("/app/myapp")).unwrap(),
            Some(std::path::PathBuf::from("/app/myapp"))
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn unbundled_macos_names_its_own_executable() {
        // Outside an app bundle there are no helper apps; helpers are this
        // same binary as on Linux
        assert_eq!(
            subprocess_path(std::path::Path::new("/app/myapp")).unwrap(),
            Some(std::path::PathBuf::from("/app/myapp"))
        );
    }

    // Fake CEF objects
    //
    // A CEF object is a C structure of function pointers. A fake fills in
    // only the functions a test needs and counts every call made through
    // them; tanso answers a default for a function left out without
    // calling anything. No test here loads CEF
    use std::ffi::c_int;
    use std::sync::atomic::AtomicUsize;

    use tanso::rc::ConvertReturnValue;
    use tanso::sys::{
        _cef_base_ref_counted_t, _cef_browser_host_t, _cef_browser_t, _cef_frame_t, _cef_window_t,
    };

    use crate::acl::Origin;
    use crate::ipc::document::Document;
    use crate::ipc::event::EventSubscription;

    /// A CEF structure the test made and the calls made through it.
    #[repr(C)]
    struct Fake<T> {
        // First so the structure and its base share the fake's address
        raw: T,
        calls: AtomicUsize,
    }

    /// Counts a call made through `object`.
    ///
    /// # Safety
    ///
    /// `object` must point at the `raw` field of a live `Fake<T>`.
    unsafe fn count<T>(object: *mut T) {
        // SAFETY: `raw` is the first field of the repr(C) Fake<T> the caller
        // names; the two share an address
        let fake = unsafe { &*object.cast::<Fake<T>>() };
        fake.calls.fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn add_ref<T>(base: *mut _cef_base_ref_counted_t) {
        // SAFETY: a CEF structure starts with its base and every base given
        // to this function belongs to a Fake<T>
        unsafe { count(base.cast::<T>()) }
    }

    unsafe extern "C" fn release<T>(base: *mut _cef_base_ref_counted_t) -> c_int {
        // SAFETY: as in add_ref
        unsafe { count(base.cast::<T>()) };
        // A fake is never freed
        0
    }

    unsafe extern "C" fn called<T>(object: *mut T) {
        // SAFETY: tanso passes the structure it wraps (a Fake<T>'s)
        unsafe { count(object) }
    }

    unsafe extern "C" fn no_host(browser: *mut _cef_browser_t) -> *mut _cef_browser_host_t {
        // SAFETY: as in called
        unsafe { count(browser) };
        std::ptr::null_mut()
    }

    // Registering a browser reads its id; that is setup and not counted
    unsafe extern "C" fn identifier(_browser: *mut _cef_browser_t) -> c_int {
        1
    }

    /// Leaks a fake around `raw` and wraps it as tanso wraps what CEF returns.
    fn leak<T: 'static, W>(raw: T) -> (W, &'static AtomicUsize)
    where
        *mut T: ConvertReturnValue<W>,
    {
        let fake: &'static Fake<T> = Box::leak(Box::new(Fake {
            raw,
            calls: AtomicUsize::new(0),
        }));
        // tanso only reads the structure and the count is atomic
        let object = std::ptr::from_ref(&fake.raw).cast_mut();
        (
            <*mut T as ConvertReturnValue<W>>::wrap_result(object),
            &fake.calls,
        )
    }

    fn fake_browser() -> (Browser, &'static AtomicUsize) {
        // SAFETY: a CEF structure is plain C data; all zeroes leave every
        // function out
        let mut raw: _cef_browser_t = unsafe { std::mem::zeroed() };
        raw.base.size = std::mem::size_of::<_cef_browser_t>();
        raw.base.add_ref = Some(add_ref::<_cef_browser_t>);
        raw.base.release = Some(release::<_cef_browser_t>);
        raw.get_identifier = Some(identifier);
        raw.get_host = Some(no_host);
        leak(raw)
    }

    fn fake_window() -> (Window, &'static AtomicUsize) {
        // SAFETY: as in fake_browser
        let mut raw: _cef_window_t = unsafe { std::mem::zeroed() };
        // A window is a panel is a view; a view starts with the base
        let base = &mut raw.base.base.base;
        base.size = std::mem::size_of::<_cef_window_t>();
        base.add_ref = Some(add_ref::<_cef_window_t>);
        base.release = Some(release::<_cef_window_t>);
        raw.close = Some(called::<_cef_window_t>);
        leak(raw)
    }

    fn fake_frame() -> (Frame, &'static AtomicUsize) {
        // SAFETY: as in fake_browser
        let mut raw: _cef_frame_t = unsafe { std::mem::zeroed() };
        raw.base.size = std::mem::size_of::<_cef_frame_t>();
        raw.base.add_ref = Some(add_ref::<_cef_frame_t>);
        raw.base.release = Some(release::<_cef_frame_t>);
        leak(raw)
    }

    /// A runtime with a browser, its window and a subscription to "tick".
    struct Opened {
        app: AppHandle,
        browser: BrowserId,
        window: WindowId,
        browser_calls: &'static AtomicUsize,
        window_calls: &'static AtomicUsize,
        frame_calls: &'static AtomicUsize,
    }

    impl Opened {
        fn new() -> Self {
            let app = AppHandle::detached();
            let (browser, browser_calls) = fake_browser();
            let (window, window_calls) = fake_window();
            let (frame, frame_calls) = fake_frame();
            let (id, window_id) = {
                let mut registry = app.registry();
                let id = registry.browsers.ensure_registered(
                    &browser,
                    BrowserType::Main,
                    None,
                    Rendering::Window,
                );
                let window_id = registry.windows.allocate_id();
                registry.windows.insert(
                    window_id,
                    window,
                    Some(id),
                    true,
                    crate::window_registry::WindowKind::Popup,
                    crate::WindowState::Normal,
                );
                (id, window_id)
            };
            let origin = Origin::parse("app://app").unwrap();
            app.router()
                .event
                .subscriptions
                .lock()
                .unwrap()
                .entry("tick".to_owned())
                .or_default()
                .push(EventSubscription {
                    id: 1,
                    frame,
                    // Gone so a broadcast stops at it
                    document: Document::ended_for_test(origin),
                });
            drop(browser);
            // Setup is over; from here each count is what the handle did
            for calls in [browser_calls, window_calls, frame_calls] {
                calls.store(0, Ordering::SeqCst);
            }
            Self {
                app,
                browser: id,
                window: window_id,
                browser_calls,
                window_calls,
                frame_calls,
            }
        }

        fn calls(&self) -> [(&'static str, usize); 3] {
            [
                ("browser", self.browser_calls.load(Ordering::SeqCst)),
                ("window", self.window_calls.load(Ordering::SeqCst)),
                ("frame", self.frame_calls.load(Ordering::SeqCst)),
            ]
        }
    }

    /// Calls every AppHandle method with the ids of what is open.
    fn use_every_method(app: &AppHandle, browser: BrowserId, window: WindowId) {
        app.shutdown();
        app.close_all_windows();
        app.close_all_browsers(false);
        app.close_all_browsers(true);
        app.broadcast("tick", b"1");
        app.broadcast_json("tick", &1);
        let _ = app.get_browser_handle(browser);
        let _ = app.should_shutdown();
        let _ = (app.browser_count(), app.window_count(), app.window_ids());
        let _ = (app.browsers(), app.windows());
        let _ = (
            app.find_window_by_browser(browser),
            app.browser_for_window(window),
        );
        let _ = (
            app.browser_parent(browser),
            app.browser_opener(browser),
            app.children_of(browser),
        );
    }

    /// Calls every BrowserHandle method CEF allows on any thread.
    fn use_any_thread_browser_methods(handle: &BrowserHandle) {
        let _ = handle.id();
        handle.close(false);
        handle.notify_move_or_resize_started();
        handle.navigate("app://app/");
        handle.reload();
        handle.reload_ignore_cache();
        handle.go_back();
        handle.go_forward();
        let _ = (
            handle.can_go_back(),
            handle.can_go_forward(),
            handle.is_loading(),
        );
        let _ = handle.url();
        handle.execute_javascript("1", "", 0);
        handle.show_devtools();
        handle.close_devtools();
    }

    /// Calls every BrowserHandle method. UI thread only; set_bounds and
    /// has_devtools assert it.
    fn use_every_browser_method(handle: &BrowserHandle) {
        use_any_thread_browser_methods(handle);
        handle.set_bounds(BrowserBounds {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        });
        let _ = handle.has_devtools();
    }

    #[test]
    fn the_ui_thread_is_the_one_that_made_the_runtime() {
        // Before CefInitialize CEF knows no UI thread; asking it would say no
        // here (and crash on macOS where no test loads CEF)
        let app = AppHandle::detached();
        assert!(app.on_ui_thread());
        std::thread::scope(|scope| {
            scope.spawn(|| assert!(!app.on_ui_thread()));
        });
    }

    #[test]
    fn nothing_reaches_cef_once_it_has_shut_down() {
        let opened = Opened::new();
        let app = &opened.app;
        app.services.cef_shut_down.store(true, Ordering::Release);
        let handle = BrowserHandle {
            id: opened.browser,
            app: app.clone(),
        };

        // On the UI thread where a close would run at once
        use_every_method(app, opened.browser, opened.window);
        use_every_browser_method(&handle);
        assert!(app.get_browser_handle(opened.browser).is_none());
        // A task CEF runs after shutdown began checks again
        CloseTask::new(app.clone(), Close::Everything { force: true }).execute();

        // On another thread where a close would be posted and a browser
        // handle calls CEF from there
        std::thread::scope(|scope| {
            scope.spawn(|| {
                use_every_method(app, opened.browser, opened.window);
                use_any_thread_browser_methods(&handle);
            });
        });

        for (what, calls) in opened.calls() {
            assert_eq!(
                calls, 0,
                "the handle reached the {what} after CEF shut down"
            );
        }
    }

    #[test]
    fn the_fakes_see_what_a_running_handle_reaches() {
        let opened = Opened::new();
        let app = &opened.app;

        // UI thread only; off it a close is a post needing a running CEF
        app.close_all_browsers(false);
        app.close_all_windows();
        app.broadcast("tick", b"1");
        for (what, calls) in opened.calls() {
            assert!(calls > 0, "the {what} saw nothing");
        }

        let handle = BrowserHandle {
            id: opened.browser,
            app: app.clone(),
        };
        opened.browser_calls.store(0, Ordering::SeqCst);
        handle.reload();
        assert!(
            opened.browser_calls.load(Ordering::SeqCst) > 0,
            "a browser handle looks its browser up"
        );

        // CEF allows a browser on any thread of the browser process
        opened.browser_calls.store(0, Ordering::SeqCst);
        std::thread::scope(|scope| {
            scope.spawn(|| handle.reload());
        });
        assert!(
            opened.browser_calls.load(Ordering::SeqCst) > 0,
            "a browser handle reaches its browser from another thread"
        );

        opened.window_calls.store(0, Ordering::SeqCst);
        CloseTask::new(app.clone(), Close::Windows).execute();
        assert!(
            opened.window_calls.load(Ordering::SeqCst) > 0,
            "a task closes the window"
        );
    }

    /// Runs `call` on a handle to an open browser on a thread that is not the
    /// UI thread. Panics with its panic.
    fn off_the_ui_thread(call: impl FnOnce(&BrowserHandle) + Send) {
        let opened = Opened::new();
        let handle = BrowserHandle {
            id: opened.browser,
            app: opened.app.clone(),
        };
        std::thread::scope(|scope| {
            if let Err(panic) = scope.spawn(|| call(&handle)).join() {
                std::panic::resume_unwind(panic);
            }
        });
    }

    #[test]
    #[should_panic(expected = "CEF's UI thread")]
    fn has_devtools_panics_off_the_ui_thread() {
        // CEF answers HasDevTools only there (cef_browser.h:594-598)
        off_the_ui_thread(|handle| {
            let _ = handle.has_devtools();
        });
    }

    #[test]
    #[should_panic(expected = "CEF's UI thread")]
    fn set_bounds_panics_off_the_ui_thread() {
        // The native view it moves is touched only on the UI thread
        off_the_ui_thread(|handle| {
            handle.set_bounds(BrowserBounds {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            });
        });
    }

    #[test]
    fn a_close_request_with_nothing_open_ends_the_application() {
        // No browser's close is coming so the request itself ends it; no
        // loop runs so nothing is quit
        let app = AppHandle::detached();
        close_all(&app, true);
        assert!(app.should_shutdown());
    }

    #[test]
    fn a_closed_browser_leaves_no_window_naming_it() {
        let app = AppHandle::detached();
        let (browser, _) = fake_browser();
        let (window, _) = fake_window();
        let (id, window_id) = {
            let mut registry = app.registry();
            let id = registry.browsers.ensure_registered(
                &browser,
                BrowserType::Main,
                None,
                Rendering::Window,
            );
            let window_id = registry.windows.allocate_id();
            registry.windows.insert(
                window_id,
                window,
                Some(id),
                true,
                crate::window_registry::WindowKind::Popup,
                crate::WindowState::Normal,
            );
            (id, window_id)
        };
        assert_eq!(app.find_window_by_browser(id), Some(window_id));

        // What OnBeforeClose does first
        let closed = app.registry().browser_closed(&browser);
        let closed = closed.expect("the browser was registered");
        assert!(closed.last);
        assert!(closed.stragglers.is_empty());
        // A popup's window is not the application's to hear of
        assert!(closed.closing.is_none());

        // CEF destroys the window later; until then it names no browser
        assert_eq!(app.window_count(), 1);
        assert_eq!(app.find_window_by_browser(id), None);
        assert_eq!(app.browser_for_window(window_id), None);
    }

    #[test]
    fn an_application_window_s_name_is_free_once_its_close_is_reported() {
        let app = AppHandle::detached();
        let (browser, _) = fake_browser();
        let (window, _) = fake_window();
        let window_id = {
            let mut registry = app.registry();
            let id = registry.browsers.ensure_registered(
                &browser,
                BrowserType::Main,
                None,
                Rendering::Window,
            );
            let window_id = registry
                .windows
                .allocate_named("main")
                .expect("no window holds the name yet");
            assert_eq!(registry.windows.allocate_named("main"), Err(window_id));
            registry.windows.insert(
                window_id,
                window,
                Some(id),
                true,
                crate::window_registry::WindowKind::Application,
                crate::WindowState::Maximized,
            );
            window_id
        };
        assert_eq!(app.find_window_by_name("main"), Some(window_id));

        let closed = app.registry().browser_closed(&browser);
        let closing = closed
            .and_then(|closed| closed.closing)
            .expect("an application window's close is reported");
        assert_eq!(closing.id, window_id);
        assert_eq!(closing.name.as_deref(), Some("main"));
        assert_eq!(closing.shown, crate::WindowState::Maximized);

        // The window is still there for CEF to destroy; its name is free
        assert_eq!(app.window_count(), 1);
        assert_eq!(app.find_window_by_name("main"), None);
        assert!(app.registry().windows.allocate_named("main").is_ok());
    }

    #[test]
    fn a_panic_under_the_registry_lock_leaves_it_usable() {
        let app = AppHandle::detached();
        let holder = app.clone();
        let panicked: std::thread::Result<()> = std::thread::spawn(move || {
            let _registry = holder.registry();
            panic!("a panic while the registry is locked");
        })
        .join();
        assert!(panicked.is_err());

        // Poisoned and every query still answers
        assert_eq!(app.browser_count(), 0);
        assert_eq!(app.window_count(), 0);
        assert!(app.window_ids().is_empty());
        assert!(app.browsers().is_empty());
        assert!(app.windows().is_empty());
        assert_eq!(app.find_window_by_browser(BrowserId::new(1)), None);
        assert!(app.children_of(BrowserId::new(1)).is_empty());
    }

    #[test]
    fn the_launched_process_is_the_browser_process() {
        assert!(browser_process_from_args([
            "/Apps/MyApp.app/Contents/MacOS/myapp"
        ]));
    }

    #[test]
    fn a_typed_process_is_a_subprocess() {
        for role in [
            "--type=renderer",
            "--type=gpu-process",
            "--type=utility",
            "--type=zygote",
        ] {
            assert!(
                !browser_process_from_args(["/path/to/helper", role, "--no-sandbox"]),
                "{role} is a subprocess"
            );
        }
    }

    #[test]
    fn an_unrelated_flag_does_not_make_it_a_subprocess() {
        assert!(browser_process_from_args([
            "/path/to/myapp",
            "--typewriter",
            "--type-check"
        ]));
    }
}
