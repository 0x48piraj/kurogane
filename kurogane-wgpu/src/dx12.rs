//! D3D12 import of a ring's slots.

use std::os::windows::io::AsRawHandle;

use kurogane::{GpuAdapter, GpuFrame, GpuFramesError, GpuFramesErrorKind};
use wgpu::hal::api::Dx12;
use windows::Win32::Foundation::{E_OUTOFMEMORY, HANDLE};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
    ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_TYPELESS,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_DRIVER_INTERNAL_ERROR,
};

use crate::{ImportError, slot_error};

/// Returns the error of a slot whose handle did not open with the kind
/// `error`'s code names.
fn not_opened(error: windows::core::Error) -> ImportError {
    let kind = match error.code() {
        DXGI_ERROR_DEVICE_REMOVED
        | DXGI_ERROR_DEVICE_RESET
        | DXGI_ERROR_DEVICE_HUNG
        | DXGI_ERROR_DRIVER_INTERNAL_ERROR => GpuFramesErrorKind::DeviceLost,
        E_OUTOFMEMORY => GpuFramesErrorKind::OutOfMemory,
        _ => GpuFramesErrorKind::Failed,
    };
    ImportError::Slot(GpuFramesError::new(kind, "its handle did not open").caused_by(error))
}

/// Returns the GPU of `adapter`.
pub(crate) fn adapter_gpu(adapter: &wgpu::Adapter) -> Option<GpuAdapter> {
    // SAFETY: the guard lives through the read; GetDesc1 takes no arguments
    unsafe {
        let hal = adapter.as_hal::<Dx12>()?;
        let desc = hal.raw_adapter().GetDesc1().ok()?;
        Some(GpuAdapter::from_luid(
            desc.AdapterLuid.HighPart,
            desc.AdapterLuid.LowPart,
        ))
    }
}

/// Returns the GPU of a D3D12 `device` or None for another backend.
pub(crate) fn device_gpu(device: &wgpu::Device) -> Option<Option<GpuAdapter>> {
    // SAFETY: the guard lives through the read; GetAdapterLuid takes no arguments
    unsafe {
        let hal = device.as_hal::<Dx12>()?;
        let luid = hal.raw_device().GetAdapterLuid();
        Some(Some(GpuAdapter::from_luid(luid.HighPart, luid.LowPart)))
    }
}

/// Takes a texture for the queue. No barrier is needed; a slot has
/// simultaneous access (checked by [`import`]) and decays to the common state
/// between uses.
pub(crate) fn acquire(_device: &wgpu::Device, _queue: &wgpu::Queue, _texture: &wgpu::Texture) {}

/// Gives a texture back. No barrier is needed as [`acquire`] says.
pub(crate) fn release(_device: &wgpu::Device, _queue: &wgpu::Queue, _texture: &wgpu::Texture) {}

/// Imports the slot of `lease` as a texture of `desc`.
pub(crate) fn import(
    device: &wgpu::Device,
    lease: &GpuFrame,
    desc: &wgpu::TextureDescriptor<'_>,
) -> Result<wgpu::Texture, ImportError> {
    let handle = HANDLE(lease.handle().as_raw_handle());
    // SAFETY: handle is a live NT handle of a shared texture; the guard ends
    // before the texture is wrapped
    let resource = unsafe {
        let hal = device
            .as_hal::<Dx12>()
            .ok_or(ImportError::UnsupportedBackend)?;
        let mut resource: Option<ID3D12Resource> = None;
        hal.raw_device()
            .OpenSharedHandle(handle, &raw mut resource)
            .map_err(not_opened)?;
        resource.ok_or_else(|| slot_error(GpuFramesErrorKind::Failed, "it opened as nothing"))?
    };
    check(&resource, desc)?;
    // SAFETY: check found the resource a 2D texture of desc's size and format
    // family; it is on this device and written in full by the ring before any
    // lease. UNINITIALIZED is the common D3D12 state it decays to
    Ok(unsafe {
        let hal_texture = wgpu::hal::dx12::Device::texture_from_raw(
            resource,
            desc.format,
            desc.dimension,
            desc.size,
            desc.mip_level_count,
            desc.sample_count,
        );
        device.create_texture_from_hal::<Dx12>(hal_texture, desc, wgpu::TextureUses::UNINITIALIZED)
    })
}

/// Checks that `resource` is a slot a texture of `desc` reads (one typeless 2D
/// image of desc's size with simultaneous access).
fn check(resource: &ID3D12Resource, desc: &wgpu::TextureDescriptor<'_>) -> Result<(), ImportError> {
    // SAFETY: GetDesc takes no arguments
    let found = unsafe { resource.GetDesc() };
    if found.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || found.Width != u64::from(desc.size.width)
        || found.Height != desc.size.height
        || found.DepthOrArraySize != 1
        || found.MipLevels != 1
        || found.SampleDesc.Count != 1
        || Some(found.Format) != typeless(desc.format)
    {
        return Err(slot_error(
            GpuFramesErrorKind::Unsupported,
            format!(
                "its texture is {}x{} of {:?} with {} layers, {} mips and {} samples, its lease {}x{} of {:?}",
                found.Width,
                found.Height,
                found.Format,
                found.DepthOrArraySize,
                found.MipLevels,
                found.SampleDesc.Count,
                desc.size.width,
                desc.size.height,
                desc.format
            ),
        ));
    }
    // Without it the texture would keep the state wgpu leaves it in
    if !found
        .Flags
        .contains(D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS)
    {
        return Err(slot_error(
            GpuFramesErrorKind::Unsupported,
            "its texture lacks the simultaneous access a lease counts on",
        ));
    }
    Ok(())
}

/// Returns the typeless format of the slots that `format` reads or None for a
/// format no slot has.
fn typeless(format: wgpu::TextureFormat) -> Option<DXGI_FORMAT> {
    match format {
        wgpu::TextureFormat::Rgba8Unorm => Some(DXGI_FORMAT_R8G8B8A8_TYPELESS),
        wgpu::TextureFormat::Bgra8Unorm => Some(DXGI_FORMAT_B8G8R8A8_TYPELESS),
        _ => None,
    }
}
