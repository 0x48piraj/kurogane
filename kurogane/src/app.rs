//! High-level application bootstrap API.
//!
//! Public entry point on top of the runtime. It abstracts asset resolution,
//! environment overrides and command registration.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::sync::Arc;
use serde_json::Value;
use std::collections::HashMap;
use tanso::*;
use crate::app::resolver::ResolvedFrontend;
use crate::ipc::{
    IpcRouter, RequestResponseSubsystem, EventSubsystem, StreamSubsystem, StreamFactory, Responder,
    BinaryResponder, SyncHandler, AsyncHandler, IpcError,
};
use crate::runtime::{AppHandle, AppInstance};
use crate::error::{ConfigError, RuntimeError};
use crate::spec::{RuntimeSpec, RuntimeMode, SandboxMode};
use crate::scheme::{CustomScheme, SchemeHandler, validate_scheme_name};
use crate::chromium_flags::ChromiumFlag;
use crate::credentials::CredentialStorage;
use crate::gpu::GpuMode;
use crate::capability::{FilesystemBuilder, FsConfigError};
use crate::acl::Origin;
use crate::before_unload::{BeforeUnload, UnloadDecision};
use crate::chrome_commands::{ChromeCommandRequest, CommandDecision};
use crate::close_request::{CloseDecision, CloseRequest};
use crate::context_menu::{ContextMenu, ContextMenuCommand};
use crate::downloads::{DownloadDecision, DownloadRequest};
use crate::drag::{DragDecision, DragEnter};
use crate::file_dialog::{FileDialogDecision, FileDialogRequest};
use crate::permissions::{PermissionDecision, PermissionRequest};
use crate::hooks::Hooks;
use crate::keys::{KeyDecision, KeyPress};
use crate::navigation::{NavigationDecision, NavigationRequest};
use crate::new_window::{NewWindowDecision, NewWindowRequest};
use crate::page_events::{FullscreenChange, TitleChange};
use crate::window::WindowIdentity;
use crate::window_closing::WindowClosing;
use crate::window_options::WindowOptions;

mod resolver;

/// A request from CEF indicating when it next needs to be serviced.
///
/// Passed to the closure given to [`App::scheduler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PumpRequest {
    /// CEF needs work immediately.
    Now,
    /// CEF needs work after the given delay.
    After(Duration),
}

impl PumpRequest {
    /// Returns when to call [`AppInstance::pump`] for a request made at
    /// `now`. That is `now` itself or `now` plus the delay.
    ///
    /// A delay too long to add to `now` gives `now`; pumping early is safe.
    pub fn deadline(self, now: Instant) -> Instant {
        match self {
            Self::Now => now,
            Self::After(delay) => now.checked_add(delay).unwrap_or(now),
        }
    }
}

/// Callback type for pump scheduling.
///
/// CEF calls this whenever it wants AppInstance::pump to be called. The
/// integrator decides how to honor the request through a winit proxy, a glib
/// timeout, a Tokio task or anything else.
pub type PumpScheduler = Arc<dyn Fn(PumpRequest) + Send + Sync>;

/// A launch of the application while another instance is already running.
///
/// Chromium allows one instance per profile. The new launch passes its
/// arguments and working directory to the running instance and exits.
///
/// Passed to the closure given to [`App::on_second_instance`].
#[derive(Debug, Clone)]
pub struct SecondInstance {
    args: Vec<String>,
    switches: HashMap<String, String>,
    working_dir: Option<PathBuf>,
}

impl SecondInstance {
    /// Owned copy of the launch CEF handed over.
    pub(crate) fn from_launch(command_line: &CommandLine, working_dir: Option<&CefString>) -> Self {
        let mut args = CefStringList::new();
        command_line.arguments(&mut args);

        let mut switches = CefStringMap::new();
        command_line.switches(&mut switches);

        Self {
            args: args.into_iter().collect(),
            switches: switches.into_iter().collect(),
            working_dir: working_dir
                .map(|dir| dir.to_string())
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from),
        }
    }

    /// Launch arguments that are not switches.
    ///
    /// The arguments contain the files or links named by the launch in order.
    /// The program name is not included.
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Returns the value of the `--name` switch.
    ///
    /// Returns an empty string when the switch has no value and `None` when the
    /// switch was not present.
    pub fn switch(&self, name: &str) -> Option<&str> {
        // Chromium lowercases switch names on Windows; lookups do the same
        #[cfg(target_os = "windows")]
        let name = &name.to_ascii_lowercase();

        self.switches.get(name).map(String::as_str)
    }

    /// Directory the launch was started in. Relative paths among its
    /// arguments are relative to it.
    pub fn working_dir(&self) -> Option<&Path> {
        self.working_dir.as_deref()
    }
}

/// What [`App::on_second_instance`] stores. The browser process handler passes
/// its handle to each call.
pub(crate) type SecondInstanceHandler = Arc<dyn Fn(&SecondInstance, &AppHandle) + Send + Sync>;

/// Where the frontend comes from.
pub(crate) enum Source {
    Url(String),
    Path(PathBuf),
}

/// Delegate that customizes browser-process startup behavior.
///
/// Register via App::delegate to customize browser-process startup
/// without replacing Kurogane's built-in runtime.
///
/// Delegates are invoked in registration order.
pub trait ClientAppBrowserDelegate: Send + Sync {
    /// Called before Chromium processes command-line arguments.
    ///
    /// Prefer App::chromium_flag for simple flag configuration.
    /// This hook exists as a lower-level escape hatch.
    fn on_before_command_line_processing(&self, _command_line: &mut CommandLine) {}

    /// Called after the browser process has initialized its request context.
    ///
    /// Global browser-process initialization has completed at this point and
    /// browser creation may begin.
    fn on_context_initialized(&self) {}
}

/// Delegate that customizes render-process behavior.
///
/// Register via App::renderer_delegate to observe or extend renderer-side lifecycle events.
///
/// Delegates are invoked in registration order. Kurogane may perform
/// built-in renderer processing before or after delegate dispatch depending
/// on the callback. Delegate implementations should not rely on a specific
/// ordering unless documented for a particular callback.
pub trait ClientAppRendererDelegate: Send + Sync {
    /// Called once after WebKit initialization.
    ///
    /// Typically used to register V8 extensions and renderer-global state.
    fn on_web_kit_initialized(&self) {}

    /// Called when a renderer-side browser instance is created.
    fn on_browser_created(&self, _browser: &Browser, _extra_info: Option<&DictionaryValue>) {}

    /// Called before a renderer-side browser instance is destroyed.
    fn on_browser_destroyed(&self, _browser: &Browser) {}

    /// Called when a JavaScript execution context is created.
    ///
    /// Kurogane's built-in IPC bridge has already been installed when this callback is dispatched.
    fn on_context_created(&self, _browser: &Browser, _frame: &Frame, _context: &V8Context) {}

    /// Called when a JavaScript execution context is released.
    fn on_context_released(&self, _browser: &Browser, _frame: &Frame, _context: &V8Context) {}

    /// Called when an uncaught JavaScript exception occurs.
    fn on_uncaught_exception(
        &self,
        _browser: &Browser,
        _frame: &Frame,
        _context: &V8Context,
        _exception: &V8Exception,
        _stack_trace: &V8StackTrace,
    ) {
    }

    /// Called when the focused DOM node changes. `frame` and `node` are none
    /// when the focus leaves the page's nodes.
    fn on_focused_node_changed(
        &self,
        _browser: &Browser,
        _frame: Option<&Frame>,
        _node: Option<&Domnode>,
    ) {
    }

    /// Called when a process message is received from another CEF process.
    /// Kurogane's own IPC messages never reach it.
    ///
    /// A non-zero return marks the message as handled and keeps it from
    /// later delegates.
    fn on_process_message_received(
        &self,
        _browser: &Browser,
        _frame: &Frame,
        _source_process: ProcessId,
        _message: &ProcessMessage,
    ) -> i32 {
        0
    }

    /// Supplies a renderer-side load handler.
    ///
    /// Delegates are consulted in registration order. The first delegate
    /// returning Some(LoadHandler) wins.
    fn load_handler(&self) -> Option<LoadHandler> {
        None
    }
}

/// Public application builder.
///
/// Configures how the first browser instance starts.
///
/// # Processes
///
/// Chromium's helper processes (renderer, GPU and utility) run this same
/// binary again with a `--type=` argument. In a helper the call that starts
/// the runtime ([`App::run`], [`App::run_or_exit`], [`App::start`],
/// [`App::build`] or [`App::start_embedded`]) becomes the helper and never
/// returns. Code before it runs once per process. Keep side effects (files,
/// output, sockets and spawned processes) out of that code. Guard them with
/// [`is_browser_process`](crate::is_browser_process) or move them into
/// [`ClientAppBrowserDelegate::on_context_initialized`] which only the
/// browser process calls.
pub struct App {
    source: Source,
    sync_handlers: HashMap<String, SyncHandler>,
    async_handlers: HashMap<String, AsyncHandler>,
    stream_handlers: HashMap<String, StreamFactory>,

    acl: crate::acl::CommandAcl,

    start_window: Option<WindowOptions>,
    window_identity: WindowIdentity,
    profile_id: Option<String>,
    profile_dir: Option<PathBuf>,
    sandbox_mode: SandboxMode,
    gpu_mode: GpuMode,
    offscreen: bool,
    #[cfg(feature = "gpu-frames")]
    gpu_frames: Option<crate::GpuChoice>,
    credential_storage: CredentialStorage,
    chromium_flags: Vec<ChromiumFlag>,
    chromium_prefs: Vec<(String, Value)>,
    scheduler: Option<PumpScheduler>,
    on_second_instance: Option<SecondInstanceHandler>,
    hooks: Hooks,
    delegates: Vec<Arc<dyn ClientAppBrowserDelegate>>,
    renderer_delegates: Vec<Arc<dyn ClientAppRendererDelegate>>,
    scheme_handlers: Vec<CustomScheme>,

    /// Builder misuse `build()` reports together before anything starts.
    problems: Vec<ConfigError>,

    /// Filesystem configuration its builder rejected; `build()` reports it.
    filesystem_error: Option<FsConfigError>,
}

