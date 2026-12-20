//! macOS private device of the frame ring.
//!
//! A Metal device and command queue of Kurogane's own blit each frame into
//! IOSurfaces Kurogane makes. Everything but the surfaces stays on CEF's UI
//! thread (the one thread that paints).

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::{Rc, Weak};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString};
use objc2_io_surface::{
    IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceHeight, kIOSurfacePixelFormat,
    kIOSurfaceWidth,
};
use objc2_metal::{
    MTLBlitCommandEncoder, MTLBuffer, MTLCommandBuffer, MTLCommandBufferError,
    MTLCommandBufferStatus, MTLCommandEncoder, MTLCommandQueue, MTLCopyAllDevices,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLOrigin, MTLPixelFormat, MTLResourceOptions,
    MTLSize, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};

use super::error::{GpuFramesError, GpuFramesErrorKind};
use super::writer::{CopyStep, FrameDevice, OpensFrames, assert_staged};
use super::{GpuAdapter, GpuChoice, Shape};
use crate::offscreen::frame::{PixelFrame, PixelRect, SharedTextureFrame, TextureFormat};

/// Textures of CEF's a browser keeps open. That is more than its pool hands out
/// at a steady size.
const KEPT_OPEN: usize = 4;

/// Registry id that names a macOS GPU.
pub(super) type AdapterId = u64;

thread_local! {
    /// Device this thread's browsers share (alive while one of them is).
    static DEVICE: RefCell<Weak<Device>> = const { RefCell::new(Weak::new()) };
}

/// IOSurface of a slot.
#[derive(Debug)]
pub(in crate::offscreen) struct Native(CFRetained<IOSurfaceRef>);

// SAFETY: IOSurfaceRef is toll-free bridged with IOSurface and objc2-io-surface
// makes IOSurface Send and Sync; a host may use the surface io_surface hands out
// from any thread
unsafe impl Send for Native {}
// SAFETY: as Send
unsafe impl Sync for Native {}

impl Native {
    /// Surface of the slot.
    pub(super) fn surface(&self) -> &IOSurfaceRef {
        &self.0
    }
}

/// Returns the adapter of `choice`.
pub(super) fn adapter(choice: GpuChoice) -> Result<GpuAdapter, GpuFramesError> {
    match choice {
        GpuChoice::Adapter(adapter) => Ok(adapter),
        GpuChoice::HighPerformance => {
            let device = MTLCreateSystemDefaultDevice()
                .ok_or_else(|| GpuFramesError::unsupported("no Metal device"))?;
            Ok(GpuAdapter(device.registryID()))
        }
    }
}

/// Returns the switch that pins Chromium to `adapter`. Chromium picks its own
/// GPU on macOS (the system's default).
pub(super) fn pin_switch(_adapter: GpuAdapter) -> Option<(&'static str, String)> {
    None
}

/// Returns `format` as a Metal pixel format.
fn pixel_format(format: TextureFormat) -> MTLPixelFormat {
    match format {
        TextureFormat::Rgba8 => MTLPixelFormat::RGBA8Unorm,
        TextureFormat::Bgra8 => MTLPixelFormat::BGRA8Unorm,
    }
}

/// Returns `format` as an IOSurface pixel format of four characters.
fn surface_format(format: TextureFormat) -> i32 {
    match format {
        TextureFormat::Rgba8 => i32::from_be_bytes(*b"RGBA"),
        TextureFormat::Bgra8 => i32::from_be_bytes(*b"BGRA"),
    }
}

/// Returns a new IOSurface of `shape`.
fn make_surface(shape: Shape) -> Result<CFRetained<IOSurfaceRef>, GpuFramesError> {
    let number = |value: i32| CFNumber::new_i32(value);
    let width = number(shape.width as i32);
    let height = number(shape.height as i32);
    let bytes = number(4);
    let format = number(surface_format(shape.format));
    // SAFETY: the keys are immutable CFStrings the framework exports
    let keys: [&CFString; 4] = unsafe {
        [
            kIOSurfaceWidth,
            kIOSurfaceHeight,
            kIOSurfaceBytesPerElement,
            kIOSurfacePixelFormat,
        ]
    };
    let values: [&CFNumber; 4] = [&width, &height, &bytes, &format];
    let properties = CFDictionary::from_slices(&keys, &values);
    // SAFETY: the dictionary holds the keys IOSurfaceCreate documents
    unsafe { IOSurfaceRef::new(properties.as_opaque()) }.ok_or_else(|| {
        GpuFramesError::failed(format!("no IOSurface of {}x{}", shape.width, shape.height))
    })
}

type Texture = Retained<ProtocolObject<dyn MTLTexture>>;

