//! Windows private device of the frame ring.
//!
//! D3D12's copy queue writes the slots. That keeps a frame's copy clear of the
//! 3D work a host fills the GPU with. D3D11 makes the slots as the kind of
//! texture CEF itself hands out and every host's import takes. Both devices live
//! on CEF's UI thread (the one thread that paints).

use std::cell::{Cell, RefCell};
use std::mem::{ManuallyDrop, transmute_copy};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::rc::{Rc, Weak};

use windows::Win32::Foundation::{
    CompareObjectHandles, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, HANDLE, HMODULE, LUID,
    WAIT_FAILED,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_SINGLETHREADED, D3D11_RESOURCE_MISC_SHARED,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::Direct3D12::{
    CLSID_D3D12DeviceFactory, D3D12_BOX, D3D12_COMMAND_LIST_TYPE_COPY, D3D12_COMMAND_QUEUE_DESC,
    D3D12_DEVICE_FACTORY_FLAG_DISALLOW_STORING_NEW_DEVICE_AS_SINGLETON, D3D12_FENCE_FLAG_NONE,
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_UPLOAD,
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON,
    D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_SUBRESOURCE_FOOTPRINT, D3D12_TEXTURE_COPY_LOCATION,
    D3D12_TEXTURE_COPY_LOCATION_0, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
    D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, D3D12_TEXTURE_DATA_PITCH_ALIGNMENT,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, D3D12_TEXTURE_LAYOUT_UNKNOWN, D3D12CreateDevice,
    D3D12GetInterface, ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue, ID3D12Device,
    ID3D12DeviceFactory, ID3D12Fence, ID3D12GraphicsCommandList, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_TYPELESS, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_DEVICE_HUNG,
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_DRIVER_INTERNAL_ERROR,
    DXGI_ERROR_NOT_FOUND, DXGI_ERROR_UNSUPPORTED, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
    DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter1, IDXGIFactory4,
    IDXGIFactory6, IDXGIResource1,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, PCWSTR};

use super::error::{GpuFramesError, GpuFramesErrorKind};
use super::fence::{CopyState, wait_for_copy};
use super::writer::{CopyStep, FrameDevice, OpensFrames, assert_staged};
use super::{GpuAdapter, GpuChoice, Shape};
use crate::offscreen::frame::{PixelFrame, PixelRect, SharedTextureFrame, TextureFormat};

/// Textures of CEF's a browser keeps open. That is more than its pool hands out
/// at a steady size.
const KEPT_OPEN: usize = 4;

/// Windows GPU name as the high and low parts of its LUID.
pub(super) type AdapterId = (i32, u32);

/// Longest wait on the fence in milliseconds before the device's state is read
/// again. A lost device must not hold CEF's UI thread for good.
const WAIT_SLICE: u32 = 100;

thread_local! {
    /// Device this thread's browsers share (alive while one of them is).
    static DEVICE: RefCell<Weak<Device>> = const { RefCell::new(Weak::new()) };
}

/// Returns the ring's error that `message` tells for a call that failed with
/// `error`. The error's kind is the one its code names.
fn failure(message: impl Into<String>, error: windows::core::Error) -> GpuFramesError {
    let kind = match error.code() {
        DXGI_ERROR_DEVICE_REMOVED
        | DXGI_ERROR_DEVICE_RESET
        | DXGI_ERROR_DEVICE_HUNG
        | DXGI_ERROR_DRIVER_INTERNAL_ERROR => GpuFramesErrorKind::DeviceLost,
        E_OUTOFMEMORY => GpuFramesErrorKind::OutOfMemory,
        DXGI_ERROR_UNSUPPORTED | E_NOTIMPL | E_NOINTERFACE => GpuFramesErrorKind::Unsupported,
        _ => GpuFramesErrorKind::Failed,
    };
    GpuFramesError::new(kind, message).caused_by(error)
}

/// Returns the adapter of `choice`.
pub(super) fn adapter(choice: GpuChoice) -> Result<GpuAdapter, GpuFramesError> {
    let chosen: IDXGIAdapter1 = match choice {
        GpuChoice::Adapter(adapter) => return Ok(adapter),
        GpuChoice::HighPerformance => {
            // SAFETY: CreateDXGIFactory1 takes no arguments
            let factory: IDXGIFactory6 =
                unsafe { CreateDXGIFactory1() }.map_err(|e| failure("no DXGI factory", e))?;
            // SAFETY: the call takes plain values
            unsafe { factory.EnumAdapterByGpuPreference(0, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE) }
                .map_err(|e| GpuFramesError::unsupported("no adapter").caused_by(e))?
        }
    };
    // SAFETY: GetDesc1 takes no arguments
    let desc = unsafe { chosen.GetDesc1() }.map_err(|e| failure("no adapter description", e))?;
    if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
        return Err(GpuFramesError::unsupported("the only adapter is software"));
    }
    Ok(GpuAdapter::from_luid(
        desc.AdapterLuid.HighPart,
        desc.AdapterLuid.LowPart,
    ))
}