impl App {
    /// App serving a local directory (the default entry point).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::with_source(Source::Path(path.into()))
    }

    /// App starting from a URL (an escape hatch for power users).
    pub fn url(url: impl Into<String>) -> Self {
        Self::with_source(Source::Url(url.into()))
    }

    fn with_source(source: Source) -> Self {
        let acl = crate::acl::CommandAcl::new(resolver::app_origin(&source));
        Self {
            source,
            sync_handlers: HashMap::new(),
            async_handlers: HashMap::new(),
            stream_handlers: HashMap::new(),
            acl,

            start_window: None,
            window_identity: WindowIdentity::default(),
            profile_id: None,
            profile_dir: None,
            sandbox_mode: SandboxMode::default(),
            gpu_mode: GpuMode::Auto,
            offscreen: false,
            #[cfg(feature = "gpu-frames")]
            gpu_frames: None,
            credential_storage: CredentialStorage::System,
            chromium_flags: Vec::new(),
            chromium_prefs: Vec::new(),
            scheduler: None,
            on_second_instance: None,
            hooks: Hooks::default(),
            delegates: Vec::new(),
            renderer_delegates: Vec::new(),
            scheme_handlers: Vec::new(),
            problems: Vec::new(),
            filesystem_error: None,
        }
    }

    /// Records a second registration of `name`; `build()` reports it.
    fn guard_unique_name(&mut self, name: &str) {
        if self.sync_handlers.contains_key(name)
            || self.async_handlers.contains_key(name)
            || self.stream_handlers.contains_key(name)
        {
            self.problems
                .push(ConfigError::DuplicateHandler(name.to_owned()));
        }
    }

    /// Fails with every recorded configuration problem.
    fn check_configuration(&mut self) -> Result<(), RuntimeError> {
        if !self.problems.is_empty() {
            return Err(RuntimeError::InvalidConfiguration(std::mem::take(
                &mut self.problems,
            )));
        }

        match self.filesystem_error.take() {
            Some(error) => Err(RuntimeError::InvalidFilesystem(error)),
            None => Ok(()),
        }
    }

    /// Restricts the command or stream `name` to `origins`.
    ///
    /// An origin is `scheme://host[:port]` as `location.origin` reports it
    /// (`app://app` for the bundled frontend or the development server's
    /// origin). Parse one with [`Origin::parse`]. Calls for the same name
    /// accumulate and the list replaces the default below. Name the
    /// application's own origin too if its pages call `name`.
    ///
    /// A name without a rule is reachable from the application's own origin
    /// only (`app://app` for [`App::new`] and the start URL's origin for
    /// [`App::url`]). A page of any other origin (whether it arrived in a
    /// popup, an iframe or a window navigated away) reaches only the names a
    /// rule gives it. An opaque document (`about:blank`, `data:` or a
    /// sandboxed frame) reaches only names made public with
    /// [`App::permit_all`]. A refused invocation is rejected with
    /// [`ErrorCode::Acl`](crate::ErrorCode::Acl); a refused stream open fails
    /// the stream.
    ///
    /// Naming a capability command such as `fs.read_file` (granted through
    /// [`Filesystem`](crate::capability::Filesystem)) or the opaque origin is
    /// a configuration error [`App::build`] reports.
    pub fn permit(
        mut self,
        name: impl Into<String>,
        origins: impl IntoIterator<Item = Origin>,
    ) -> Self {
        if let Err(problem) = self.acl.allow(name, origins) {
            self.problems.push(problem);
        }
        self
    }

    /// Makes the command or stream `name` callable from any origin including
    /// the opaque origin.
    ///
    /// Naming a capability command is a configuration error [`App::build`]
    /// reports.
    pub fn permit_all(mut self, name: impl Into<String>) -> Self {
        if let Err(problem) = self.acl.allow_all(name) {
            self.problems.push(problem);
        }
        self
    }

    /// Restricts subscriptions to the event `name` to `origins`. Calls for the
    /// same event accumulate. An event without a rule is subscribable from the
    /// application's own origin only like a command (see [`App::permit`]).
    ///
    /// A refused subscription is removed and reported to the `onError` of
    /// `kurogane.on(name, callback, onError)` with code `-4`. Naming the
    /// opaque origin is a configuration error [`App::build`] reports.
    pub fn permit_event(
        mut self,
        name: impl Into<String>,
        origins: impl IntoIterator<Item = Origin>,
    ) -> Self {
        if let Err(problem) = self.acl.allow_event(name, origins) {
            self.problems.push(problem);
        }
        self
    }

    /// Makes the event `name` subscribable from any origin including the
    /// opaque origin.
    pub fn permit_event_all(mut self, name: impl Into<String>) -> Self {
        self.acl.allow_event_all(name);
        self
    }

    /// Switches to deny-by-default. A name without a rule is refused to every
    /// origin including the application's own. Only commands, streams and
    /// events with a configured rule ([`App::permit`], [`App::permit_all`],
    /// [`App::permit_event`] or [`App::permit_event_all`]) stay reachable and
    /// only from their permitted origins. Capability commands stay authorized
    /// by their grants.
    pub fn deny_unlisted(mut self) -> Self {
        self.acl.deny_unlisted();
        self
    }

    /// Installs the filesystem capability (the `fs.*` commands). Filesystem
    /// grants for the invoking frame's origin authorize each call.
    ///
    /// Grants are the only authorization for these commands; the ACL never
    /// gates them, `permit` cannot name them and an origin without a grant
    /// is rejected with [`ErrorCode::Capability`](crate::ErrorCode::Capability).
    /// Without this call there are no `fs.*` commands at all.
    ///
    /// A handler or ACL rule already using an `fs.*` name (including a second
    /// call to this method) is a configuration error [`App::build`] reports.
    ///
    /// Takes the builder rather than a built
    /// [`Filesystem`](crate::capability::Filesystem) because the roots are
    /// opened here in the browser process only. Helper processes run this
    /// same code but never serve `fs.*`. A directory handle a helper opened
    /// before entering Chromium's sandbox would stay usable inside it.
    /// A configuration the builder rejects is reported by [`App::build`] as
    /// [`RuntimeError::InvalidFilesystem`].
    pub fn filesystem(self, fs: FilesystemBuilder) -> Self {
        self.install_filesystem(fs, crate::runtime::is_browser_process())
    }

    fn install_filesystem(mut self, fs: FilesystemBuilder, browser_process: bool) -> Self {
        if !browser_process {
            return self;
        }

        let fs = match fs.build() {
            Ok(fs) => fs,
            Err(error) => {
                self.filesystem_error = Some(error);
                return self;
            }
        };

        fs.prepare_matching();
        for (command, handler) in crate::capability::commands::handlers(fs) {
            let name = command.name();
            self.guard_unique_name(name);
            if let Err(problem) = self.acl.capability(name) {
                self.problems.push(problem);
            }
            self.async_handlers.insert(name.to_owned(), handler);
        }
        self
    }

    /// Registers a browser lifecycle delegate.
    pub fn delegate<D: ClientAppBrowserDelegate + 'static>(mut self, delegate: D) -> Self {
        self.delegates.push(Arc::new(delegate));
        self
    }

    /// Registers a render process lifecycle delegate.
    pub fn renderer_delegate<D: ClientAppRendererDelegate + 'static>(
        mut self,
        delegate: D,
    ) -> Self {
        self.renderer_delegates.push(Arc::new(delegate));
        self
    }

    /// Registers `handler` for the custom URL scheme `name`.
    ///
    /// The scheme becomes loadable by the frontend (`data://...` URLs for a
    /// scheme named `data` for example). The handler is invoked for every
    /// request on the scheme regardless of host.
    ///
    /// The built-in `app` scheme (used to serve bundled assets) is reserved
    /// and cannot be overridden.
    ///
    /// An invalid, reserved or twice-registered name is a configuration error
    /// [`App::build`] reports.
    pub fn register_scheme<H: SchemeHandler + 'static>(
        mut self,
        name: impl Into<String>,
        handler: H,
    ) -> Self {
        let name = name.into();
        if let Err(reason) = validate_scheme_name(&name) {
            self.problems
                .push(ConfigError::InvalidScheme { name, reason });
        } else if self.scheme_handlers.iter().any(|s| s.name == name) {
            self.problems.push(ConfigError::DuplicateScheme(name));
        } else {
            self.scheme_handlers.push(CustomScheme {
                name,
                handler: Arc::new(handler),
            });
        }
        self
    }

    /// Supplies a scheduler callback for pump timing.
    ///
    /// CEF calls this closure with a PumpRequest saying how urgently it needs
    /// work done. The integrator is responsible for calling AppInstance::pump
    /// accordingly; [`PumpRequest::deadline`] gives the instant to pump at.
    ///
    /// CEF may call the scheduler from any thread. It enables CEF's external
    /// message pump returning after each pump. Use it with [`App::start`]
    /// and [`App::start_embedded`]; [`App::run`] does not accept one.
    pub fn scheduler<F>(mut self, f: F) -> Self
    where
        F: Fn(PumpRequest) + Send + Sync + 'static,
    {
        self.scheduler = Some(Arc::new(f));
        self
    }

    /// Registers a synchronous JSON command handler.
    ///
    /// The closure receives the deserialized request and a reference to the
    /// shared runtime handle. Use the handle to broadcast events, query what
    /// is open or end the application.
    ///
    /// Ignore it with _ when not needed.
    ///
    /// A name that is already registered is a configuration error
    /// [`App::build`] reports.
    ///
    /// # Threads
    ///
    /// The closure runs on the UI thread. That thread also runs every window
    /// and receives every message from the page. They all wait until it returns.
    /// CEF says not to block this thread. For slow work use
    /// [`App::async_command`] and resolve its responder from another thread.
    pub fn command<Req, Res, F>(mut self, name: impl Into<String>, f: F) -> Self
    where
        Req: serde::de::DeserializeOwned + Send + 'static,
        Res: serde::Serialize + Send + 'static,
        F: Fn(Req, &AppHandle) -> Result<Res, IpcError> + Send + Sync + 'static,
    {
        let name = name.into();
        self.guard_unique_name(&name);
        self.sync_handlers.insert(
            name,
            Box::new(move |data: &[u8], app: &AppHandle, _ctx| {
                let req: Req = if data.is_empty() {
                    serde_json::from_value(Value::Null)
                } else {
                    serde_json::from_slice(data)
                }
                .map_err(IpcError::from)?;
                let res = f(req, app)?;
                serde_json::to_vec(&res).map_err(IpcError::from)
            }),
        );
        self
    }

    /// Registers an asynchronous JSON command handler.
    ///
    /// The closure receives the deserialized request, a typed responder to
    /// send the response later and the shared runtime handle.
    ///
    /// A name that is already registered is a configuration error
    /// [`App::build`] reports.
    ///
    /// # Threads
    ///
    /// The closure runs on the UI thread as for [`App::command`] and should
    /// return promptly. The [`Responder`] may be resolved from any thread.
    pub fn async_command<Req, Res, F>(mut self, name: impl Into<String>, f: F) -> Self
    where
        Req: serde::de::DeserializeOwned + Send + 'static,
        Res: serde::Serialize + Send + 'static,
        F: Fn(Req, Responder<Res>, &AppHandle) + Send + Sync + 'static,
    {
        let name = name.into();
        self.guard_unique_name(&name);
        self.async_handlers.insert(
            name,
            Box::new(
                move |data: &[u8], responder: BinaryResponder, app: &AppHandle, _ctx| {
                    let req: Req = match if data.is_empty() {
                        serde_json::from_value(Value::Null)
                    } else {
                        serde_json::from_slice(data)
                    } {
                        Ok(r) => r,
                        Err(e) => {
                            responder.resolve(Err(IpcError::from(e)));
                            return;
                        }
                    };
                    let responder =
                        responder.map(|res: Res| serde_json::to_vec(&res).map_err(IpcError::from));
                    f(req, responder, app)
                },
            ),
        );
        self
    }

    /// Registers a synchronous binary command handler.
    ///
    /// The closure receives the raw payload bytes and the shared runtime handle.
    ///
    /// A name that is already registered is a configuration error
    /// [`App::build`] reports.
    ///
    /// # Threads
    ///
    /// As for [`App::command`]; for slow work use [`App::async_binary_command`].
    pub fn binary_command<F>(mut self, name: impl Into<String>, f: F) -> Self
    where
        F: Fn(&[u8], &AppHandle) -> Result<Vec<u8>, IpcError> + Send + Sync + 'static,
    {
        let name = name.into();
        self.guard_unique_name(&name);
        self.sync_handlers.insert(
            name,
            Box::new(move |data: &[u8], app: &AppHandle, _ctx| f(data, app)),
        );
        self
    }

    /// Registers an asynchronous binary command handler.
    ///
    /// The closure receives the payload bytes (owned), a BinaryResponder to
    /// send the response later and the shared runtime handle.
    ///
    /// A name that is already registered is a configuration error
    /// [`App::build`] reports.
    ///
    /// # Threads
    ///
    /// As for [`App::async_command`].
    pub fn async_binary_command<F>(mut self, name: impl Into<String>, f: F) -> Self
    where
        F: Fn(Vec<u8>, BinaryResponder, &AppHandle) + Send + Sync + 'static,
    {
        let name = name.into();
        self.guard_unique_name(&name);
        self.async_handlers.insert(
            name,
            Box::new(
                move |data: &[u8], responder: BinaryResponder, app: &AppHandle, _ctx| {
                    f(data.to_vec(), responder, app)
                },
            ),
        );
        self
    }

    /// Registers a stream handler whose factory does not need AppHandle.
    ///
    /// The factory is called for each stream a page opens under `name` that
    /// the ACL lets through. Each stream has a handler and mutable state of
    /// its own. [`StreamHandler`](crate::StreamHandler) describes a stream's
    /// life; the handler accepts or refuses the open and then sends.
    ///
    /// A name that is already registered is a configuration error
    /// [`App::build`] reports.
    ///
    /// # Threads
    ///
    /// The factory and every [`StreamHandler`](crate::StreamHandler)
    /// callback run on the UI thread as for [`App::command`] and should
    /// return promptly. A [`StreamResponder`](crate::StreamResponder)
    /// may be used from any thread.
    pub fn stream<F, H>(self, name: impl Into<String>, factory: F) -> Self
    where
        F: Fn() -> H + Send + Sync + 'static,
        H: crate::ipc::StreamHandler + 'static,
    {
        self.stream_h(name, move |_: &AppHandle| factory())
    }

    /// Registers a stream handler whose factory receives &AppHandle.
    ///
    /// Like [`App::stream`] but the factory receives a reference to the shared
    /// runtime handle. The handle broadcasts events or queries runtime state
    /// from within stream lifecycle callbacks.
    ///
    /// A name that is already registered is a configuration error
    /// [`App::build`] reports.
    ///
    /// # Threads
    ///
    /// As for [`App::stream`].
    pub fn stream_h<F, H>(mut self, name: impl Into<String>, factory: F) -> Self
    where
        F: Fn(&AppHandle) -> H + Send + Sync + 'static,
        H: crate::ipc::StreamHandler + 'static,
    {
        let name = name.into();
        self.guard_unique_name(&name);
        self.stream_handlers.insert(
            name,
            Box::new(move |app: &AppHandle| Box::new(factory(app))),
        );
        self
    }

    /// Sets the start window's [`WindowOptions`]. They hold the name the
    /// application knows it by, its title, size and place, the size it cannot
    /// be made smaller than and its state.
    ///
    /// Without it the start window takes its page's title and opens 800 by
    /// 600 centered on the primary display. An application started with
    /// [`App::start_embedded`] has no start window. Options given to it are
    /// [`ConfigError::WindowWhenEmbedded`]; options no window can have are
    /// [`ConfigError::InvalidWindowOptions`]. A later call replaces an
    /// earlier one.
    ///
    /// ```no_run
    /// # use kurogane::{App, WindowOptions, WindowState};
    /// App::new("dist")
    ///     .window(WindowOptions::new().title("Notes").size(1100, 720).state(WindowState::Maximized))
    ///     .run_or_exit();
    /// ```
    pub fn window(mut self, options: WindowOptions) -> Self {
        self.start_window = Some(options);
        self
    }

    /// Sets the Linux class of every window Kurogane opens (WM_CLASS under X11
    /// and the app_id under Wayland). The desktop and the window manager
    /// tell an application's windows by it. A launcher's icon attaches to
    /// them when its desktop entry names the class (`StartupWMClass` under
    /// X11; under Wayland the entry's file name is the app_id). The
    /// compositor's rules for the application match it. `kurogane bundle`
    /// writes `[app].identifier` from `kurogane.toml` as the AppImage's
    /// `StartupWMClass` (the executable's name without one). Give this the
    /// same identifier.
    ///
    /// It names the start window, [`AppInstance::create_window`]'s windows,
    /// popups and DevTools alike; not a browser embedded in the
    /// application's own window (that window is the application's). Without
    /// it the class is the executable's file name. Other platforms have no
    /// window class and ignore it. An empty class or one with a control
    /// character is [`ConfigError::InvalidWindowClass`]. A later call
    /// replaces an earlier one.
    ///
    /// ```no_run
    /// # use kurogane::App;
    /// App::new("dist").window_class("com.example.notes").run_or_exit();
    /// ```
    pub fn window_class(mut self, class: impl Into<String>) -> Self {
        self.window_identity.class = Some(class.into());
        self
    }

    /// Sets the icon of every window Kurogane opens to the PNG `png`.
    ///
    /// On Windows it is the window's icon in its title bar, the taskbar and
    /// the window switcher; under X11 the icon the window manager shows.
    /// A square image of 256 by 256 is plenty; the system scales it to each
    /// place. Under Wayland the desktop takes a window's icon from the
    /// desktop entry its class names ([`App::window_class`]). On macOS
    /// windows have none and the Dock shows the application's own icon.
    ///
    /// It is the icon of the start window,
    /// [`AppInstance::create_window`]'s windows, popups and DevTools alike;
    /// not of a browser embedded in the application's own window. Without
    /// it the windows keep the system's default. Bytes that are not a PNG
    /// are [`ConfigError::InvalidWindowIcon`]. A later call replaces an
    /// earlier one.
    ///
    /// ```no_run
    /// # use kurogane::App;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let icon = std::fs::read("icon.png")?;
    /// App::new("dist").window_icon(icon).run_or_exit();
    /// # Ok(())
    /// # }
    /// ```
    pub fn window_icon(mut self, png: impl Into<Cow<'static, [u8]>>) -> Self {
        self.window_identity.icon = Some(png.into());
        self
    }

    /// Names the application's profile (its cookies, storage and caches).
    ///
    /// Defaults to the executable's name. CEF runs one instance per profile.
    /// Launching the application while it runs brings the running instance to
    /// the front (see [`App::on_second_instance`]). Debug builds use a profile
    /// of their own with a `-dev` suffix.
    ///
    /// Profiles live in `kurogane/profiles` in the local data directory
    /// (Linux `~/.local/share`, macOS `~/Library/Application Support` and
    /// Windows `%LOCALAPPDATA%`). [`App::profile_dir`] puts the profile
    /// somewhere else.
    pub fn profile_id(mut self, id: impl Into<String>) -> Self {
        self.profile_id = Some(id.into());
        self
    }

    /// Keeps the application's profile in the absolute path `dir` instead of
    /// Kurogane's place for it ([`App::profile_id`]).
    ///
    /// The directory is created when missing and used as given even in debug
    /// builds. A development run then shares it and hands its launch to the
    /// application already running there (CEF runs one instance per
    /// profile). A relative path is
    /// [`ConfigError::InvalidProfileDir`](crate::ConfigError::InvalidProfileDir).
    /// So is a directory given together with [`App::profile_id`]; the id
    /// would then name nothing. A later call replaces an earlier one.
    ///
    /// ```no_run
    /// # use kurogane::App;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// // A portable application keeps its profile next to its executable
    /// let exe = std::env::current_exe()?;
    /// let profile = exe.parent().ok_or("an executable without a folder")?.join("profile");
    /// App::new("dist").profile_dir(profile).run_or_exit();
    /// # Ok(())
    /// # }
    /// ```
    pub fn profile_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.profile_dir = Some(dir.into());
        self
    }

    /// Runs `f` in the running application whenever it is launched again.
    ///
    /// CEF runs one instance per profile ([`App::profile_id`]). A launch that
    /// finds the application running hands it its arguments and exits with
    /// status 0. The running application's windows come to the front. `f`
    /// then receives the launch (for example to open a file or a link it
    /// names).
    ///
    /// Runs on the UI thread. On macOS opening the application's bundle while
    /// it runs activates it without a second launch. There `f` runs only for
    /// launches that start a process (running the executable directly for
    /// example).
    ///
    /// A later call replaces an earlier one.
    pub fn on_second_instance<F>(mut self, f: F) -> Self
    where
        F: Fn(&SecondInstance, &AppHandle) + Send + Sync + 'static,
    {
        self.on_second_instance = Some(Arc::new(f));
        self
    }

    /// Decides what happens when a page asks for a window of its own.
    /// `window.open`, a `target=_blank` link, a form that targets a new
    /// window and a link clicked with Ctrl (Cmd on macOS), the middle button
    /// or Shift all ask. An allowed modifier click opens in a new application
    /// window and never in Chromium's tabbed browser window.
    ///
    /// Kurogane decides without a hook or when it answers
    /// [`NewWindowDecision::Default`]. A page of the application's own origin
    /// opens in a new window. An `http` or `https` link the user
    /// clicked opens in the system's default browser. Anything else is
    /// refused. A website the application never chose stays out of its
    /// windows and a script alone never starts another program.
    ///
    /// The hook can widen that (for example with [`NewWindowDecision::Allow`]
    /// for a sign-in page that has to run inside the application). It narrows
    /// it with [`NewWindowDecision::Deny`] or
    /// [`NewWindowDecision::OpenExternal`].
    /// [`NewWindowDecision::OpenExternal`] opens only an `http` or `https`
    /// link the user clicked and refuses anything else. Compare origins
    /// rather than strings. `https://trusted.example.evil.net` starts with
    /// `https://trusted.example`.
    ///
    /// Runs on the UI thread before the window exists and must not block. A
    /// hook that panics refuses the window. A later call replaces an earlier
    /// one.
    ///
    /// ```no_run
    /// # use kurogane::{App, NewWindowDecision, Origin};
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let sign_in = Origin::parse("https://accounts.example.com")?;
    /// App::new("./dist")
    ///     .on_new_window(move |request, _| {
    ///         if request.origin() == &sign_in {
    ///             NewWindowDecision::Allow
    ///         } else {
    ///             NewWindowDecision::Default
    ///         }
    ///     })
    ///     .run_or_exit();
    /// # Ok(())
    /// # }
    /// ```
    pub fn on_new_window<F>(mut self, f: F) -> Self
    where
        F: Fn(&NewWindowRequest, &AppHandle) -> NewWindowDecision + Send + Sync + 'static,
    {
        self.hooks.new_window = Some(Box::new(f));
        self
    }

    /// Decides where a page may take the window it is in. Links, `location`
    /// assignments, forms and every redirect on the way all ask.
    ///
    /// A window shows only what was let into it:
    ///
    /// - the application's own origin
    /// - the origins the application loaded there itself (the start page,
    ///   [`AppInstance::create_window`](crate::AppInstance::create_window),
    ///   [`BrowserHandle::navigate`](crate::BrowserHandle::navigate) and the
    ///   redirects they lead to)
    /// - the origin [`on_new_window`](App::on_new_window) opened a popup to
    /// - the origins this hook allowed into it before
    ///
    /// A navigation to one of those proceeds without a hook or when it
    /// answers [`NavigationDecision::Default`]. For any other origin an
    /// `http` or `https` link the user clicked opens in the system's default
    /// browser. Anything else is refused and the window stays on its page.
    /// The application's own loads, going back and forward and frames inside
    /// a page never reach the hook.
    ///
    /// [`NavigationDecision::Allow`] loads the page and lets its origin into
    /// that window from then on (for example a sign-in provider the page
    /// sends the user to). [`NavigationDecision::Deny`] and
    /// [`NavigationDecision::OpenExternal`] narrow Kurogane's answer.
    /// Compare origins rather than strings.
    ///
    /// Runs on the UI thread before the navigation starts and must not
    /// block. A hook that panics refuses the navigation. A later call
    /// replaces an earlier one.
    ///
    /// ```no_run
    /// # use kurogane::{App, NavigationDecision, Origin};
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let sign_in = Origin::parse("https://accounts.example.com")?;
    /// App::url("https://app.example.com")
    ///     .on_navigation(move |navigation, _| {
    ///         if navigation.origin() == &sign_in {
    ///             NavigationDecision::Allow
    ///         } else {
    ///             NavigationDecision::Default
    ///         }
    ///     })
    ///     .run_or_exit();
    /// # Ok(())
    /// # }
    /// ```
    pub fn on_navigation<F>(mut self, f: F) -> Self
    where
        F: Fn(&NavigationRequest, &AppHandle) -> NavigationDecision + Send + Sync + 'static,
    {
        self.hooks.navigation = Some(Box::new(f));
        self
    }

    /// Sees each key the user presses in a window of the application's
    /// before the page and any shortcut do. Keys typed into Chromium's find
    /// bar reach it only for the shortcuts that close the window or quit;
    /// the find bar's other keys stay Chromium's. Decides where the key goes.
    ///
    /// The hook is asked about each key press and its repeats while held. It
    /// is never asked about a release or the character a key types.
    /// [`KeyDecision::Default`] lets the key go on in Kurogane's order on
    /// every OS. The shortcuts that close the window and quit (Ctrl+W and
    /// Cmd+Q on macOS) take it before the page sees it. Every other shortcut
    /// runs only after the page and only if the page does not prevent the
    /// key's default. [`KeyDecision::Consume`] takes the key from everyone
    /// else. No shortcut runs (Ctrl+W does not close the window and Ctrl+R
    /// does not reload) and the page sees neither the key, its character nor
    /// its release. [`KeyDecision::PageFirst`] gives the page the key first
    /// even for closing and quitting. Those then run only if the page lets
    /// the key through. It is for shortcuts and lets the page keep one from
    /// running (see its documentation).
    /// [`KeyPress::command`](crate::KeyPress::command) names the command a
    /// shortcut runs by whatever keys the OS gives it. Compare other keys
    /// with [`Modifiers::primary`](crate::Modifiers::primary) to match Ctrl
    /// on Windows and Linux and Cmd on macOS in one test. Mind
    /// [`KeyPress::in_editable_field`](crate::KeyPress::in_editable_field)
    /// so as not to take keys the user is typing.
    ///
    /// Runs on the UI thread for every key press and must be quick. A hook
    /// that panics lets the key through. DevTools' windows are not asked
    /// about. A later call replaces an earlier one.
    ///
    /// ```no_run
    /// # use kurogane::{App, ChromeCommand, KeyDecision};
    /// App::new("./dist")
    ///     .on_key(|key, _| {
    ///         // Ctrl+W (Cmd+W on macOS) does not close the window
    ///         if key.command() == Some(ChromeCommand::Close) {
    ///             KeyDecision::Consume
    ///         } else {
    ///             KeyDecision::Default
    ///         }
    ///     })
    ///     .run_or_exit();
    /// ```
    pub fn on_key<F>(mut self, f: F) -> Self
    where
        F: Fn(&KeyPress, &AppHandle) -> KeyDecision + Send + Sync + 'static,
    {
        self.hooks.key = Some(Box::new(f));
        self
    }

    /// Decides whether one of Chromium's commands runs. The hook hears the
    /// page-local commands Kurogane lets run from a key shortcut or the
    /// context menu (reload, find, print, zoom, editing, closing the window and
    /// DevTools).
    ///
    /// Kurogane refuses every other command first (Chromium's browser UI such
    /// as new windows, new tabs, history and bookmarks). The hook is never
    /// asked about those. It can refuse a command but never allow one.
    /// [`ChromeCommand`](crate::ChromeCommand) folds Chromium's commands by
    /// what the user asked for. Refusing
    /// [`ChromeCommand::DevTools`](crate::ChromeCommand::DevTools) refuses
    /// the shortcuts and the context menu's Inspect alike. A key the
    /// [`on_key`](App::on_key) hook consumed never becomes a command.
    ///
    /// Runs on the UI thread. A hook that panics refuses the command.
    /// DevTools' own commands are not asked about. A later call replaces an
    /// earlier one.
    ///
    /// ```no_run
    /// # use kurogane::{App, ChromeCommand, CommandDecision};
    /// App::new("./dist")
    ///     .on_chrome_command(|request, _| match request.command() {
    ///         // No DevTools and no reload in the shipped application
    ///         ChromeCommand::DevTools | ChromeCommand::Reload => CommandDecision::Refuse,
    ///         _ => CommandDecision::Default,
    ///     })
    ///     .run_or_exit();
    /// ```
    pub fn on_chrome_command<F>(mut self, f: F) -> Self
    where
        F: Fn(&ChromeCommandRequest, &AppHandle) -> CommandDecision + Send + Sync + 'static,
    {
        self.hooks.chrome_command = Some(Box::new(f));
        self
    }

    /// Decides where a file a page downloads is saved. A link the server
    /// answers with an attachment, a link with a `download` attribute and a
    /// `blob:` or `data:` export all download.
    ///
    /// Without a hook the user picks the place in the system's Save As
    /// dialog with the suggested name filled in. [`DownloadDecision::Default`]
    /// does the same. Nothing is saved if they cancel. No page writes to the
    /// disk unless the user picked the place. A window shows one dialog at a
    /// time. Chromium's own behavior (saving silently into the Downloads
    /// folder with nothing on screen) is never used.
    /// [`DownloadDecision::SaveTo`] saves at an absolute path the application
    /// chose without asking (for example its own exports into a folder of its
    /// own). [`DownloadDecision::Deny`] saves nothing.
    ///
    /// Every download a page starts reaches the hook including several at
    /// once. Chromium's prompt for multiple downloads never shows.
    ///
    /// Runs on the UI thread before the download starts and must not
    /// block. A hook that panics refuses the download. Downloads from
    /// DevTools are not asked about and always ask the user. A later call
    /// replaces an earlier one.
    ///
    /// ```no_run
    /// # use kurogane::{App, DownloadDecision, Origin};
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let exports = std::env::temp_dir().join("my-app-exports");
    /// let own = Origin::parse("app://app")?;
    /// App::new("./dist")
    ///     .on_download(move |download, _| {
    ///         if download.origin() == &own {
    ///             DownloadDecision::SaveTo(exports.join(download.suggested_name()))
    ///         } else {
    ///             DownloadDecision::Deny
    ///         }
    ///     })
    ///     .run_or_exit();
    /// # Ok(())
    /// # }
    /// ```
    pub fn on_download<F>(mut self, f: F) -> Self
    where
        F: Fn(&DownloadRequest, &AppHandle) -> DownloadDecision + Send + Sync + 'static,
    {
        self.hooks.download = Some(Box::new(f));
        self
    }

    /// Decides what a page may use only with consent (a camera, a microphone,
    /// the screen, the location, notifications, reading the clipboard and the
    /// rest of [`Permission`](crate::Permission)).
    ///
    /// The request is denied without a hook or when the hook answers
    /// [`PermissionDecision::Default`]. No page gets a device or a permission
    /// the application did not allow. Chromium's own prompt never shows in a
    /// window or an embedded browser. [`PermissionDecision::Allow`] grants
    /// everything the request asks for and [`PermissionDecision::Deny`] none
    /// of it. A page asking for a camera and a microphone together gets both
    /// or neither.
    ///
    /// The hook asks the user first by taking a
    /// [`PermissionResponder`](crate::PermissionResponder) with
    /// [`PermissionRequest::responder`] and answering
    /// [`PermissionDecision::Later`]. The page waits until the responder
    /// allows or denies from any thread. A responder dropped unanswered
    /// denies.
    ///
    /// Allowing [`Permission::ScreenVideo`](crate::Permission::ScreenVideo)
    /// lets the page record the whole screen. There is no picker.
    ///
    /// Chromium remembers its answer to a web site (http or https) in the
    /// profile whether granted or denied. The site's later requests get it
    /// without reaching the hook; [`AppHandle::forget_permissions`] makes them
    /// ask again. A camera, a microphone and the screen are never remembered.
    /// For the application's own pages nothing is remembered and a grant
    /// that must still hold after the request does not. Such a page is told
    /// yes for notifications and the location but cannot show a notification
    /// or read the location.
    ///
    /// Runs on the UI thread and must not block. A hook that panics
    /// denies. Requests from DevTools are not asked about and are denied. A
    /// later call replaces an earlier one.
    ///
    /// ```no_run
    /// # use kurogane::{App, Origin, Permission, PermissionDecision};
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let own = Origin::parse("app://app")?;
    /// App::new("./dist")
    ///     .on_permission(move |request, _| {
    ///         let devices = request
    ///             .permissions()
    ///             .iter()
    ///             .all(|kind| matches!(kind, Permission::Camera | Permission::Microphone));
    ///         if request.origin() == &own && devices {
    ///             PermissionDecision::Allow
    ///         } else {
    ///             PermissionDecision::Deny
    ///         }
    ///     })
    ///     .run_or_exit();
    /// # Ok(())
    /// # }
    /// ```
    pub fn on_permission<F>(mut self, f: F) -> Self
    where
        F: Fn(&PermissionRequest, &AppHandle) -> PermissionDecision + Send + Sync + 'static,
    {
        self.hooks.permission = Some(Box::new(f));
        self
    }

    /// Edits the menu a right-click opens.
    ///
    /// Kurogane builds its own menu rather than Chromium's. It is the same in
    /// a window and in an embedded browser:
    ///
    /// - in a text field the editing items (Undo, Redo, Cut, Copy, Paste,
    ///   Paste as plain text and Select all) under Chromium's spelling
    ///   suggestions and Add to dictionary on a misspelled word
    /// - Copy on a selection
    /// - nothing elsewhere
    /// - Inspect last in a debug build
    ///
    /// The hook gets that [`ContextMenu`](crate::ContextMenu) with what was
    /// right-clicked ([`ContextMenu::target`](crate::ContextMenu::target)
    /// names a link, an image, a selection or a text field). It may add,
    /// remove or reorder the menu's items. Items are Kurogane's own
    /// ([`StandardItem`](crate::StandardItem)), the application's
    /// ([`MenuItem::new`](crate::MenuItem::new); its choice goes to
    /// [`on_context_menu_command`](App::on_context_menu_command)),
    /// separators and submenus. A menu left empty does not show.
    ///
    /// A standard item whose command
    /// [`on_chrome_command`](App::on_chrome_command) refuses is left out and
    /// asked about again when chosen. Separators at an edge or next to
    /// another are not shown. Neither are submenus left empty. A page that draws
    /// its own menu calls `preventDefault()` on the `contextmenu` event. No
    /// menu of Kurogane's opens then.
    ///
    /// Runs on the UI thread as the menu opens and must not block. A hook
    /// that panics leaves Kurogane's menu. DevTools' menus are not
    /// asked about. A later call replaces an earlier one.
    ///
    /// ```no_run
    /// # use kurogane::{App, MenuItem};
    /// App::new("./dist")
    ///     .on_context_menu(|menu, _| {
    ///         if menu.target().link_url().is_some() {
    ///             menu.push(MenuItem::new("copy-link", "Copy link"));
    ///         }
    ///     })
    ///     .on_context_menu_command(|command, _| {
    ///         if command.id() == "copy-link" {
    ///             println!("copy {:?}", command.target().link_url());
    ///         }
    ///     })
    ///     .run_or_exit();
    /// ```
    pub fn on_context_menu<F>(mut self, f: F) -> Self
    where
        F: Fn(&mut ContextMenu, &AppHandle) + Send + Sync + 'static,
    {
        self.hooks.context_menu = Some(Box::new(f));
        self
    }

    /// Runs an item of the application's that the user chose from a
    /// context menu ([`MenuItem::new`](crate::MenuItem::new) in
    /// [`on_context_menu`](App::on_context_menu)) with what the menu was
    /// opened on. An item chosen after the document the menu was opened on
    /// went away (a page that navigated while its menu stayed open) runs
    /// nothing.
    ///
    /// Runs on the UI thread and must not block. A hook that panics is
    /// logged. A later call replaces an earlier one.
    pub fn on_context_menu_command<F>(mut self, f: F) -> Self
    where
        F: Fn(&ContextMenuCommand, &AppHandle) + Send + Sync + 'static,
    {
        self.hooks.context_menu_command = Some(Box::new(f));
        self
    }

    /// Hears each window of the application's close with which it is and
    /// where it was. That lets the application open it there again next time.
    ///
    /// Asked once each for the start window, every
    /// [`AppInstance::create_window`] window and every window a page opened
    /// as the application's. It is asked however the window closes (the
    /// user, the page, the application or Ctrl+C). Not for popups, DevTools
    /// or a browser embedded in the application's own window.
    /// [`WindowClosing::name`](crate::WindowClosing::name) is the name the
    /// window's options gave it. It is free for a new window from here on.
    /// [`WindowClosing::placement`](crate::WindowClosing::placement) is where
    /// it was and how it showed. Given back to [`WindowOptions::placement`]
    /// it opens the window as it was on a display that is still there.
    ///
    /// Runs on the UI thread as the window closes and before the
    /// application's last window ends it. Saving a small settings file here
    /// is fine; anything slow is not. A hook that panics is logged and the
    /// window closes as it would. A later call replaces an earlier one.
    ///
    /// ```no_run
    /// # use kurogane::{App, WindowOptions, WindowPlacement};
    /// # fn load(name: &str) -> Option<WindowPlacement> { None }
    /// # fn save(name: &str, placement: WindowPlacement) {}
    /// let mut main = WindowOptions::new().name("main").size(1100, 720);
    /// if let Some(placement) = load("main") {
    ///     main = main.placement(placement);
    /// }
    /// App::new("dist")
    ///     .window(main)
    ///     .on_window_closing(|closing, _| {
    ///         if let Some(name) = closing.name() {
    ///             save(name, closing.placement());
    ///         }
    ///     })
    ///     .run_or_exit();
    /// ```
    pub fn on_window_closing<F>(mut self, f: F) -> Self
    where
        F: Fn(&WindowClosing, &AppHandle) + Send + Sync + 'static,
    {
        self.hooks.window_closing = Some(Box::new(f));
        self
    }

    /// Decides whether a window asked to close does. The user asks with the
    /// close button, a shortcut, macOS's Quit or Ctrl+C and the application
    /// with [`AppHandle::close_all_windows`](crate::AppHandle::close_all_windows).
    ///
    /// [`CloseDecision::Keep`] keeps the window open for an application that
    /// asks its user first or runs on in the background. It closes the window
    /// later with [`BrowserHandle::close`](crate::BrowserHandle::close), which
    /// does not ask again. Without a hook or with [`CloseDecision::Default`]
    /// the window closes unless its page asks to stay
    /// ([`on_before_unload`](App::on_before_unload)).
    ///
    /// Quit and Ctrl+C ask every window before anything closes
    /// ([`CloseRequest::is_quit`]). The first one kept stops the end and the
    /// rest are not asked. A second Ctrl+C ends the application without
    /// asking.
    ///
    /// A close with `force`,
    /// [`AppHandle::shutdown`](crate::AppHandle::shutdown) and a page's
    /// `window.close()` do not ask. Nor do popups, DevTools or a browser in
    /// the application's own window.
    ///
    /// Runs on the UI thread and must not block. A hook that panics is logged
    /// and the window closes. A later call replaces an earlier one.
    ///
    /// ```no_run
    /// # use kurogane::{App, CloseDecision};
    /// App::new("dist")
    ///     .on_close_requested(|request, app| {
    ///         if request.is_quit() {
    ///             return CloseDecision::Default;
    ///         }
    ///         if let Some(page) = app.get_browser_handle(request.browser()) {
    ///             page.execute_javascript("dispatchEvent(new Event('close-requested'))", "", 0);
    ///         }
    ///         CloseDecision::Keep
    ///     })
    ///     .run_or_exit();
    /// ```
    pub fn on_close_requested<F>(mut self, f: F) -> Self
    where
        F: Fn(&CloseRequest, &AppHandle) -> CloseDecision + Send + Sync + 'static,
    {
        self.hooks.close_requested = Some(Box::new(f));
        self
    }

    /// Decides whether a page that cancels `beforeunload` stays. It is asked
    /// when its browser closes, reloads or navigates away.
    ///
    /// Chromium asks the user in a dialog of its own without a hook or when it
    /// answers [`UnloadDecision::Default`]. An application that asks in its own
    /// words answers [`UnloadDecision::Stay`], tells the page and closes the
    /// browser once it has an answer
    /// ([`BrowserHandle::close`](crate::BrowserHandle::close) with `force`).
    ///
    /// Chromium passes a page's `beforeunload` on only once the user has
    /// clicked or typed in the page. A page nobody touched closes without
    /// asking. A close with `force` and
    /// [`AppHandle::shutdown`](crate::AppHandle::shutdown) never ask. Nor do
    /// DevTools and Chromium's own pages.
    ///
    /// Runs on the UI thread and must not block. A hook that panics is logged
    /// and the default applies. A later call replaces an earlier one.
    ///
    /// ```no_run
    /// # use kurogane::{App, UnloadDecision};
    /// App::new("dist")
    ///     .on_before_unload(|unload, app| {
    ///         if unload.is_reload() {
    ///             return UnloadDecision::Leave;
    ///         }
    ///         if let Some(page) = app.get_browser_handle(unload.browser()) {
    ///             page.execute_javascript("dispatchEvent(new Event('close-requested'))", "", 0);
    ///         }
    ///         UnloadDecision::Stay
    ///     })
    ///     .run_or_exit();
    /// ```
    pub fn on_before_unload<F>(mut self, f: F) -> Self
    where
        F: Fn(&BeforeUnload, &AppHandle) -> UnloadDecision + Send + Sync + 'static,
    {
        self.hooks.before_unload = Some(Box::new(f));
        self
    }

    /// Answers the file choosers pages open. They are `<input type=file>` and
    /// the File System Access pickers (`showOpenFilePicker`,
    /// `showSaveFilePicker` and `showDirectoryPicker`).
    ///
    /// Chromium shows the system's file chooser without a hook or when it
    /// answers
    /// [`FileDialogDecision::Default`](crate::FileDialogDecision::Default).
    /// The hook can give the page files of its choosing instead
    /// ([`FileDialogDecision::Files`](crate::FileDialogDecision::Files)) for
    /// the page to read or cancel the dialog. The hook shows a picker of the
    /// application's own by taking a
    /// [`FileDialogResponder`](crate::FileDialogResponder) with
    /// [`FileDialogRequest::responder`](crate::FileDialogRequest::responder)
    /// and answering
    /// [`FileDialogDecision::Later`](crate::FileDialogDecision::Later). The
    /// page waits until the responder selects or cancels from any thread. A
    /// responder dropped unanswered cancels.
    ///
    /// Kurogane's own Save As dialog for a download is not asked about
    /// ([`App::on_download`] decides where a download goes). Neither are the
    /// dialogs of DevTools. Runs on the UI thread and must not block. A hook
    /// that panics cancels the dialog. A later call replaces an
    /// earlier one.
    ///
    /// ```no_run
    /// # use kurogane::{App, FileDialogDecision, FileDialogKind};
    /// let inbox = std::env::temp_dir().join("inbox.txt");
    /// App::new("./dist")
    ///     .on_file_dialog(move |request, _| match request.kind() {
    ///         // The page imports the inbox whatever the user would pick
    ///         FileDialogKind::Open => FileDialogDecision::Files(vec![inbox.clone()]),
    ///         _ => FileDialogDecision::Default,
    ///     })
    ///     .run_or_exit();
    /// ```
    pub fn on_file_dialog<F>(mut self, f: F) -> Self
    where
        F: Fn(&FileDialogRequest, &AppHandle) -> FileDialogDecision + Send + Sync + 'static,
    {
        self.hooks.file_dialog = Some(Box::new(f));
        self
    }

    /// Decides the drags that enter a browser embedded in the application's
    /// own window from another application (files from a file manager, a
    /// link or selected text).
    ///
    /// CEF asks only such a browser (Alloy style). A drag into one of
    /// Kurogane's own windows ([`App::window`],
    /// [`AppInstance::create_window`] or popups) is not asked about; its page
    /// gets the drop as a browser's would. Asked as the drag enters and
    /// before the page sees it. The hook sees the paths of the files dragged
    /// ([`DragEnter::files`](crate::DragEnter::files)); the page never
    /// does. A page gets a dropped file's name and contents only.
    /// [`DragDecision::Refuse`](crate::DragDecision::Refuse) keeps the drag
    /// from the page altogether and the pointer shows it cannot drop there.
    /// Without a hook or with
    /// [`DragDecision::Default`](crate::DragDecision::Default) the drag goes
    /// on to the page.
    ///
    /// Drags of DevTools and of a page's own content within the window are
    /// not asked about. Runs on the UI thread and must not block. A hook that
    /// panics refuses the drag. A later call replaces an earlier one.
    ///
    /// ```no_run
    /// # use kurogane::{App, DragDecision};
    /// # fn main() -> Result<(), kurogane::RuntimeError> {
    /// let runtime = App::new("./dist")
    ///     .on_drag_enter(|drag, _| {
    ///         let images = !drag.files().is_empty()
    ///             && drag.files().iter().all(|file| {
    ///                 file.extension().is_some_and(|ext| ext == "png" || ext == "jpg")
    ///             });
    ///         if images { DragDecision::Allow } else { DragDecision::Refuse }
    ///     })
    ///     .start_embedded()?;
    /// // Create the browser in the host's window with `create_child_browser`
    /// # runtime.shutdown();
    /// # Ok(())
    /// # }
    /// ```
    pub fn on_drag_enter<F>(mut self, f: F) -> Self
    where
        F: Fn(&DragEnter, &AppHandle) -> DragDecision + Send + Sync + 'static,
    {
        self.hooks.drag_enter = Some(Box::new(f));
        self
    }

    /// Hears a page's title change (its `<title>` as it loads or
    /// `document.title` set by a script).
    ///
    /// Kurogane titles a window after its page itself unless the window's
    /// options fixed a title ([`WindowOptions::title`]). The hook hears of
    /// every change either way including a popup's and an embedded
    /// browser's but not DevTools'. Runs on the UI thread and must not block. A
    /// hook that panics is logged. A later call replaces an earlier one.
    ///
    /// ```no_run
    /// # use kurogane::App;
    /// App::new("./dist")
    ///     .on_title_change(|change, _| println!("now {:?}", change.title()))
    ///     .run_or_exit();
    /// ```
    pub fn on_title_change<F>(mut self, f: F) -> Self
    where
        F: Fn(&TitleChange, &AppHandle) + Send + Sync + 'static,
    {
        self.hooks.title_change = Some(Box::new(f));
        self
    }

    /// Hears a page enter or leave fullscreen through `requestFullscreen()`
    /// and then `exitFullscreen()` or the user's Escape.
    ///
    /// A window enters and leaves fullscreen with its page by itself. The
    /// hook hears of it (to hide the application's own controls for
    /// example). Not for DevTools. Kurogane does not resize a browser
    /// embedded in the application's own window; the application sizes it.
    /// Runs on the UI thread and must not block. A hook that panics is
    /// logged. A later call replaces an earlier one.
    ///
    /// ```no_run
    /// # use kurogane::App;
    /// App::new("./dist")
    ///     .on_fullscreen_change(|change, _| println!("fullscreen: {}", change.is_fullscreen()))
    ///     .run_or_exit();
    /// ```
    pub fn on_fullscreen_change<F>(mut self, f: F) -> Self
    where
        F: Fn(&FullscreenChange, &AppHandle) + Send + Sync + 'static,
    {
        self.hooks.fullscreen_change = Some(Box::new(f));
        self
    }

    /// Sets the Chromium process sandbox policy.
    ///
    /// Defaults to [`SandboxMode::Disabled`].
    ///
    /// [`SandboxMode::Chromium`] is checked before CEF starts and fails with a
    /// [`RuntimeError`] when this platform or machine cannot support it. See
    /// [`SandboxMode::Chromium`] for the per-platform requirements.
    pub fn sandbox_mode(mut self, mode: SandboxMode) -> Self {
        self.sandbox_mode = mode;
        self
    }

    /// Overrides GPU backend selection.
    pub fn gpu_mode(mut self, mode: GpuMode) -> Self {
        self.gpu_mode = mode;
        self
    }

    /// Turns on the offscreen browsers
    /// [`AppInstance::create_offscreen_browser`](crate::AppInstance::create_offscreen_browser)
    /// creates.
    ///
    /// CEF takes windowless rendering at startup only. An application that
    /// creates no offscreen browser leaves it off.
    pub fn offscreen(mut self) -> Self {
        self.offscreen = true;
        self
    }

    /// Turns on the offscreen frames
    /// [`FrameSink::gpu_frames`](crate::FrameSink::gpu_frames) asks for in a
    /// ring of GPU textures on the GPU of `choice`. The offscreen browsers of
    /// [`App::offscreen`] come with it.
    ///
    /// Chromium takes its GPU at startup only. It runs on this one for the
    /// application's life including its windows.
    #[cfg(feature = "gpu-frames")]
    pub fn gpu_frames(mut self, choice: crate::GpuChoice) -> Self {
        self.gpu_frames = Some(choice);
        self.offscreen()
    }

    /// Overrides how cookies and saved passwords are protected at rest.
    ///
    /// Defaults to the platform credential store. `CredentialStorage::Basic`
    /// trades encryption for a fixed built-in key. That keeps unsigned builds
    /// and keyring-less hosts from prompting on every run.
    pub fn credential_storage(mut self, storage: CredentialStorage) -> Self {
        self.credential_storage = storage;
        self
    }

    /// Adds a Chromium flag with no value.
    ///
    /// The name is a Chromium switch name with or without its leading `--`
    /// or `-` (or `/` on Windows). On Windows it is case-insensitive as
    /// Chromium treats it. The flag overrides the runtime's own setting of
    /// the same switch; the feature lists only add (see
    /// [`App::chromium_flag_with_value`]) and are left as they are. A name
    /// holding `=` is logged and skipped; a value goes in
    /// [`App::chromium_flag_with_value`].
    ///
    /// The application's flags apply after Kurogane's own and in the order
    /// given.
    pub fn chromium_flag(mut self, name: impl Into<String>) -> Self {
        self.chromium_flags.push(ChromiumFlag::Present(name.into()));
        self
    }

    /// Adds a Chromium flag with a value.
    ///
    /// The name is read as [`App::chromium_flag`] reads it. The last value
    /// given for a switch wins even over the runtime's own value.
    /// `disable-features` and `enable-features` differ. Their value adds its
    /// features once each to the list after CEF's own, the ones the
    /// application was launched with and those given before. An
    /// `enable-features` entry in any form Chromium reads (`Name`,
    /// `Name:param/value`, `Name<Study` or `*Name`) turns back on a feature
    /// Kurogane turns off (see [`App::chromium_pref`]).
    ///
    /// ```no_run
    /// # use kurogane::App;
    /// // CEF's own disabled features stay disabled
    /// App::new("dist")
    ///     .chromium_flag_with_value("disable-features", "Translate,MediaRouter")
    ///     .run_or_exit();
    /// ```
    pub fn chromium_flag_with_value(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.chromium_flags
            .push(ChromiumFlag::WithValue(name.into(), value.into()));
        self
    }

    /// Removes a Chromium flag Kurogane would pass.
    ///
    /// The name is read as [`App::chromium_flag`] reads it. Kurogane then
    /// passes no such switch (neither one of its defaults nor one a setting
    /// such as [`App::gpu_mode`] sets nor one the application gave before).
    /// A flag given after sets it again. For `disable-features` or
    /// `enable-features` it drops Kurogane's entries and the application's
    /// earlier ones; CEF's own and the launch's stay. A switch the
    /// application was launched with stays and is logged.
    ///
    /// ```no_run
    /// # use kurogane::App;
    /// // Chrome's stack-sampling profiler Kurogane turns off
    /// App::new("dist")
    ///     .without_chromium_flag("disable-stack-profiler")
    ///     .run_or_exit();
    /// ```
    pub fn without_chromium_flag(mut self, name: impl Into<String>) -> Self {
        self.chromium_flags.push(ChromiumFlag::Removed(name.into()));
        self
    }

    /// Sets a Chromium preference.
    ///
    /// The name is Chromium's (`extensions.block_external_extensions` for
    /// example). It is the profile's preference when the profile has one of
    /// that name and else Chromium's global one. The value takes the place of
    /// Kurogane's own. A new profile starts with it. Chromium reads some
    /// preferences only as the profile starts; in a profile holding another
    /// value those change at the next start. A null value returns the
    /// preference to Chromium's default. A name Chromium does not have or a
    /// value it refuses is logged and skipped.
    ///
    /// Preferences are declarative. One set at an earlier start and given
    /// no more returns to Chromium's default.
    ///
    /// Kurogane turns off what an application rarely needs and Chromium
    /// would run anyway:
    ///
    /// | Preference | Kurogane's value |
    /// |---|---|
    /// | `download_bubble.partial_view_enabled` | `false` |
    /// | `extensions.block_external_extensions` | `true` |
    /// | `component_updates.component_updates_enabled` | `false` |
    /// | `network_time.network_time_queries_enabled` | `false` |
    ///
    /// It also turns off the features no preference gates (`AimEnabled`,
    /// `MediaRouter`, `SpareRendererForSitePerProcess` and
    /// `MacAppCodeSignClone`). An `enable-features` entry turns one back on
    /// (see [`App::chromium_flag_with_value`]). Nothing else gates Chrome's
    /// stack-sampling profiler. It is off through `--disable-stack-profiler`
    /// and [`App::without_chromium_flag`] turns it back on.
    ///
    /// ```no_run
    /// # use kurogane::App;
    /// // Widevine arrives as a component
    /// App::new("dist")
    ///     .chromium_pref("component_updates.component_updates_enabled", true)
    ///     .run_or_exit();
    /// ```
    pub fn chromium_pref(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.chromium_prefs.push((name.into(), value.into()));
        self
    }

    /// Initializes CEF and returns an AppInstance.
    ///
    /// In a Chromium helper process this never returns; see
    /// [Processes](App#processes).
    ///
    /// # Errors
    ///
    /// [`RuntimeError::InvalidConfiguration`] for every builder problem at
    /// once before anything starts. Any other variant for a startup failure.
    pub fn build(self) -> Result<AppInstance, RuntimeError> {
        self.launch(RuntimeMode::Views)
    }

    /// Starts the runtime in embedded mode.
    ///
    /// # Errors
    ///
    /// As [`App::build`].
    pub fn start_embedded(self) -> Result<AppInstance, RuntimeError> {
        self.launch(RuntimeMode::Embedded)
    }

    /// Checks the configuration and starts the runtime in `mode`.
    fn launch(mut self, mode: RuntimeMode) -> Result<AppInstance, RuntimeError> {
        if let Some(options) = &self.start_window {
            if mode == RuntimeMode::Embedded {
                self.problems.push(ConfigError::WindowWhenEmbedded);
            } else if let Some(problem) = options.problem() {
                self.problems
                    .push(ConfigError::InvalidWindowOptions(problem));
            }
        }
        if let Some(class) = &self.window_identity.class {
            if class.is_empty() {
                self.problems.push(ConfigError::InvalidWindowClass(
                    "a window class is not empty",
                ));
            } else if class.chars().any(char::is_control) {
                self.problems.push(ConfigError::InvalidWindowClass(
                    "a window class has no control character",
                ));
            }
        }
        // A PNG begins with its signature; CEF decodes the rest with each
        // window
        if let Some(png) = &self.window_identity.icon
            && !png.starts_with(b"\x89PNG\r\n\x1a\n")
        {
            self.problems.push(ConfigError::InvalidWindowIcon);
        }
        // CEF takes an absolute profile path; one relative to the working
        // directory would move with it
        if let Some(dir) = &self.profile_dir {
            if !dir.is_absolute() {
                self.problems.push(ConfigError::InvalidProfileDir(
                    "a profile directory is an absolute path",
                ));
            } else if self.profile_id.is_some() {
                self.problems.push(ConfigError::InvalidProfileDir(
                    "App::profile_id names a profile in Kurogane's place for profiles; give one or the other",
                ));
            }
        }
        self.check_configuration()?;

        let Self {
            source,
            sync_handlers,
            async_handlers,
            stream_handlers,
            acl,
            start_window,
            window_identity,
            profile_id,
            profile_dir,
            sandbox_mode,
            gpu_mode,
            offscreen,
            #[cfg(feature = "gpu-frames")]
            gpu_frames,
            credential_storage,
            chromium_flags,
            chromium_prefs,
            scheduler,
            on_second_instance,
            hooks,
            delegates,
            renderer_delegates,
            scheme_handlers,
            ..
        } = self;

        let rpc = RequestResponseSubsystem::new(sync_handlers, async_handlers);
        let event = EventSubsystem::new();
        let stream = StreamSubsystem::new(stream_handlers);
        let router = IpcRouter::new(rpc, event, stream, acl);

        let ResolvedFrontend {
            asset_root,
            start_url,
        } = resolver::resolve_for_process(&source)?;

        let spec = RuntimeSpec {
            mode,
            sandbox_mode,
            start_url,
            start_window: start_window.unwrap_or_default(),
            window_identity: window_identity.or_executable_class(),
            asset_root,
            profile_id,
            profile_dir,
            gpu_mode,
            offscreen,
            // The browser process finds the frame rings' GPU once before
            // Chromium starts on it; a helper process has no use for it
            #[cfg(feature = "gpu-frames")]
            gpu_adapter: gpu_frames
                .filter(|_| crate::runtime::is_browser_process())
                .map(crate::offscreen::find_gpu_adapter),
            credential_storage,
            chromium_flags,
            chromium_prefs,
            scheduler,
            on_second_instance,
            hooks: Arc::new(hooks),
            delegates,
            renderer_delegates,
            scheme_handlers,
        };

        crate::runtime::start(spec, router)
    }

    /// Starts the application and runs the message loop.
    ///
    /// # Errors
    ///
    /// As [`App::build`]. [`ConfigError::SchedulerWithRunLoop`] for a
    /// configured [`App::scheduler`]; [`App::run`] owns the message loop.
    pub fn run(mut self) -> Result<(), RuntimeError> {
        if self.scheduler.is_some() {
            self.problems.push(ConfigError::SchedulerWithRunLoop);
        }
        self.build()?.run()
    }

    /// Initializes the application without entering a message loop.
    pub fn start(self) -> Result<AppInstance, RuntimeError> {
        self.build()
    }

    /// Runs the application and terminates the process on failure after
    /// printing the error and each of its causes. Intended for binaries;
    /// libraries embedding the runtime should use run() instead.
    pub fn run_or_exit(self) {
        if let Err(e) = self.run() {
            use std::io::Write as _;
            // Report startup failure directly to stderr
            let mut stderr = std::io::stderr().lock();
            let _ = writeln!(stderr, "\nApplication failed to start:\n{e}\n");
            let mut cause = std::error::Error::source(&e);
            while let Some(error) = cause {
                let _ = writeln!(stderr, "Caused by: {error}");
                cause = error.source();
            }
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn json_noop(_: Value, _: &AppHandle) -> Result<Value, IpcError> {
        Ok(Value::Null)
    }

    fn binary_noop(_: &[u8], _: &AppHandle) -> Result<Vec<u8>, IpcError> {
        Ok(vec![])
    }

    fn async_noop(_: Value, r: Responder<Value>, _: &AppHandle) {
        r.resolve(Ok(Value::Null));
    }

    /// What a handler receives with a message from `app://app`.
    fn context() -> crate::ipc::IpcContext {
        crate::ipc::IpcContext::new(
            crate::ipc::document::Document::for_test(origin("app://app")),
            0,
        )
    }

    /// Returns whether `call` ended the application of the handle it was
    /// given. A shutdown with nothing open ends it at once.
    fn ends(call: impl FnOnce(&AppHandle)) -> bool {
        let handle = AppHandle::detached();
        call(&handle);
        handle.should_shutdown()
    }

    fn ignored() -> BinaryResponder {
        BinaryResponder::new(Box::new(|_| {}))
    }

    #[cfg(feature = "gpu-frames")]
    #[test]
    fn gpu_frames_turn_offscreen_browsers_on() {
        let app = App::new("./dist").gpu_frames(crate::GpuChoice::HighPerformance);
        assert!(app.offscreen);
    }

    #[test]
    fn handlers_use_the_handle_they_are_called_with() {
        let app = App::new("./dist")
            .command("json", |_: Value, handle: &AppHandle| {
                handle.shutdown();
                Ok(Value::Null)
            })
            .binary_command("bytes", |_: &[u8], handle: &AppHandle| {
                handle.shutdown();
                Ok(Vec::new())
            })
            .async_command(
                "json-later",
                |_: Value, _: Responder<Value>, handle: &AppHandle| handle.shutdown(),
            )
            .async_binary_command(
                "bytes-later",
                |_: Vec<u8>, _: BinaryResponder, handle: &AppHandle| handle.shutdown(),
            )
            .stream_h("stream", |handle: &AppHandle| {
                handle.shutdown();
                NoopStream
            })
            .on_second_instance(|_: &SecondInstance, handle: &AppHandle| handle.shutdown())
            .on_new_window(|_: &NewWindowRequest, handle: &AppHandle| {
                handle.shutdown();
                NewWindowDecision::Default
            })
            .on_navigation(|_: &NavigationRequest, handle: &AppHandle| {
                handle.shutdown();
                NavigationDecision::Default
            })
            .on_key(|_: &KeyPress, handle: &AppHandle| {
                handle.shutdown();
                KeyDecision::Default
            })
            .on_chrome_command(|_: &ChromeCommandRequest, handle: &AppHandle| {
                handle.shutdown();
                CommandDecision::Default
            })
            .on_download(|_: &DownloadRequest, handle: &AppHandle| {
                handle.shutdown();
                DownloadDecision::Default
            });

        assert!(ends(|h| {
            app.sync_handlers["json"](b"", h, context()).unwrap();
        }));
        assert!(ends(|h| {
            app.sync_handlers["bytes"](b"", h, context()).unwrap();
        }));
        assert!(ends(|h| app.async_handlers["json-later"](
            b"",
            ignored(),
            h,
            context()
        )));
        assert!(ends(|h| app.async_handlers["bytes-later"](
            b"",
            ignored(),
            h,
            context()
        )));
        assert!(ends(|h| drop(app.stream_handlers["stream"](h))));
        let launch = SecondInstance {
            args: Vec::new(),
            switches: HashMap::new(),
            working_dir: None,
        };
        let hook = app.on_second_instance.as_ref().expect("registered");
        assert!(ends(|h| hook(&launch, h)));
        let request = NewWindowRequest::new("about:blank", "app://app/");
        let hook = app.hooks.new_window.as_ref().expect("registered");
        assert!(ends(|h| {
            hook(&request, h);
        }));
        let navigation = NavigationRequest::new(
            "app://app/b.html".into(),
            Origin::from_url("app://app/"),
            false,
            false,
        );
        let hook = app.hooks.navigation.as_ref().expect("registered");
        assert!(ends(|h| {
            hook(&navigation, h);
        }));
        let event = tanso::KeyEvent {
            windows_key_code: 0x57,
            character: u16::from(b'w'),
            ..Default::default()
        };
        let press = KeyPress::from_cef(&event, None);
        let hook = app.hooks.key.as_ref().expect("registered");
        assert!(ends(|h| {
            hook(&press, h);
        }));
        let command = ChromeCommandRequest::new(crate::ChromeCommand::Reload, None);
        let hook = app.hooks.chrome_command.as_ref().expect("registered");
        assert!(ends(|h| {
            hook(&command, h);
        }));
        let download = DownloadRequest::new(
            "app://app/a.txt".into(),
            "app://app/",
            "a.txt".into(),
            "text/plain".into(),
            None,
        );
        let hook = app.hooks.download.as_ref().expect("registered");
        assert!(ends(|h| {
            hook(&download, h);
        }));
    }

    #[test]
    fn a_second_instance_reads_switches_as_chromium_parsed_them() {
        let launch = SecondInstance {
            args: vec!["notes.txt".to_owned()],
            switches: HashMap::from([
                ("new-window".to_owned(), String::new()),
                ("theme".to_owned(), "dark".to_owned()),
            ]),
            working_dir: None,
        };

        assert_eq!(launch.switch("new-window"), Some(""));
        assert_eq!(launch.switch("theme"), Some("dark"));
        assert_eq!(launch.switch("notes.txt"), None);

        // Chromium stores them lowercased on Windows and looks them up that way
        #[cfg(target_os = "windows")]
        assert_eq!(launch.switch("New-Window"), Some(""));
    }

    struct NoopStream;

    impl crate::ipc::StreamHandler for NoopStream {
        fn on_chunk(&mut self, _: &[u8], _: &crate::ipc::StreamResponder) -> Result<(), IpcError> {
            Ok(())
        }
    }

    struct NoScheme;

    impl SchemeHandler for NoScheme {
        fn create(
            &self,
            _: Option<&mut Browser>,
            _: Option<&mut Frame>,
            _: &mut Request,
        ) -> Option<ResourceHandler> {
            None
        }
    }

    fn duplicate(name: &str) -> Vec<ConfigError> {
        vec![ConfigError::DuplicateHandler(name.to_owned())]
    }

    fn origin(text: &str) -> Origin {
        Origin::parse(text).unwrap()
    }

    #[test]
    fn every_handler_kind_shares_one_namespace() {
        let cases = [
            App::new("./dist")
                .command("x", json_noop)
                .command("x", json_noop),
            App::new("./dist")
                .binary_command("x", binary_noop)
                .binary_command("x", binary_noop),
            App::new("./dist")
                .command("x", json_noop)
                .binary_command("x", binary_noop),
            App::new("./dist")
                .binary_command("x", binary_noop)
                .command("x", json_noop),
            App::new("./dist")
                .command("x", json_noop)
                .async_command("x", async_noop),
            App::new("./dist")
                .async_command("x", async_noop)
                .command("x", json_noop),
            App::new("./dist")
                .async_command("x", async_noop)
                .binary_command("x", binary_noop),
            App::new("./dist")
                .stream("x", || NoopStream)
                .stream("x", || NoopStream),
            App::new("./dist")
                .stream("x", || NoopStream)
                .command("x", json_noop),
            App::new("./dist")
                .command("x", json_noop)
                .stream("x", || NoopStream),
            App::new("./dist")
                .stream("x", || NoopStream)
                .async_command("x", async_noop),
        ];
        for app in cases {
            assert_eq!(app.problems, duplicate("x"));
        }
    }

    #[test]
    fn build_reports_problems_before_starting_anything() {
        let result = App::new("./dist")
            .command("x", json_noop)
            .command("x", json_noop)
            .build();
        match result {
            Err(RuntimeError::InvalidConfiguration(problems)) => {
                assert_eq!(problems, duplicate("x"))
            }
            Err(other) => panic!("expected a configuration error, got: {other}"),
            Ok(_) => panic!("a misconfigured app must not start"),
        }
    }

    #[test]
    fn a_profile_dir_is_absolute_and_the_only_name_for_the_profile() {
        let problems = |app: App| match app.build() {
            Err(RuntimeError::InvalidConfiguration(problems)) => problems,
            Err(other) => panic!("expected a configuration error, got: {other}"),
            Ok(_) => panic!("a misconfigured app must not start"),
        };
        assert!(matches!(
            problems(App::new("./dist").profile_dir("profile"))[..],
            [ConfigError::InvalidProfileDir(_)]
        ));
        let absolute = std::env::temp_dir().join("kurogane-profile");
        assert!(matches!(
            problems(
                App::new("./dist")
                    .profile_dir(&absolute)
                    .profile_id("notes")
            )[..],
            [ConfigError::InvalidProfileDir(_)]
        ));
    }

    #[test]
    fn window_settings_no_window_can_have_are_refused_before_anything_starts() {
        let problems = |app: App, embedded: bool| {
            let result = if embedded {
                app.start_embedded()
            } else {
                app.build()
            };
            match result {
                Err(RuntimeError::InvalidConfiguration(problems)) => problems,
                Err(other) => panic!("expected a configuration error, got: {other}"),
                Ok(_) => panic!("a misconfigured app must not start"),
            }
        };
        let window = || crate::WindowOptions::new().title("x");
        assert_eq!(
            problems(App::new("./dist").window(window()), true),
            vec![ConfigError::WindowWhenEmbedded]
        );
        assert!(matches!(
            problems(
                App::new("./dist").window(window().size(800, 600).min_size(900, 1)),
                false
            )[..],
            [ConfigError::InvalidWindowOptions(_)]
        ));
        assert!(matches!(
            problems(App::new("./dist").window(window().name("")), false)[..],
            [ConfigError::InvalidWindowOptions(_)]
        ));
        for class in ["", "notes\n"] {
            assert!(
                matches!(
                    problems(App::new("./dist").window_class(class), false)[..],
                    [ConfigError::InvalidWindowClass(_)]
                ),
                "{class:?}"
            );
        }
        for icon in [&b""[..], b"GIF89a", b"\x89PNG\r\n"] {
            assert_eq!(
                problems(App::new("./dist").window_icon(icon), false),
                vec![ConfigError::InvalidWindowIcon],
                "{icon:?}"
            );
        }
    }

    #[test]
    fn run_refuses_a_scheduler() {
        let result = App::new("./dist").scheduler(|_| {}).run();
        match result {
            Err(RuntimeError::InvalidConfiguration(problems)) => {
                assert_eq!(problems, vec![ConfigError::SchedulerWithRunLoop])
            }
            Err(other) => panic!("expected a configuration error, got: {other}"),
            Ok(()) => panic!("App::run must refuse a scheduler"),
        }
    }

    #[test]
    fn a_pump_request_is_due_after_its_delay() {
        let now = Instant::now();
        let delay = Duration::from_millis(40);

        assert_eq!(PumpRequest::Now.deadline(now), now);
        assert_eq!(PumpRequest::After(delay).deadline(now), now + delay);
        // Past what an Instant holds the deadline is now; pumping early is safe
        assert_eq!(PumpRequest::After(Duration::MAX).deadline(now), now);

        // Copy and Eq let a host keep a request and compare it
        let request = PumpRequest::After(delay);
        let kept = request;
        assert_eq!(request, kept);
    }

    #[test]
    fn scheme_names_are_validated() {
        let app = App::new("./dist")
            .register_scheme("app", NoScheme)
            .register_scheme("1data", NoScheme)
            .register_scheme("data", NoScheme)
            .register_scheme("data", NoScheme);
        assert!(matches!(
            app.problems.as_slice(),
            [
                ConfigError::InvalidScheme { .. },
                ConfigError::InvalidScheme { .. },
                ConfigError::DuplicateScheme(name),
            ] if name == "data"
        ));
        assert_eq!(app.scheme_handlers.len(), 1);
    }

    fn empty_filesystem() -> FilesystemBuilder {
        crate::capability::Filesystem::builder()
    }

    /// A configuration the builder rejects on any machine.
    fn rejected_filesystem() -> FilesystemBuilder {
        let mut builder = crate::capability::Filesystem::builder();
        let scope = builder.scope("data", |_| {});
        builder.grant(Origin::OPAQUE, scope, crate::capability::FsAccess::READ);
        builder
    }

    #[test]
    fn a_rejected_filesystem_is_reported_before_starting_anything() {
        let result = App::new("./dist").filesystem(rejected_filesystem()).build();

        assert!(matches!(
            result,
            Err(RuntimeError::InvalidFilesystem(FsConfigError::OpaqueOrigin))
        ));
    }

    #[test]
    fn helper_processes_open_no_filesystem_roots() {
        // The builder would fail if it were built; a clean helper means nothing
        // was opened. Nothing is registered to serve either
        let helper = App::new("./dist").install_filesystem(rejected_filesystem(), false);

        assert!(helper.filesystem_error.is_none());
        assert!(
            !helper
                .async_handlers
                .keys()
                .any(|name| name.starts_with("fs."))
        );
    }

    #[test]
    fn filesystem_registers_every_fs_command() {
        let app = App::new("./dist").filesystem(empty_filesystem());
        for command in crate::capability::policy::FsCommand::ALL {
            assert!(
                app.async_handlers.contains_key(command.name()),
                "{}",
                command.name()
            );
        }
        let bare = App::new("./dist");
        assert!(
            !bare
                .async_handlers
                .keys()
                .any(|name| name.starts_with("fs."))
        );
    }

    #[test]
    fn fs_names_clash_with_other_handlers_in_either_order() {
        let after = App::new("./dist")
            .filesystem(empty_filesystem())
            .command("fs.read_file", json_noop);
        assert_eq!(after.problems, duplicate("fs.read_file"));
        let before = App::new("./dist")
            .binary_command("fs.size", binary_noop)
            .filesystem(empty_filesystem());
        assert_eq!(before.problems, duplicate("fs.size"));
    }

    #[test]
    fn acl_rules_cannot_name_capability_commands() {
        let permitted_after = App::new("./dist")
            .filesystem(empty_filesystem())
            .permit("fs.read_file", [origin("app://app")]);
        assert_eq!(
            permitted_after.problems,
            vec![ConfigError::CapabilityCommand("fs.read_file".to_owned())]
        );
        let permitted_before = App::new("./dist")
            .permit_all("fs.write_file")
            .filesystem(empty_filesystem());
        assert_eq!(
            permitted_before.problems,
            vec![ConfigError::CapabilityCommand("fs.write_file".to_owned())]
        );
    }

    #[test]
    fn the_opaque_origin_cannot_be_permitted() {
        let app = App::new("./dist")
            .permit("ping", [Origin::OPAQUE])
            .permit_event("tick", [Origin::OPAQUE]);
        assert_eq!(
            app.problems,
            vec![
                ConfigError::OpaqueOrigin("ping".to_owned()),
                ConfigError::OpaqueOrigin("tick".to_owned()),
            ]
        );
    }

    #[test]
    fn event_rules_are_recorded_separately_from_commands() {
        let app = App::new("./dist")
            .permit_event("tick", [origin("app://app")])
            .permit_event_all("public")
            .deny_unlisted();
        assert!(app.problems.is_empty());
        assert!(app.acl.allows_event("tick", &origin("app://app")));
        assert!(
            !app.acl
                .allows_event("tick", &origin("https://evil.example"))
        );
        assert!(
            app.acl
                .allows_event("public", &origin("https://evil.example"))
        );
        assert!(!app.acl.allows("tick", &origin("app://app")));
    }
}
