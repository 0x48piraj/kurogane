//! Chromium offscreen in a winit window with its frames drawn by wgpu.
//!
//! The browser has no window. Its frames go to Kurogane's frame ring.
//! kurogane-wgpu turns each one into a texture on the window's device. The
//! loop draws the newest over the whole window (one pixel to a pixel).
//!
//! kurogane-winit pumps Chromium inside winit's loop and hands the pane the
//! window's pointer, keys and IME. The page's cursor shows on the window. The
//! loop redraws only when a new frame comes.
//!
//! KUROGANE_PUMP_STATS=1 prints the frames taken, the pumps and Chromium's
//! requests for one every second.

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use kurogane::{
    AppInstance, FrameSink, GpuAdapter, GpuChoice, GpuFrames, OffscreenEvent, OffscreenOptions,
    PixelRect, SlotId,
};
use kurogane_suite::embedding;
use kurogane_wgpu::{Frame, Frames};
use kurogane_winit::{Pane, Pump, Wake};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop, OwnedDisplayHandle};
use winit::window::{Window, WindowId};

/// Draws a frame one texel to a pixel from the window's top-left corner.
const DRAW: &str = r#"
@group(0) @binding(0) var frame: texture_2d<f32>;

@vertex
fn vs(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let x = f32((index << 1u) & 2u);
    let y = f32(index & 2u);
    return vec4f(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
}

@fragment
fn fs(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let texel = vec2u(position.xy);
    if any(texel >= textureDimensions(frame)) {
        return vec4f(0.0);
    }
    return textureLoad(frame, texel, 0);
}
"#;

/// Loop's user events (only Kurogane's wakes here).
enum UserEvent {
    Kurogane(Wake),
}

/// Loop's state on the main thread.
struct Host {
    runtime: AppInstance,
    pump: Pump,
    /// Window and the browser in it once the loop runs.
    view: Option<View>,
    stats: Option<Stats>,
}

/// Frames taken, pumps and Chromium's requests over a second for
/// KUROGANE_PUMP_STATS.
struct Stats {
    requests: Arc<AtomicU32>,
    since: Instant,
    frames: u32,
    /// Pump's count as the second began.
    pumps: u64,
}

impl Stats {
    /// Prints the second's counts once it has passed. `pumps` is the pump's
    /// count now.
    fn report(&mut self, pumps: u64) {
        let elapsed = self.since.elapsed();
        if elapsed < Duration::from_secs(1) {
            return;
        }
        println!(
            "pump-stats: {} frames, {} pumps, {} requests in {} ms",
            self.frames,
            pumps - self.pumps,
            self.requests.swap(0, Ordering::Relaxed),
            elapsed.as_millis()
        );
        self.since = Instant::now();
        self.frames = 0;
        self.pumps = pumps;
    }
}

/// Window, its device and the browser drawn on it.
struct View {
    window: Arc<Window>,
    gpu: Gpu,
    pane: Pane,
    frames: Frames,
    /// Ring whose slots the bind groups follow.
    ring: GpuFrames,
    /// Bind group of each slot the ring still holds.
    bindings: HashMap<SlotId, wgpu::BindGroup>,
    /// Frame on the window and its bind group.
    shown: Option<(Frame, wgpu::BindGroup)>,
}

/// Window's surface and the device on the browser's GPU.
struct Gpu {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
}

impl ApplicationHandler<UserEvent> for Host {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.view.is_some() {
            return;
        }
        match View::new(event_loop, &self.runtime, &self.pump) {
            Ok(view) => self.view = Some(view),
            Err(e) => {
                eprintln!("the window could not show the browser: {e}");
                // The pump ends the loop once the closed browser lets Kurogane
                // shut down
                self.runtime.handle().close_all_browsers(true);
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Kurogane(wake) => self.pump.wake(&self.runtime, wake),
        }
        // Windows' own move and size loops call no about_to_wait
        self.serve(event_loop);
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(view) = &mut self.view else {
            return;
        };
        if view.pane.window_event(&event) {
            return;
        }
        match event {
            WindowEvent::CloseRequested => self.runtime.handle().close_all_browsers(true),
            WindowEvent::Resized(size) => {
                view.gpu.resize(size);
                view.pane.set_rect(filling(size));
            }
            WindowEvent::RedrawRequested => view.draw(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.pump.about_to_wait(&self.runtime, event_loop);
        self.serve(event_loop);
    }
}

impl Host {
    /// Answers the pane's events and takes the newest frame.
    fn serve(&mut self, event_loop: &ActiveEventLoop) {
        let Some(view) = &mut self.view else {
            return;
        };
        for event in view.pane.answer(event_loop) {
            match event {
                OffscreenEvent::Tooltip(Some(text)) => println!("tooltip: {text}"),
                OffscreenEvent::GpuFramesFailed(problem) => eprintln!("frames stopped: {problem}"),
                _ => {}
            }
        }
        let took = view.take_frame();
        if let Some(stats) = &mut self.stats {
            stats.frames += u32::from(took);
            stats.report(self.pump.pumps());
        }
    }
}

impl View {
    /// Opens the window with the browser filling it.
    fn new(
        event_loop: &ActiveEventLoop,
        runtime: &AppInstance,
        pump: &Pump,
    ) -> Result<Self, Box<dyn Error>> {
        let attributes = Window::default_attributes()
            .with_title("Kurogane in winit offscreen")
            .with_inner_size(LogicalSize::new(1000.0, 700.0));
        let window = Arc::new(event_loop.create_window(attributes)?);
        let gpu = runtime.gpu_adapter()?;
        let gpu = Gpu::new(Arc::clone(&window), event_loop.owned_display_handle(), gpu)?;

        let size = window.inner_size();
        let browser = runtime.create_offscreen_browser(
            &embedding::page("winit offscreen"),
            OffscreenOptions::new(size.width, size.height, window.scale_factor())
                .frames(FrameSink::gpu_frames())
                .wake(pump.browser_wake()),
        )?;
        let ring = browser.gpu_frames();
        let frames = Frames::new(&gpu.device, &gpu.queue, ring.clone())?;
        let pane = Pane::new(Arc::clone(&window), browser, filling(size));
        Ok(Self {
            window,
            gpu,
            pane,
            frames,
            ring,
            bindings: HashMap::new(),
            shown: None,
        })
    }

    /// Takes the newest frame and redraws for it. Returns whether one came.
    fn take_frame(&mut self) -> bool {
        match self.frames.latest() {
            Ok(Some(frame)) => {
                let bind = self.bind(&frame);
                // The frame shown before goes back to the ring
                self.shown = Some((frame, bind));
                self.window.request_redraw();
                true
            }
            Ok(None) => false,
            Err(e) => {
                eprintln!("a frame could not reach the device: {e}");
                false
            }
        }
    }

    /// Returns the bind group of `frame`, made once for each slot the ring
    /// still holds.
    fn bind(&mut self, frame: &Frame) -> wgpu::BindGroup {
        let ring = &self.ring;
        self.bindings.retain(|id, _| ring.holds(*id));
        let slot = frame.slot();
        if let Some(bind) = self.bindings.get(&slot) {
            return bind.clone();
        }
        let bind = self.gpu.bind(frame);
        self.bindings.insert(slot, bind.clone());
        bind
    }

    /// Draws the frame shown.
    fn draw(&mut self) {
        let Some((_, bind)) = &self.shown else {
            return;
        };
        let gpu = &self.gpu;
        let surface = match gpu.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(surface)
            | wgpu::CurrentSurfaceTexture::Suboptimal(surface) => surface,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                gpu.surface.configure(&gpu.device, &gpu.config);
                return;
            }
            // Minimized, covered or late; the next frame draws again
            _ => return,
        };
        let target = surface
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&gpu.pipeline);
            pass.set_bind_group(0, bind, &[]);
            pass.draw(0..3, 0..1);
        }
        gpu.queue.submit([encoder.finish()]);
        self.window.pre_present_notify();
        gpu.queue.present(surface);
    }
}