/// Returns the switch that pins Chromium to `adapter`.
pub(super) fn pin_switch(adapter: GpuAdapter) -> Option<(&'static str, String)> {
    let (high, low) = adapter.luid();
    Some(("use-adapter-luid", format!("{high},{low}")))
}

/// Returns `format` as a typeless D3D11 format that lets a host pick a UNORM or
/// sRGB view.
fn typeless(format: TextureFormat) -> DXGI_FORMAT {
    match format {
        TextureFormat::Rgba8 => DXGI_FORMAT_R8G8B8A8_TYPELESS,
        TextureFormat::Bgra8 => DXGI_FORMAT_B8G8R8A8_TYPELESS,
    }
}

/// Returns `format` as a plain DXGI format.
fn plain(format: TextureFormat) -> DXGI_FORMAT {
    match format {
        TextureFormat::Rgba8 => DXGI_FORMAT_R8G8B8A8_UNORM,
        TextureFormat::Bgra8 => DXGI_FORMAT_B8G8R8A8_UNORM,
    }
}

/// Returns whether a texture of `format` holds pixels of `shape`'s layout.
fn same_family(format: DXGI_FORMAT, shape: Shape) -> bool {
    let family = match shape.format {
        TextureFormat::Rgba8 => [
            DXGI_FORMAT_R8G8B8A8_UNORM,
            DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
            DXGI_FORMAT_R8G8B8A8_TYPELESS,
        ],
        TextureFormat::Bgra8 => [
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
            DXGI_FORMAT_B8G8R8A8_TYPELESS,
        ],
    };
    family.contains(&format)
}

/// Returns a D3D12 device of its own on `adapter` where Windows offers one.
///
/// D3D12 otherwise gives a process one device per adapter (the host's too). A
/// debug layer a host turns on later removes that device. A dev build of a wgpu
/// host turns one on.
fn own_device(adapter: &IDXGIAdapter1) -> Result<ID3D12Device, GpuFramesError> {
    let mut device: Option<ID3D12Device> = None;
    let mut factory: Option<ID3D12DeviceFactory> = None;
    // SAFETY: each out-parameter lives through its call
    unsafe {
        let got = D3D12GetInterface(&CLSID_D3D12DeviceFactory, &raw mut factory);
        match factory.filter(|_| got.is_ok()) {
            Some(factory) => {
                factory
                    .SetFlags(D3D12_DEVICE_FACTORY_FLAG_DISALLOW_STORING_NEW_DEVICE_AS_SINGLETON)
                    .map_err(|e| failure("no device factory", e))?;
                factory.CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, &raw mut device)
            }
            None => D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, &raw mut device),
        }
    }
    .map_err(|e| failure("no D3D12 device", e))?;
    device.ok_or_else(|| GpuFramesError::failed("no D3D12 device"))
}

/// Returns the bytes a row of `width` pixels takes in staging memory.
fn row_pitch(width: u32) -> u32 {
    (width * 4).next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT)
}

/// Returns a copy location of `texture` borrowed for the copy.
fn location(texture: &ID3D12Resource) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: the location never drops the pointer; the caller's texture
        // outlives it
        pResource: unsafe {
            transmute_copy::<ID3D12Resource, ManuallyDrop<Option<ID3D12Resource>>>(texture)
        },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: 0,
        },
    }
}