/// Staging memory of a browser's software frames.
pub(in crate::offscreen) struct Staging {
    buffer: Retained<ProtocolObject<dyn MTLBuffer>>,
    stride: usize,
    shape: Shape,
}

/// CEF's surface kept open between frames.
pub(in crate::offscreen) struct Kept {
    /// Surface retained while kept; that keeps its id from naming another.
    surface: CFRetained<IOSurfaceRef>,
    texture: Texture,
}

/// Private device of this process's browsers. UI thread alone.
pub(in crate::offscreen) struct Device {
    adapter: GpuAdapter,
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    lost: Cell<bool>,
}

impl Device {
    /// Returns the device on `adapter` this thread's browsers share.
    pub(super) fn shared(adapter: GpuAdapter) -> Result<Rc<Self>, GpuFramesError> {
        DEVICE.with_borrow_mut(|device| {
            if let Some(device) = device.upgrade().filter(|device| !device.lost.get()) {
                return Ok(device);
            }
            let made = Rc::new(Self::open_on(adapter)?);
            *device = Rc::downgrade(&made);
            Ok(made)
        })
    }

    /// Opens a device and queue on `adapter`.
    fn open_on(adapter: GpuAdapter) -> Result<Self, GpuFramesError> {
        let device = MTLCopyAllDevices()
            .iter()
            .find(|device| device.registryID() == adapter.0)
            // The GPU the application started on is gone
            .ok_or_else(|| GpuFramesError::device_lost("no Metal device of that registry id"))?;
        let queue = device
            .newCommandQueue()
            .ok_or_else(|| GpuFramesError::failed("no command queue"))?;
        Ok(Self {
            adapter,
            device,
            queue,
            lost: Cell::new(false),
        })
    }

    /// Returns a texture of `shape` over `surface`.
    fn wrap(&self, surface: &IOSurfaceRef, shape: Shape) -> Result<Texture, GpuFramesError> {
        // SAFETY: the sizes are the surface's
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                pixel_format(shape.format),
                shape.width as usize,
                shape.height as usize,
                false,
            )
        };
        descriptor.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite);
        descriptor.setStorageMode(if self.device.hasUnifiedMemory() {
            MTLStorageMode::Shared
        } else {
            MTLStorageMode::Managed
        });
        self.device
            .newTextureWithDescriptor_iosurface_plane(&descriptor, surface, 0)
            .ok_or_else(|| {
                GpuFramesError::failed("an IOSurface does not wrap on Kurogane's device")
            })
    }
}

/// Returns `width` by `height` as a Metal size.
fn size(width: u32, height: u32) -> MTLSize {
    MTLSize {
        width: width as usize,
        height: height as usize,
        depth: 1,
    }
}

/// Returns (`x`, `y`) as a Metal origin.
fn at(x: u32, y: u32) -> MTLOrigin {
    MTLOrigin {
        x: x as usize,
        y: y as usize,
        z: 0,
    }
}

impl FrameDevice for Device {
    type Native = Native;
    type Slot = Texture;
    type Texture = Texture;
    type Kept = Vec<Kept>;
    type Staging = Staging;

    fn make_slot(&self, shape: Shape) -> Result<(Native, Texture), GpuFramesError> {
        let surface = make_surface(shape)?;
        let texture = self.wrap(&surface, shape)?;
        Ok((Native(surface), texture))
    }

