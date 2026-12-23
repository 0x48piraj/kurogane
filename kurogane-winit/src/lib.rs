//! Offscreen Kurogane browsers in winit windows.
//!
//! A [`Pump`] runs Kurogane in a winit loop. A [`Pane`] places an offscreen
//! browser in a window and hands it the window's input. The conversions under
//! both turn winit's keys, modifiers, buttons and wheel into Kurogane's and
//! the page's cursors and IME purposes into winit's.
//!
//! ```no_run
//! use std::error::Error;
//! use std::sync::Arc;
//!
//! use kurogane::{App, AppInstance, FrameSink, OffscreenOptions, PixelRect};
//! use kurogane_winit::{Pane, Pump, Wake};
//! use winit::application::ApplicationHandler;
//! use winit::event::WindowEvent;
//! use winit::event_loop::{ActiveEventLoop, EventLoop};
//! use winit::window::{Window, WindowId};
//!
//! enum UserEvent {
//!     Kurogane(Wake),
//! }
//!
//! struct Host {
//!     runtime: AppInstance,
//!     pump: Pump,
//!     page: Option<(Arc<Window>, Pane)>,
//! }
//!
//! impl Host {
//!     /// Opens the window and its page.
//!     fn open(&mut self, event_loop: &ActiveEventLoop) -> Result<(), Box<dyn Error>> {
//!         let window = Arc::new(event_loop.create_window(Window::default_attributes())?);
//!         let size = window.inner_size();
//!         let options = OffscreenOptions::new(size.width, size.height, window.scale_factor())
//!             .frames(FrameSink::pixels(|_frame| { /* the host draws the frame */ }))
//!             .wake(self.pump.browser_wake());
//!         let browser = self
//!             .runtime
//!             .create_offscreen_browser("app://app/index.html", options)?;
//!         let rect = PixelRect { x: 0, y: 0, width: size.width, height: size.height };
//!         let pane = Pane::new(Arc::clone(&window), browser, rect);
//!         self.page = Some((window, pane));
//!         Ok(())
//!     }
//! }
//!
//! impl ApplicationHandler<UserEvent> for Host {
//!     fn resumed(&mut self, event_loop: &ActiveEventLoop) {
//!         if let Err(problem) = self.open(event_loop) {
//!             eprintln!("the page could not open: {problem}");
//!             event_loop.exit();
//!         }
//!     }
//!
//!     fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
//!         let UserEvent::Kurogane(wake) = event;
//!         self.pump.wake(&self.runtime, wake);
//!         // Windows' own move and size loops call no about_to_wait
//!         if let Some((_, pane)) = &mut self.page {
//!             for _event in pane.answer(event_loop) { /* tooltips, closes */ }
//!         }
//!     }
//!
//!     fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
//!         let Some((_, pane)) = &mut self.page else { return };
//!         if !pane.window_event(&event) && matches!(event, WindowEvent::CloseRequested) {
//!             self.runtime.handle().close_all_browsers(true);
//!         }
//!     }
//!
//!     fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
//!         self.pump.about_to_wait(&self.runtime, event_loop);
//!         if let Some((_, pane)) = &mut self.page {
//!             for _event in pane.answer(event_loop) { /* tooltips, closes */ }
//!         }
//!     }
//! }
//!
//! fn main() -> Result<(), Box<dyn Error>> {
//!     // Kurogane starts before winit's loop as macOS requires
//!     let pump = Pump::new();
//!     let runtime = App::new("dist")
//!         .offscreen()
//!         .scheduler(pump.scheduler())
//!         .start_embedded()?;
//!     let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
//!     pump.connect(event_loop.create_proxy(), UserEvent::Kurogane);
//!
//!     let mut host = Host { runtime, pump, page: None };
//!     event_loop.run_app(&mut host)?;
//!     Ok(())
//! }
//! ```

mod cursor;
mod ime;
mod keys;
mod locks;
#[cfg(windows)]
mod modal;
mod pane;
mod pointer;
mod pump;

pub use cursor::{cursor_icon, custom_cursor};
pub use ime::ime_purpose;
pub use keys::{key_input, logical_key, modifiers, physical_code};
pub use pane::Pane;
pub use pointer::{pointer_button, wheel_delta};
pub use pump::{Pump, Wake};