/// Returns the box of `region`.
fn boxed(region: PixelRect) -> D3D12_BOX {
    D3D12_BOX {
        left: region.x,
        top: region.y,
        front: 0,
        right: region.x + region.width,
        bottom: region.y + region.height,
        back: 1,
    }
}

/// Upload memory of a browser's software frames.
pub(in crate::offscreen) struct Staging {
    buffer: ID3D12Resource,
    mapped: *mut u8,
    shape: Shape,
}

/// Private device of this process's browsers. UI thread alone.
pub(in crate::offscreen) struct Device {
    adapter: GpuAdapter,
    /// D3D11 device that makes the slots.
    maker: ID3D11Device,
    d3d12: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    commands: ID3D12CommandList,
    fence: ID3D12Fence,
    done: OwnedHandle,
    fence_value: Cell<u64>,
    /// Whether it is out of use for good with its last copies set aside.
    lost: Cell<bool>,
}

impl Device {
    /// Returns the device on `adapter` this thread's browsers share.
    pub(super) fn shared(adapter: GpuAdapter) -> Result<Rc<Self>, GpuFramesError> {
        DEVICE.with_borrow_mut(|device| {
            if let Some(device) = device.upgrade().filter(|device| !device.is_lost()) {
                return Ok(device);
            }
            let made = Rc::new(Self::open_on(adapter)?);
            *device = Rc::downgrade(&made);
            Ok(made)
        })
    }

    /// Opens the devices on `adapter`.
    fn open_on(gpu: GpuAdapter) -> Result<Self, GpuFramesError> {
        let (high, low) = gpu.luid();
        let luid = LUID {
            HighPart: high,
            LowPart: low,
        };
        // SAFETY: each call below takes plain values or out-parameters that
        // live through it
        unsafe {
            let factory: IDXGIFactory4 =
                CreateDXGIFactory1().map_err(|e| failure("no DXGI factory", e))?;
            let adapter: IDXGIAdapter1 = factory.EnumAdapterByLuid(luid).map_err(|e| {
                let message = format!("no adapter {high},{low}");
                // The GPU the application started on is gone
                if e.code() == DXGI_ERROR_NOT_FOUND {
                    GpuFramesError::device_lost(message).caused_by(e)
                } else {
                    failure(message, e)
                }
            })?;

            let mut maker = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_SINGLETHREADED,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&raw mut maker),
                None,
                None,
            )
            .map_err(|e| failure("no D3D11 device", e))?;
            let maker: ID3D11Device =
                maker.ok_or_else(|| GpuFramesError::failed("no D3D11 device"))?;

            let d3d12 = own_device(&adapter)?;