impl Gpu {
    /// Makes the device on the browser's GPU `gpu` and `window`'s surface.
    fn new(
        window: Arc<Window>,
        display: OwnedDisplayHandle,
        gpu: GpuAdapter,
    ) -> Result<Self, Box<dyn Error>> {
        // Windows GL's WGL instance owns a hidden window on a thread that
        // pumps no messages; an input language change waits on it
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            // Older Intel GPUs on Linux report their Vulkan driver incomplete
            flags: wgpu::InstanceFlags::default()
                | wgpu::InstanceFlags::ALLOW_UNDERLYING_NONCOMPLIANT_ADAPTER,
            ..wgpu::InstanceDescriptor::new_with_display_handle(Box::new(display))
        });
        let size = window.inner_size();
        let surface = instance.create_surface(window)?;
        let adapter = pollster::block_on(kurogane_wgpu::adapter(
            &instance,
            wgpu::Backends::PRIMARY,
            gpu,
        ))
        .ok_or("wgpu finds no adapter on Chromium's GPU")?;
        if !adapter.is_surface_supported(&surface) {
            return Err("Chromium's GPU cannot draw to the window".into());
        }
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                required_features: kurogane_wgpu::required_features(&adapter),
                ..Default::default()
            }))?;

        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or("the window's surface does not suit Chromium's GPU")?;
        // A loop waiting for the display's vertical blank pumps no Chromium
        let modes = surface.get_capabilities(&adapter).present_modes;
        config.present_mode = [wgpu::PresentMode::Mailbox, wgpu::PresentMode::Immediate]
            .into_iter()
            .find(|mode| modes.contains(mode))
            .unwrap_or(wgpu::PresentMode::Fifo);
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(DRAW.into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    blend: Some(kurogane_wgpu::BLEND),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        Ok(Self {
            surface,
            device,
            queue,
            config,
            pipeline,
        })
    }

    /// Returns the bind group of `frame` read in the surface's encoding.
    fn bind(&self, frame: &Frame) -> wgpu::BindGroup {
        let view = if self.config.format.is_srgb() {
            frame.srgb_view()
        } else {
            frame.view()
        };
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            }],
        })
    }

    /// Resizes the surface to `size` unless it is empty.
    fn resize(&mut self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        self.config.width = size.width;
        self.config.height = size.height;
        self.surface.configure(&self.device, &self.config);
    }
}