    fn make_layer(&self, shape: Shape) -> Result<Texture, GpuFramesError> {
        // SAFETY: the sizes are the popup's
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                pixel_format(shape.format),
                shape.width as usize,
                shape.height as usize,
                false,
            )
        };
        descriptor.setUsage(MTLTextureUsage::ShaderRead);
        descriptor.setStorageMode(MTLStorageMode::Private);
        self.device
            .newTextureWithDescriptor(&descriptor)
            .ok_or_else(|| GpuFramesError::failed("no popup layer"))
    }

    fn make_staging(&self, shape: Shape) -> Result<Staging, GpuFramesError> {
        let stride = shape.width as usize * 4;
        let buffer = self
            .device
            .newBufferWithLength_options(
                stride * shape.height as usize,
                MTLResourceOptions::StorageModeShared,
            )
            .ok_or_else(|| GpuFramesError::failed("no staging memory"))?;
        Ok(Staging {
            buffer,
            stride,
            shape,
        })
    }

    fn stage(&self, staging: &mut Staging, frame: &PixelFrame<'_>, region: PixelRect) {
        assert_staged(staging.shape, frame, region);
        let contents: NonNull<c_void> = staging.buffer.contents();
        let row_bytes = region.width as usize * 4;
        for row in region.y as usize..(region.y + region.height) as usize {
            let start = row * frame.stride() + region.x as usize * 4;
            let from = &frame.bytes()[start..start + row_bytes];
            // SAFETY: the buffer holds stride bytes for each row of its shape;
            // assert_staged holds the region inside that shape and no copy runs
            // while this writes
            unsafe {
                let to = contents
                    .as_ptr()
                    .cast::<u8>()
                    .add(row * staging.stride + region.x as usize * 4);
                std::ptr::copy_nonoverlapping(from.as_ptr(), to, row_bytes);
            }
        }
    }

    fn run(&self, copies: &[CopyStep<'_, Self>]) -> Result<(), GpuFramesError> {
        if copies.is_empty() {
            return Ok(());
        }
        autoreleasepool(|_| {
            let commands = self
                .queue
                .commandBuffer()
                .ok_or_else(|| GpuFramesError::failed("no command buffer"))?;
            let blit = commands
                .blitCommandEncoder()
                .ok_or_else(|| GpuFramesError::failed("no blit encoder"))?;
            for copy in copies {
                // SAFETY: the textures and buffers live until the wait below
                // ends and every region lies inside them
                unsafe {
                    match copy {
                        CopyStep::Frame { from, to, region } => blit
                            .copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                                from,
                                0,
                                0,
                                at(region.x, region.y),
                                size(region.width, region.height),
                                to,
                                0,
                                0,
                                at(region.x, region.y),
                            ),
                        CopyStep::Layer {
                            from,
                            to,
                            width,
                            height,
                        } => blit
                            .copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                                from,
                                0,
                                0,
                                at(0, 0),
                                size(*width, *height),
                                to,
                                0,
                                0,
                                at(0, 0),
                            ),
                        CopyStep::Popup { from, to, place } => blit
                            .copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                                from,
                                0,
                                0,
                                at(0, 0),
                                size(place.width, place.height),
                                to,
                                0,
                                0,
                                at(place.x, place.y),
                            ),
                        CopyStep::Staged { from, to, region } => blit
                            .copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                                &from.buffer,
                                region.y as usize * from.stride + region.x as usize * 4,
                                from.stride,
                                0,
                                size(region.width, region.height),
                                to,
                                0,
                                0,
                                at(region.x, region.y),
                            ),
                    }
                }
            }
            blit.endEncoding();
            commands.commit();
            commands.waitUntilCompleted();
            if commands.status() == MTLCommandBufferStatus::Error {
                let error = commands.error();
                let code = error.as_ref().map(|error| error.code());
                let kind = if code == Some(MTLCommandBufferError::DeviceRemoved.0 as isize) {
                    self.lost.set(true);
                    GpuFramesErrorKind::DeviceLost
                } else if code == Some(MTLCommandBufferError::OutOfMemory.0 as isize) {
                    GpuFramesErrorKind::OutOfMemory
                } else {
                    GpuFramesErrorKind::Failed
                };
                // Metal's error stays on its thread; its words go in the message
                let reason = error.map_or_else(
                    || "no reason given".to_owned(),
                    |error| error.localizedDescription().to_string(),
                );
                return Err(GpuFramesError::new(
                    kind,
                    format!("a blit failed: {reason}"),
                ));
            }
            Ok(())
        })
    }

    fn is_lost(&self) -> bool {
        self.lost.get()
    }

    fn reopen(&self) -> Result<Rc<Self>, GpuFramesError> {
        // Make the shared lookup open a new device rather than hand this one back
        self.lost.set(true);
        Self::shared(self.adapter)
    }
}

impl OpensFrames for Device {
    fn open(
        &self,
        kept: &mut Vec<Kept>,
        frame: &SharedTextureFrame<'_>,
        shape: Shape,
    ) -> Result<Texture, GpuFramesError> {
        let surface = NonNull::new(frame.io_surface().as_ptr().cast::<IOSurfaceRef>())
            .ok_or_else(|| GpuFramesError::failed("a frame came without its surface"))?;
        // SAFETY: CEF lends a live surface for the callback
        let surface = unsafe { surface.as_ref() };
        let id = surface.id();
        if let Some(found) = kept.iter().find(|kept| kept.surface.id() == id) {
            return Ok(found.texture.clone());
        }
        if surface.width() != shape.width as usize || surface.height() != shape.height as usize {
            return Err(GpuFramesError::unsupported(format!(
                "CEF's surface is {}x{}, its frame {}x{}",
                surface.width(),
                surface.height(),
                shape.width,
                shape.height
            )));
        }
        let texture = self.wrap(surface, shape)?;
        if kept.len() == KEPT_OPEN {
            kept.remove(0);
        }
        kept.push(Kept {
            // SAFETY: the pointer is a live CF object; the retain balances the drop
            surface: unsafe { CFRetained::retain(NonNull::from(surface)) },
            texture: texture.clone(),
        });
        Ok(texture)
    }
}