            let desc = D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COPY,
                ..Default::default()
            };
            let queue: ID3D12CommandQueue = d3d12
                .CreateCommandQueue(&raw const desc)
                .map_err(|e| failure("no copy queue", e))?;
            let allocator: ID3D12CommandAllocator = d3d12
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)
                .map_err(|e| failure("no command allocator", e))?;
            let list: ID3D12GraphicsCommandList = d3d12
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)
                .map_err(|e| failure("no command list", e))?;
            list.Close().map_err(|e| failure("no command list", e))?;
            let commands: ID3D12CommandList =
                list.cast().map_err(|e| failure("no command list", e))?;
            let fence: ID3D12Fence = d3d12
                .CreateFence(0, D3D12_FENCE_FLAG_NONE)
                .map_err(|e| failure("no fence", e))?;
            let done = CreateEventW(None, false, false, PCWSTR::null())
                .map_err(|e| failure("no event", e))?;
            Ok(Self {
                adapter: gpu,
                maker,
                d3d12,
                queue,
                allocator,
                list,
                commands,
                fence,
                done: OwnedHandle::from_raw_handle(done.0),
                fence_value: Cell::new(0),
                lost: Cell::new(false),
            })
        }
    }

    /// Opens the texture behind `handle` for reading or writing.
    fn open_texture(&self, handle: HANDLE) -> Result<ID3D12Resource, GpuFramesError> {
        let mut texture: Option<ID3D12Resource> = None;
        // SAFETY: handle is a live NT handle of a shared texture
        unsafe { self.d3d12.OpenSharedHandle(handle, &raw mut texture) }
            .map_err(|e| failure("a texture does not open on Kurogane's device", e))?;
        texture.ok_or_else(|| GpuFramesError::failed("a texture opened as nothing"))
    }

    /// Returns where the copies up to fence `value` stand.
    fn copy_state(&self, value: u64) -> CopyState {
        // SAFETY: neither call takes anything that can dangle
        unsafe {
            let reached = self.fence.GetCompletedValue();
            // A removed device reads as every bit set
            if reached != u64::MAX && reached >= value {
                return CopyState::Done;
            }
            match self.d3d12.GetDeviceRemovedReason() {
                Ok(()) => CopyState::Running,
                Err(e) => CopyState::Lost(
                    GpuFramesError::device_lost("the private device is lost").caused_by(e),
                ),
            }
        }
    }

    /// Waits for the copies up to fence `value`. The wait is on the fence's
    /// event while `event` holds and the event can be waited on.
    fn wait(&self, value: u64, event: bool) -> Result<(), GpuFramesError> {
        let done = HANDLE(self.done.as_raw_handle());
        wait_for_copy(
            || {
                if !event {
                    return None;
                }
                let state = self.copy_state(value);
                if state == CopyState::Running {
                    // SAFETY: done is the event this device owns
                    let waited = unsafe { WaitForSingleObject(done, WAIT_SLICE) };
                    if waited == WAIT_FAILED {
                        return None;
                    }
                }
                Some(state)
            },
            || self.copy_state(value),
        )
    }

    /// Waits for the copies just submitted up to fence `value`. Copies whose
    /// end cannot be learned are set aside.
    fn finish(&self, value: u64, copies: &[CopyStep<'_, Self>]) -> Result<(), GpuFramesError> {
        // SAFETY: the fence is this device's
        if let Err(e) = unsafe { self.queue.Signal(&self.fence, value) } {
            if !self.is_lost() {
                self.set_aside(copies);
            }
            return Err(failure("no fence signal", e));
        }
        // SAFETY: done is the event this device owns
        let event = unsafe {
            self.fence
                .SetEventOnCompletion(value, HANDLE(self.done.as_raw_handle()))
        };
        self.wait(value, event.is_ok())
    }

    /// Keeps what `copies` and this device's queue touch for the process's life
    /// and takes the device out of use. The copies may still run.
    fn set_aside(&self, copies: &[CopyStep<'_, Self>]) {
        self.lost.set(true);
        for copy in copies {
            let (from, to) = match copy {
                CopyStep::Frame { from, to, .. }
                | CopyStep::Layer { from, to, .. }
                | CopyStep::Popup { from, to, .. } => {
                    (ID3D12Resource::clone(from), ID3D12Resource::clone(to))
                }
                CopyStep::Staged { from, to, .. } => {
                    (from.buffer.clone(), ID3D12Resource::clone(to))
                }
            };
            std::mem::forget(from);
            std::mem::forget(to);
        }
        std::mem::forget(self.allocator.clone());
        std::mem::forget(self.list.clone());
        std::mem::forget(self.queue.clone());
        std::mem::forget(self.fence.clone());
    }

    /// Records one of the frame's copies.
    ///
    /// # Safety
    ///
    /// The list must be open. Every resource of `copy` must live until the wait
    /// ends.
    unsafe fn record(&self, copy: &CopyStep<'_, Self>) {
        let (target, x, y, source, area) = match copy {
            CopyStep::Frame { from, to, region } => {
                (location(to), region.x, region.y, location(from), *region)
            }
            CopyStep::Layer {
                from,
                to,
                width,
                height,
            } => (location(to), 0, 0, location(from), origin(*width, *height)),
            CopyStep::Popup { from, to, place } => (
                location(to),
                place.x,
                place.y,
                location(from),
                origin(place.width, place.height),
            ),
            CopyStep::Staged { from, to, region } => {
                (location(to), region.x, region.y, footprint(from), *region)
            }
        };
        let area = boxed(area);
        // SAFETY: the caller's promise; the locations and the box live through
        // the call and borrow from resources the copy holds
        unsafe {
            self.list.CopyTextureRegion(
                &raw const target,
                x,
                y,
                0,
                &raw const source,
                Some(&raw const area),
            );
        }
    }
}

/// Returns the rectangle of `width` by `height` at the top-left corner.
fn origin(width: u32, height: u32) -> PixelRect {
    PixelRect {
        x: 0,
        y: 0,
        width,
        height,
    }
}

/// Returns a copy location of `staging` borrowed for the copy.
fn footprint(staging: &Staging) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: the location never drops the pointer; the caller's staging
        // memory outlives it
        pResource: unsafe {
            transmute_copy::<ID3D12Resource, ManuallyDrop<Option<ID3D12Resource>>>(&staging.buffer)
        },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: plain(staging.shape.format),
                    Width: staging.shape.width,
                    Height: staging.shape.height,
                    Depth: 1,
                    RowPitch: row_pitch(staging.shape.width),
                },
            },
        },
    }
}

