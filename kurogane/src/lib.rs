//! A composable Chromium runtime for Rust.
//!
//! Build high-performance, GPU-accelerated desktop applications on Chromium or
//! embed it directly into existing applications.
//!
//! See <https://kurogane-rs.org/docs> for guides, concepts and the API reference.

#![deny(unused_must_use)]
#![deny(unused_variables)]
#![deny(dead_code)]

mod pump;
mod runtime;
mod spec;
mod acl;
mod app;
mod cef_app;
mod browser;
mod browser_registry;
mod window_registry;
mod registry;
mod window;
mod window_options;
mod window_closing;
mod before_unload;
mod close_request;
mod cef_string;
mod client;
mod hooks;
mod destination;
mod new_window;
mod offscreen;
mod navigation;
mod keyboard;
mod keys;
mod shortcuts;
mod downloads;
mod permissions;
mod file_dialog;
mod drag;
mod page_events;
mod external;
mod chrome_commands;
mod context_menu;
mod scheme;
mod error;
mod fs;
mod resources;
mod chromium_defaults;
mod chromium_flags;
mod sandbox;
mod gpu;
mod credentials;
mod ipc;
mod bridge;
pub mod capability;

mod platform;

pub use runtime::{AppInstance, AppHandle, BrowserBounds, BrowserHandle};
pub use window_options::{WindowOptions, WindowPlacement, WindowState};
pub use window_closing::WindowClosing;
pub use runtime::is_browser_process;
pub use browser_registry::{BrowserId, BrowserMetadata, BrowserType, Rendering};
pub use window_registry::{WindowId, WindowMetadata};
pub use gpu::GpuMode;
pub use credentials::CredentialStorage;
pub use spec::SandboxMode;
pub use scheme::{SchemeHandler, resource_handler_from_bytes};
pub use error::{CefLocation, ConfigError, RuntimeError};
pub use acl::{Origin, OriginError};
pub use app::App;
pub use resources::resource_dir;
/// Window-handle traits [`AppInstance::create_child_browser`] takes at the
/// version Kurogane uses. A host passes its window as it is.
pub use raw_window_handle;
/// CEF bindings (tanso) at the revision Kurogane is built with.
pub use tanso;

/// What Kurogane's macros expand to. Not a public API.
#[doc(hidden)]
pub mod __private {
    #[cfg(target_os = "windows")]
    pub use crate::sandbox::windows::enter;
}

// What handlers take and return
pub use crate::ipc::{BinaryResponder, ErrorCode, IpcError, Responder, StreamHandler, StreamResponder};
pub use app::{PumpRequest, ClientAppBrowserDelegate, ClientAppRendererDelegate, SecondInstance};
pub use new_window::{NewWindowDecision, NewWindowKind, NewWindowRequest};
#[cfg(target_os = "linux")]
pub use offscreen::DmabufPlane;
#[cfg(feature = "gpu-frames")]
pub use offscreen::{
    GpuAdapter, GpuChoice, GpuFrame, GpuFrames, GpuFramesError, GpuFramesErrorKind, SlotId,
};
pub use offscreen::{
    CursorImage, FrameSink, InputPurpose, KeyInput, Layer, MouseCursor, OffscreenBrowser,
    OffscreenEvent, OffscreenEvents, OffscreenOptions, Pacing, PixelFrame, PixelRect,
    PointerButton, SharedTextureFrame, TextureFormat, WheelDelta,
};
pub use navigation::{NavigationDecision, NavigationRequest};
pub use before_unload::{BeforeUnload, UnloadDecision};
pub use close_request::{CloseDecision, CloseRequest};
pub use keyboard::{LogicalKey, PhysicalCode};
pub use keys::{KeyDecision, KeyPress, Modifiers};
pub use chrome_commands::{ChromeCommand, ChromeCommandRequest, CommandDecision};
pub use downloads::{DownloadDecision, DownloadRequest};
pub use permissions::{Permission, PermissionDecision, PermissionRequest, PermissionResponder};
pub use file_dialog::{FileDialogDecision, FileDialogKind, FileDialogRequest, FileDialogResponder};
pub use drag::{DragDecision, DragEnter};
pub use page_events::{FullscreenChange, TitleChange};
pub use context_menu::{
    AppItem, ContextMenu, ContextMenuCommand, ContextMenuTarget, MediaKind, MenuItem, StandardItem,
    Submenu,
};
