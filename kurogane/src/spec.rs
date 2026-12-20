use crate::app::{
    ClientAppBrowserDelegate, ClientAppRendererDelegate, PumpScheduler, SecondInstanceHandler,
};
use crate::chromium_flags::ChromiumFlag;
use crate::fs::CanonicalRoot;
use crate::credentials::CredentialStorage;
use crate::gpu::GpuMode;
use crate::hooks::Hooks;
use crate::scheme::CustomScheme;
use crate::window::WindowIdentity;
use crate::window_options::WindowOptions;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeMode {
    Views,
    Embedded,
}

/// Chromium process sandbox policy.
///
/// Selected with [`App::sandbox_mode`](crate::App::sandbox_mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum SandboxMode {
    /// Chromium without its helper-process sandbox.
    ///
    /// CEF is initialized with `no_sandbox=1` and the platform's
    /// sandbox-disabling switches are set.
    #[default]
    Disabled,

    /// Renderer, GPU and utility processes inside Chromium's sandbox.
    ///
    /// Startup fails unless the platform supports it:
    /// - Linux: unprivileged user namespaces or a root-owned setuid
    ///   `chrome-sandbox` helper.
    /// - macOS: the app runs from a `.app` bundle so each helper can enter
    ///   its seatbelt sandbox before CEF initializes.
    /// - Windows: CEF's bootstrap executable loads the app and brokers the
    ///   sandbox. See [`sandbox_entry!`](crate::sandbox_entry).
    Chromium,
}

/// Immutable startup intent for the runtime.
#[derive(Clone)]
pub(crate) struct RuntimeSpec {
    pub mode: RuntimeMode,
    pub sandbox_mode: SandboxMode,
    pub start_url: String,
    /// How the start window opens. Embedded mode has none and ignores it.
    pub start_window: WindowOptions,
    /// What the system shows of every window Kurogane opens.
    pub window_identity: WindowIdentity,
    pub asset_root: Option<CanonicalRoot>,
    pub profile_id: Option<String>,
    /// Profile directory the application chose (App::profile_dir).
    pub profile_dir: Option<std::path::PathBuf>,
    pub gpu_mode: GpuMode,
    /// Whether offscreen browsers are on (App::offscreen).
    pub offscreen: bool,
    /// GPU of the frame rings (App::gpu_frames) found as the browser process
    /// starts.
    #[cfg(feature = "gpu-frames")]
    pub gpu_adapter: Option<Result<crate::GpuAdapter, crate::GpuFramesError>>,
    pub credential_storage: CredentialStorage,
    pub chromium_flags: Vec<ChromiumFlag>,
    /// Chromium preferences the application sets in place of Kurogane's own.
    pub chromium_prefs: Vec<(String, serde_json::Value)>,
    pub scheduler: Option<PumpScheduler>,
    pub on_second_instance: Option<SecondInstanceHandler>,
    /// Only strong reference to the hooks. See [`crate::hooks`].
    pub hooks: Arc<Hooks>,
    pub delegates: Vec<Arc<dyn ClientAppBrowserDelegate>>,
    pub renderer_delegates: Vec<Arc<dyn ClientAppRendererDelegate>>,
    pub scheme_handlers: Vec<CustomScheme>,
}