impl FrameDevice for Device {
    type Native = OwnedHandle;
    type Slot = ID3D12Resource;
    type Texture = ID3D12Resource;
    type Kept = Vec<Kept>;
    type Staging = Staging;

    fn make_slot(&self, shape: Shape) -> Result<(OwnedHandle, ID3D12Resource), GpuFramesError> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: shape.width,
            Height: shape.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: typeless(shape.format),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0)
                as u32,
        };
        let mut texture = None;
        // SAFETY: desc and texture live through the call; it reads no data
        unsafe {
            self.maker
                .CreateTexture2D(&raw const desc, None, Some(&raw mut texture))
        }
        .map_err(|e| failure(format!("no slot of {}x{}", shape.width, shape.height), e))?;
        let texture = texture.ok_or_else(|| GpuFramesError::failed("no slot"))?;
        let resource: IDXGIResource1 = texture.cast().map_err(|e| failure("no slot", e))?;
        let access = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;
        // SAFETY: a null name makes the handle unnamed; the texture is shareable
        let handle = unsafe { resource.CreateSharedHandle(None, access, PCWSTR::null()) }
            .map_err(|e| failure("no handle of a slot", e))?;
        let opened = self.open_texture(handle);
        // SAFETY: CreateSharedHandle gave this handle to the caller alone
        let handle = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        Ok((handle, opened?))
    }

    fn make_layer(&self, shape: Shape) -> Result<ID3D12Resource, GpuFramesError> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: u64::from(shape.width),
            Height: shape.height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: plain(shape.format),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let mut layer: Option<ID3D12Resource> = None;
        // SAFETY: every pointer lives through the call
        unsafe {
            self.d3d12.CreateCommittedResource(
                &raw const heap,
                D3D12_HEAP_FLAG_NONE,
                &raw const desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &raw mut layer,
            )
        }
        .map_err(|e| failure("no popup layer", e))?;
        layer.ok_or_else(|| GpuFramesError::failed("no popup layer"))
    }

    fn make_staging(&self, shape: Shape) -> Result<Staging, GpuFramesError> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: u64::from(row_pitch(shape.width)) * u64::from(shape.height),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: every pointer lives through the call
        unsafe {
            self.d3d12.CreateCommittedResource(
                &raw const heap,
                D3D12_HEAP_FLAG_NONE,
                &raw const desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &raw mut buffer,
            )
        }
        .map_err(|e| failure("no staging memory", e))?;
        let buffer = buffer.ok_or_else(|| GpuFramesError::failed("no staging memory"))?;
        let mut mapped = std::ptr::null_mut();
        // SAFETY: an upload buffer maps whole and stays mapped for its life
        unsafe { buffer.Map(0, None, Some(&raw mut mapped)) }
            .map_err(|e| failure("no staging map", e))?;
        Ok(Staging {
            buffer,
            mapped: mapped.cast(),
            shape,
        })
    }

    fn stage(&self, staging: &mut Staging, frame: &PixelFrame<'_>, region: PixelRect) {
        assert_staged(staging.shape, frame, region);
        let pitch = row_pitch(staging.shape.width) as usize;
        let stride = frame.stride();
        let row_bytes = region.width as usize * 4;
        for row in region.y as usize..(region.y + region.height) as usize {
            let start = row * stride + region.x as usize * 4;
            let from = &frame.bytes()[start..start + row_bytes];
            // SAFETY: the mapping holds pitch bytes for each row of its shape;
            // assert_staged holds the region inside that shape and no copy runs
            // while this writes
            unsafe {
                let to = staging.mapped.add(row * pitch + region.x as usize * 4);
                std::ptr::copy_nonoverlapping(from.as_ptr(), to, row_bytes);
            }
        }
    }

    fn run(&self, copies: &[CopyStep<'_, Self>]) -> Result<(), GpuFramesError> {
        if copies.is_empty() {
            return Ok(());
        }
        if self.lost.get() {
            return Err(GpuFramesError::device_lost(
                "the private device is out of use",
            ));
        }
        let value = self.fence_value.get() + 1;
        self.fence_value.set(value);
        // SAFETY: a run ends once its list has finished, the device is removed
        // or the device is out of use with its copies set aside; no list runs
        // at a reset and the copies' resources outlive the wait
        unsafe {
            self.allocator
                .Reset()
                .map_err(|e| failure("no allocator reset", e))?;
            self.list
                .Reset(&self.allocator, None)
                .map_err(|e| failure("no list reset", e))?;
            for copy in copies {
                self.record(copy);
            }
            self.list.Close().map_err(|e| failure("no list close", e))?;
            self.queue
                .ExecuteCommandLists(&[Some(self.commands.clone())]);
        }
        self.finish(value, copies)
    }

    fn is_lost(&self) -> bool {
        // SAFETY: GetDeviceRemovedReason takes no arguments
        self.lost.get() || unsafe { self.d3d12.GetDeviceRemovedReason() }.is_err()
    }

    fn reopen(&self) -> Result<Rc<Self>, GpuFramesError> {
        // Make the shared lookup open a new device rather than hand this one back
        self.lost.set(true);
        Self::shared(self.adapter)
    }
}