/// Returns the rect filling a window of `size`.
fn filling(size: PhysicalSize<u32>) -> PixelRect {
    PixelRect {
        x: 0,
        y: 0,
        width: size.width,
        height: size.height,
    }
}

/// Returns the loop that keeps Kurogane's macOS menus.
fn event_loop() -> Result<EventLoop<UserEvent>, Box<dyn Error>> {
    let mut builder = EventLoop::<UserEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        builder.with_default_menu(false);
    }
    Ok(builder.build()?)
}

fn main() -> Result<(), Box<dyn Error>> {
    kurogane_suite::logging();

    // Kurogane starts before winit; on macOS it installs the NSApplication
    // subclass CEF needs
    let pump = Pump::new();
    let requests = Arc::new(AtomicU32::new(0));
    let schedule = pump.scheduler();
    let runtime = embedding::app()
        .offscreen()
        .gpu_frames(GpuChoice::HighPerformance)
        .scheduler({
            let requests = Arc::clone(&requests);
            move |request| {
                requests.fetch_add(1, Ordering::Relaxed);
                schedule(request);
            }
        })
        .start_embedded()?;
    let event_loop = event_loop()?;
    pump.connect(event_loop.create_proxy(), UserEvent::Kurogane);

    let stats = std::env::var("KUROGANE_PUMP_STATS").as_deref() == Ok("1");
    let mut host = Host {
        runtime,
        pump,
        view: None,
        stats: stats.then(|| Stats {
            requests,
            since: Instant::now(),
            frames: 0,
            pumps: 0,
        }),
    };
    event_loop.run_app(&mut host)?;

    // The frames and the browser go before Kurogane shuts down
    let Host { runtime, view, .. } = host;
    drop(view);
    runtime.shutdown();
    Ok(())
}
