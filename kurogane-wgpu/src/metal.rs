//! Metal import of a ring's slots.

use kurogane::{GpuAdapter, GpuFrame, GpuFramesErrorKind};
use objc2::rc::autoreleasepool;
use objc2_metal::{
    MTLDevice, MTLPixelFormat, MTLStorageMode, MTLTextureDescriptor, MTLTextureType,
    MTLTextureUsage,
};
use wgpu::hal::api::Metal;

use crate::{ImportError, slot_error};

/// Returns whether `adapter` is the GPU `gpu`.
pub(crate) fn is_gpu(adapter: &wgpu::Adapter, gpu: GpuAdapter) -> bool {
    // SAFETY: the guard lives through the read
    unsafe { adapter.as_hal::<Metal>() }
        .is_some_and(|hal| hal.raw_device().registryID() == gpu.registry_id())
}

/// Returns the GPU of a Metal `device` or None for another backend.
pub(crate) fn device_gpu(device: &wgpu::Device) -> Option<Option<GpuAdapter>> {
    // SAFETY: the guard lives through the read
    unsafe {
        let hal = device.as_hal::<Metal>()?;
        Some(Some(GpuAdapter::from_registry_id(
            hal.raw_device().registryID(),
        )))
    }
}

/// Takes a texture for the queue. Nothing is needed; the ring's wait orders its
/// writes before the lease.
pub(crate) fn acquire(_device: &wgpu::Device, _queue: &wgpu::Queue, _texture: &wgpu::Texture) {}

/// Gives a texture back. Nothing is needed as [`acquire`] says.
pub(crate) fn release(_device: &wgpu::Device, _queue: &wgpu::Queue, _texture: &wgpu::Texture) {}

/// Imports the slot of `lease` as a texture of `desc`.
pub(crate) fn import(
    device: &wgpu::Device,
    lease: &GpuFrame,
    desc: &wgpu::TextureDescriptor<'_>,
) -> Result<wgpu::Texture, ImportError> {
    let format = match desc.format {
        wgpu::TextureFormat::Rgba8Unorm => MTLPixelFormat::RGBA8Unorm,
        wgpu::TextureFormat::Bgra8Unorm => MTLPixelFormat::BGRA8Unorm,
        other => {
            return Err(slot_error(
                GpuFramesErrorKind::Unsupported,
                format!("no Metal format for {other:?}"),
            ));
        }
    };
    // A host's render thread has no pool of its own to drain what Metal
    // autoreleases
    let texture = autoreleasepool(|_| {
        // SAFETY: the sizes are the surface's; the guard ends before the
        // texture is wrapped
        unsafe {
            let hal = device
                .as_hal::<Metal>()
                .ok_or(ImportError::UnsupportedBackend)?;
            let raw = hal.raw_device();
            let descriptor =
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    format,
                    desc.size.width as usize,
                    desc.size.height as usize,
                    false,
                );
            descriptor.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::PixelFormatView);
            descriptor.setStorageMode(if raw.hasUnifiedMemory() {
                MTLStorageMode::Shared
            } else {
                MTLStorageMode::Managed
            });
            raw.newTextureWithDescriptor_iosurface_plane(&descriptor, lease.io_surface(), 0)
                .ok_or_else(|| slot_error(GpuFramesErrorKind::Failed, "its surface did not wrap"))
        }
    })?;
    // SAFETY: the texture is of this device and of desc's size and format; the
    // ring writes it in full before any lease
    Ok(unsafe {
        let hal_texture = wgpu::hal::metal::Device::texture_from_raw(
            texture,
            desc.format,
            MTLTextureType::Type2D,
            1,
            1,
            wgpu::hal::CopyExtent {
                width: desc.size.width,
                height: desc.size.height,
                depth: 1,
            },
            None,
        );
        device.create_texture_from_hal::<Metal>(hal_texture, desc, wgpu::TextureUses::RESOURCE)
    })
}