/// CEF's texture kept open between frames.
pub(in crate::offscreen) struct Kept {
    /// Handle that keeps the texture's kernel object from reuse for another.
    handle: OwnedHandle,
    resource: ID3D12Resource,
}

impl OpensFrames for Device {
    fn open(
        &self,
        kept: &mut Vec<Kept>,
        frame: &SharedTextureFrame<'_>,
        shape: Shape,
    ) -> Result<ID3D12Resource, GpuFramesError> {
        let handle = frame.handle();
        let raw = HANDLE(handle.as_raw_handle());
        let found = kept.iter().find(|kept| {
            let kept = HANDLE(kept.handle.as_raw_handle());
            // SAFETY: both handles are live; the call reads them alone
            unsafe { CompareObjectHandles(kept, raw) }.as_bool()
        });
        if let Some(found) = found {
            return Ok(found.resource.clone());
        }

        let resource = self.open_texture(raw)?;
        // SAFETY: GetDesc takes no arguments
        let desc = unsafe { resource.GetDesc() };
        // The copy reads one plain 2D image of the frame's size
        if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || desc.Width != u64::from(shape.width)
            || desc.Height != shape.height
            || desc.DepthOrArraySize != 1
            || desc.MipLevels != 1
            || desc.SampleDesc.Count != 1
            || !same_family(desc.Format, shape)
        {
            return Err(GpuFramesError::unsupported(format!(
                "CEF's texture is {}x{} with {} layers, {} mips and {} samples, its frame {}x{}",
                desc.Width,
                desc.Height,
                desc.DepthOrArraySize,
                desc.MipLevels,
                desc.SampleDesc.Count,
                shape.width,
                shape.height
            )));
        }
        let handle = handle
            .try_clone_to_owned()
            .map_err(|e| GpuFramesError::failed("no handle of CEF's texture").caused_by(e))?;
        if kept.len() == KEPT_OPEN {
            kept.remove(0);
        }
        kept.push(Kept {
            handle,
            resource: resource.clone(),
        });
        Ok(resource)
    }
}
