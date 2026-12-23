//! Linux private device of the frame ring.
//!
//! A Vulkan device imports CEF's dmabufs, waits on the fences Chromium left in
//! them and copies into dmabufs Kurogane exports. The buffers belong to the
//! outside between frames. Each copy takes them from the outside and gives
//! them back. CEF's come from the foreign queue family. The slots come from
//! the external one (the host's device of this driver). Everything but the
//! dmabufs stays on CEF's UI thread (the one thread that paints).

use std::cell::{Cell, RefCell};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::rc::{Rc, Weak};
use std::sync::OnceLock;

use ash::vk;
use tracing::info;

use super::error::{GpuFramesError, GpuFramesErrorKind};
use super::fence::{CopyState, wait_for_copy};
use super::writer::{CopyStep, FrameDevice, OpensFrames, assert_staged};
use super::{GpuAdapter, GpuChoice, Shape};
use crate::offscreen::frame::{PixelFrame, PixelRect, SharedTextureFrame, TextureFormat};

/// Textures of CEF's a browser keeps open. That is more than its pool hands out
/// at a steady size.
const KEPT_OPEN: usize = 4;

/// Longest wait on the fence in nanoseconds before the device's state is read
/// again. A lost device must not hold CEF's UI thread for good.
const WAIT_SLICE: u64 = 100_000_000;

/// Returns the ring's error that `message` tells for a call that failed with
/// `error`. The error's kind is the one its code names.
fn failure(message: impl Into<String>, error: vk::Result) -> GpuFramesError {
    let kind = match error {
        vk::Result::ERROR_DEVICE_LOST => GpuFramesErrorKind::DeviceLost,
        vk::Result::ERROR_OUT_OF_HOST_MEMORY | vk::Result::ERROR_OUT_OF_DEVICE_MEMORY => {
            GpuFramesErrorKind::OutOfMemory
        }
        vk::Result::ERROR_INCOMPATIBLE_DRIVER
        | vk::Result::ERROR_EXTENSION_NOT_PRESENT
        | vk::Result::ERROR_FEATURE_NOT_PRESENT
        | vk::Result::ERROR_FORMAT_NOT_SUPPORTED => GpuFramesErrorKind::Unsupported,
        _ => GpuFramesErrorKind::Failed,
    };
    GpuFramesError::new(kind, message).caused_by(error)
}

/// `DRM_FORMAT_MOD_LINEAR` (the layout every importer takes).
const MOD_LINEAR: u64 = 0;

/// PCI vendor of NVIDIA. Its Linux driver attaches no fence to a dmabuf.
const NVIDIA: u32 = 0x10de;

/// `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` (`_IOWR('b', 2, struct dma_buf_export_sync_file)`).
const EXPORT_SYNC_FILE: u64 = 0xC008_6202;

/// `DMA_BUF_SYNC_READ` (a fence that holds a reader back from writes).
const SYNC_READ: u32 = 1;

/// DRM render node that names a Linux GPU as its major and minor numbers.
pub(super) type AdapterId = (u32, u32);

thread_local! {
    /// Device this thread's browsers share (alive while one of them is).
    static DEVICE: RefCell<Weak<Device>> = const { RefCell::new(Weak::new()) };
}

/// `struct dma_buf_export_sync_file`.
#[repr(C)]
struct ExportSyncFile {
    flags: u32,
    fd: i32,
}

/// Returns the fence of what `fd`'s writers have not finished.
fn write_fence(fd: BorrowedFd<'_>) -> Result<OwnedFd, GpuFramesError> {
    let mut export = ExportSyncFile {
        flags: SYNC_READ,
        fd: -1,
    };
    // SAFETY: the request takes this struct; it lives through the call
    let answered = unsafe { libc::ioctl(fd.as_raw_fd(), EXPORT_SYNC_FILE as _, &raw mut export) };
    if answered != 0 {
        let error = std::io::Error::last_os_error();
        return Err(GpuFramesError::failed("a dmabuf gave no fence").caused_by(error));
    }
    if export.fd < 0 {
        return Err(GpuFramesError::failed("a dmabuf gave no fence"));
    }
    // SAFETY: the kernel gave this descriptor to the caller alone
    Ok(unsafe { OwnedFd::from_raw_fd(export.fd) })
}

/// Returns whether a device on `physical` waits on a fence imported from its
/// file.
fn imports_fences(instance: &ash::Instance, physical: vk::PhysicalDevice) -> bool {
    let info = vk::PhysicalDeviceExternalSemaphoreInfo::default()
        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
    let mut properties = vk::ExternalSemaphoreProperties::default();
    // SAFETY: physical comes from instance and both structs live through the call
    unsafe {
        instance.get_physical_device_external_semaphore_properties(
            physical,
            &info,
            &mut properties,
        );
    }
    properties
        .external_semaphore_features
        .contains(vk::ExternalSemaphoreFeatureFlags::IMPORTABLE)
}

/// Returns why a device cannot wait for Chromium's writes to CEF's dmabufs or
/// `None` when it can. `exports_fences` asks the kernel.
fn no_texture_wait(
    vendor: u32,
    imports_fences: bool,
    exports_fences: impl FnOnce() -> bool,
) -> Option<&'static str> {
    if vendor == NVIDIA {
        Some("NVIDIA's driver leaves no fence in a dmabuf")
    } else if !imports_fences {
        Some("the Vulkan driver waits on no fence from a file")
    } else if !exports_fences() {
        Some("the kernel gives no dmabuf fence; Linux 6.0 and later do")
    } else {
        None
    }
}

/// Returns the device and inode of `fd`. They name a dmabuf for its life.
fn identity(fd: BorrowedFd<'_>) -> Result<(u64, u64), GpuFramesError> {
    // SAFETY: stat is plain data that fstat fills
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is live and stat lives through the call
    if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut stat) } != 0 {
        let error = std::io::Error::last_os_error();
        return Err(GpuFramesError::failed("a dmabuf has no inode").caused_by(error));
    }
    Ok((stat.st_dev, stat.st_ino))
}

/// Dmabuf of a slot.
#[derive(Debug)]
pub(in crate::offscreen) struct Native {
    pub(super) fd: OwnedFd,
    pub(super) stride: u32,
    pub(super) offset: u64,
    pub(super) size: u64,
    pub(super) modifier: u64,
}

/// Returns the extensions a device needs to copy into its exported slots,
/// with the texture-fence extensions only when `fences` is true.
fn needed_extensions(fences: bool) -> Vec<&'static std::ffi::CStr> {
    let mut extensions = vec![
        ash::khr::external_memory_fd::NAME,
        ash::ext::external_memory_dma_buf::NAME,
        ash::ext::image_drm_format_modifier::NAME,
    ];
    if fences {
        extensions.push(ash::khr::external_semaphore_fd::NAME);
        extensions.push(ash::ext::queue_family_foreign::NAME);
    }
    extensions
}

/// Returns the Vulkan loader loaded once for the process's life.
fn loader() -> Result<&'static ash::Entry, GpuFramesError> {
    static LOADER: OnceLock<Result<ash::Entry, GpuFramesError>> = OnceLock::new();
    LOADER
        .get_or_init(|| {
            // SAFETY: libvulkan is the system loader
            unsafe { ash::Entry::load() }
                .map_err(|e| GpuFramesError::unsupported("no Vulkan loader").caused_by(e))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Returns a Vulkan instance.
fn instance() -> Result<ash::Instance, GpuFramesError> {
    let application = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
    let info = vk::InstanceCreateInfo::default().application_info(&application);
    // SAFETY: info lives through the call
    unsafe { loader()?.create_instance(&info, None) }.map_err(|e| failure("no Vulkan instance", e))
}

/// Returns the render node of `physical` or `None` without one.
fn render_node(instance: &ash::Instance, physical: vk::PhysicalDevice) -> Option<AdapterId> {
    // SAFETY: physical comes from instance
    let extensions = unsafe { instance.enumerate_device_extension_properties(physical) }.ok()?;
    let has_drm = extensions.iter().any(|extension| {
        extension.extension_name_as_c_str() == Ok(ash::ext::physical_device_drm::NAME)
    });
    if !has_drm {
        return None;
    }
    let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
    let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
    // SAFETY: physical comes from instance; properties lives through the call
    unsafe { instance.get_physical_device_properties2(physical, &mut properties) };
    (drm.has_render != 0).then_some((drm.render_major as u32, drm.render_minor as u32))
}

/// Returns the physical device `wanted` names or the fastest kind there is for
/// `None`.
fn physical_device(
    instance: &ash::Instance,
    wanted: Option<AdapterId>,
) -> Result<vk::PhysicalDevice, GpuFramesError> {
    // SAFETY: the instance is live
    let devices = unsafe { instance.enumerate_physical_devices() }
        .map_err(|e| failure("no Vulkan devices", e))?;
    let rank = |physical: &vk::PhysicalDevice| {
        // SAFETY: physical comes from instance
        let properties = unsafe { instance.get_physical_device_properties(*physical) };
        match properties.device_type {
            vk::PhysicalDeviceType::DISCRETE_GPU => 3,
            vk::PhysicalDeviceType::INTEGRATED_GPU => 2,
            vk::PhysicalDeviceType::VIRTUAL_GPU => 1,
            _ => 0,
        }
    };
    match wanted {
        Some(node) => devices
            .iter()
            .find(|physical| render_node(instance, **physical) == Some(node))
            .copied()
            // The GPU the application started on is gone
            .ok_or_else(|| GpuFramesError::device_lost("no Vulkan device of that GPU")),
        None => devices
            .iter()
            .filter(|physical| rank(physical) > 0)
            .max_by_key(|physical| rank(physical))
            .copied()
            .ok_or_else(|| GpuFramesError::unsupported("no Vulkan GPU")),
    }
}

/// Returns the queue family to copy on. A transfer-only family goes first
/// only when it copies at any pixel; otherwise a graphics family at (1,1,1).
fn copy_family(families: &[(vk::QueueFlags, (u32, u32, u32))]) -> Option<u32> {
    let transfer_only = families.iter().position(|(flags, granularity)| {
        flags.contains(vk::QueueFlags::TRANSFER)
            && !flags.intersects(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
            && *granularity == (1, 1, 1)
    });
    let graphics = families.iter().position(|(flags, granularity)| {
        flags.contains(vk::QueueFlags::GRAPHICS) && *granularity == (1, 1, 1)
    });
    transfer_only.or(graphics).map(|index| index as u32)
}

/// Returns the physical device of `adapter`, a device on it and the family of
/// its queue. The copy engine's family goes first where the GPU has one apart
/// from its 3D work that copies at any pixel.
fn make_device(
    instance: &ash::Instance,
    adapter: GpuAdapter,
) -> Result<(vk::PhysicalDevice, ash::Device, u32, bool), GpuFramesError> {
    let physical = physical_device(instance, Some(adapter.0))?;
    // SAFETY: physical comes from instance
    let families = unsafe { instance.get_physical_device_queue_family_properties(physical) };
    let families: Vec<_> = families
        .iter()
        .map(|family| {
            let granularity = family.min_image_transfer_granularity;
            (
                family.queue_flags,
                (granularity.width, granularity.height, granularity.depth),
            )
        })
        .collect();
    let family = copy_family(&families)
        .ok_or_else(|| GpuFramesError::unsupported("no queue that copies"))?;

    let priorities = [1.0];
    let queues = [vk::DeviceQueueCreateInfo::default()
        .queue_family_index(family)
        .queue_priorities(&priorities)];
    // A driver without the semaphore or foreign-family extension still takes
    // pixel frames into exported slots; only ask for them when it has both.
    // SAFETY: physical comes from instance
    let available =
        unsafe { instance.enumerate_device_extension_properties(physical) }.unwrap_or_default();
    let supports_fences = imports_fences(instance, physical)
        && [
            ash::khr::external_semaphore_fd::NAME,
            ash::ext::queue_family_foreign::NAME,
        ]
        .iter()
        .all(|name| {
            available
                .iter()
                .any(|extension| extension.extension_name_as_c_str() == Ok(*name))
        });
    let names = needed_extensions(supports_fences);
    let extensions: Vec<_> = names.iter().map(|name| name.as_ptr()).collect();
    let info = vk::DeviceCreateInfo::default()
        .queue_create_infos(&queues)
        .enabled_extension_names(&extensions);
    // SAFETY: physical comes from instance and info lives through the call
    let device = unsafe { instance.create_device(physical, &info, None) }
        .map_err(|e| failure("no Vulkan device", e))?;
    Ok((physical, device, family, supports_fences))
}

/// Returns the adapter of `choice`.
pub(super) fn adapter(choice: GpuChoice) -> Result<GpuAdapter, GpuFramesError> {
    if let GpuChoice::Adapter(adapter) = choice {
        return Ok(adapter);
    }
    let instance = instance()?;
    let node = physical_device(&instance, None)
        .ok()
        .and_then(|physical| render_node(&instance, physical));
    // SAFETY: nothing of the instance outlives this
    unsafe { instance.destroy_instance(None) };
    node.map(GpuAdapter)
        .ok_or_else(|| GpuFramesError::unsupported("no GPU with a render node"))
}

/// Returns the switch that pins Chromium to `adapter`.
pub(super) fn pin_switch(adapter: GpuAdapter) -> Option<(&'static str, String)> {
    let (_, minor) = adapter.0;
    Some(("render-node-override", format!("/dev/dri/renderD{minor}")))
}

/// Returns `format` as a Vulkan format.
fn vk_format(format: TextureFormat) -> vk::Format {
    match format {
        TextureFormat::Rgba8 => vk::Format::R8G8B8A8_UNORM,
        TextureFormat::Bgra8 => vk::Format::B8G8R8A8_UNORM,
    }
}

/// Vulkan objects everything else of the device keeps alive.
struct Core {
    instance: ash::Instance,
    physical: vk::PhysicalDevice,
    device: ash::Device,
    memory_fd: ash::khr::external_memory_fd::Device,
    semaphore_fd: ash::khr::external_semaphore_fd::Device,
    modifiers: ash::ext::image_drm_format_modifier::Device,
    memory_types: vk::PhysicalDeviceMemoryProperties,
    pool: vk::CommandPool,
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    /// Semaphore waited on for Chromium's write; it holds each frame's fence
    /// for its submit.
    written: vk::Semaphore,
    /// Whether a submitted copy may still run. No image or staging leaves while
    /// it does.
    pending: Cell<bool>,
}

impl Drop for Core {
    fn drop(&mut self) {
        // SAFETY: every object below came from this device or is null when the
        // open failed and destroys nothing; the idle wait ends their use and the
        // last holder of Core is going
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_semaphore(self.written, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

impl Core {
    /// Returns the planes this GPU's copies take in `format` under `modifier`
    /// or `None` for a modifier they do not take. An implicit layout has no
    /// entry.
    fn modifier_planes(&self, format: vk::Format, modifier: u64) -> Option<usize> {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut properties = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: physical comes from instance; properties lives through the call
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical,
                format,
                &mut properties,
            );
        }
        let mut modifiers = vec![
            vk::DrmFormatModifierPropertiesEXT::default();
            list.drm_format_modifier_count as usize
        ];
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut modifiers);
        let mut properties = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: as above; the array holds the count just read
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical,
                format,
                &mut properties,
            );
        }
        modifiers
            .iter()
            .find(|found| {
                found.drm_format_modifier == modifier
                    && found
                        .drm_format_modifier_tiling_features
                        .contains(vk::FormatFeatureFlags::TRANSFER_SRC)
            })
            .map(|found| found.drm_format_modifier_plane_count as usize)
    }

    /// Returns a memory type of `bits` with `flags` or else any of `bits`.
    fn memory_type(&self, bits: u32, flags: vk::MemoryPropertyFlags) -> Option<u32> {
        let types = &self.memory_types;
        let with_flags = (0..types.memory_type_count).find(|&index| {
            bits & (1 << index) != 0
                && types.memory_types[index as usize]
                    .property_flags
                    .contains(flags)
        });
        with_flags.or_else(|| (0..types.memory_type_count).find(|&i| bits & (1 << i) != 0))
    }
}

/// Who holds an image between copies.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Holder {
    /// This device for a popup layer.
    Device,
    /// Nobody for a slot never written.
    Nobody,
    /// Outside in the layout it reads.
    Outside,
}

/// Image on the device with its memory.
pub(in crate::offscreen) struct Image {
    core: Rc<Core>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    holder: Cell<Holder>,
    /// Queue family the image goes out to and comes back from. A slot goes to
    /// the host's device of this driver; a frame of Chromium's goes to any. A
    /// popup layer never leaves.
    outside: u32,
    /// Fence of a frame's write that the copy reading it takes.
    fence: Cell<Option<OwnedFd>>,
}

impl Drop for Image {
    fn drop(&mut self) {
        assert!(
            !self.core.pending.get(),
            "an image of the ring left while a copy may use it"
        );
        // SAFETY: no copy is pending as asserted; both objects came from this
        // device or are null when a build failed and destroy nothing
        unsafe {
            self.core.device.destroy_image(self.image, None);
            self.core.device.free_memory(self.memory, None);
        }
    }
}

/// Staging memory of a browser's software frames.
pub(in crate::offscreen) struct Staging {
    core: Rc<Core>,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapped: *mut u8,
    stride: usize,
    shape: Shape,
}

impl Drop for Staging {
    fn drop(&mut self) {
        assert!(
            !self.core.pending.get(),
            "staging of the ring left while a copy may use it"
        );
        // SAFETY: as Image's
        unsafe {
            self.core.device.destroy_buffer(self.buffer, None);
            self.core.device.free_memory(self.memory, None);
        }
    }
}

/// CEF's dmabuf kept open between frames.
pub(in crate::offscreen) struct Kept {
    /// Descriptor open while kept; that keeps its inode from naming another.
    _fd: OwnedFd,
    /// Device and inode the descriptor had when it was kept.
    name: (u64, u64),
    image: Rc<Image>,
}

/// Private device of this process's browsers. UI thread alone.
pub(in crate::offscreen) struct Device {
    adapter: GpuAdapter,
    core: Rc<Core>,
    queue: vk::Queue,
    family: u32,
    /// Whether a dmabuf's writes are fenced and the kernel gives the fences.
    fences_dmabufs: bool,
    lost: Cell<bool>,
}

/// Returns the part of an image a copy names.
fn layers() -> vk::ImageSubresourceLayers {
    vk::ImageSubresourceLayers::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .layer_count(1)
}

/// Returns a copy of `width` by `height` from (`x`, `y`) to (`to_x`, `to_y`).
fn region_copy(x: u32, y: u32, to_x: u32, to_y: u32, width: u32, height: u32) -> vk::ImageCopy {
    vk::ImageCopy::default()
        .src_subresource(layers())
        .dst_subresource(layers())
        .src_offset(vk::Offset3D {
            x: x as i32,
            y: y as i32,
            z: 0,
        })
        .dst_offset(vk::Offset3D {
            x: to_x as i32,
            y: to_y as i32,
            z: 0,
        })
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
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

    /// Opens a device on `adapter` with a queue of the copy engine where the
    /// GPU has one apart from its 3D work.
    fn open_on(adapter: GpuAdapter) -> Result<Self, GpuFramesError> {
        let instance = instance()?;
        let (physical, device, family, fences) = match make_device(&instance, adapter) {
            Ok(made) => made,
            Err(problem) => {
                // SAFETY: nothing made from the instance outlives it
                unsafe { instance.destroy_instance(None) };
                return Err(problem);
            }
        };
        let memory_fd = ash::khr::external_memory_fd::Device::new(&instance, &device);
        let semaphore_fd = ash::khr::external_semaphore_fd::Device::new(&instance, &device);
        let modifiers = ash::ext::image_drm_format_modifier::Device::new(&instance, &device);
        // SAFETY: physical comes from instance
        let memory_types = unsafe { instance.get_physical_device_memory_properties(physical) };
        // SAFETY: physical comes from instance
        let properties = unsafe { instance.get_physical_device_properties(physical) };
        // The core holds the device from here. Its drop destroys whatever was
        // made of it; a null handle destroys nothing
        let mut core = Core {
            instance,
            physical,
            device,
            memory_fd,
            semaphore_fd,
            modifiers,
            memory_types,
            pool: vk::CommandPool::null(),
            commands: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            written: vk::Semaphore::null(),
            pending: Cell::new(false),
        };
        // SAFETY: each info lives through its call
        unsafe {
            core.pool = core
                .device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(family)
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )
                .map_err(|e| failure("no command pool", e))?;
            core.commands = core
                .device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(core.pool)
                        .command_buffer_count(1),
                )
                .map_err(|e| failure("no command buffer", e))?[0];
            core.fence = core
                .device
                .create_fence(&vk::FenceCreateInfo::default(), None)
                .map_err(|e| failure("no fence", e))?;
            core.written = core
                .device
                .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
                .map_err(|e| failure("no semaphore", e))?;
        }
        // SAFETY: the family was asked for with one queue
        let queue = unsafe { core.device.get_device_queue(family, 0) };
        let mut opened = Self {
            adapter,
            core: Rc::new(core),
            queue,
            family,
            fences_dmabufs: false,
            lost: Cell::new(false),
        };
        match no_texture_wait(properties.vendor_id, fences, || opened.exports_fences()) {
            Some(reason) => info!("offscreen frame rings on this GPU take pixel frames: {reason}"),
            None => opened.fences_dmabufs = true,
        }
        Ok(opened)
    }

    /// Returns whether the kernel gives a dmabuf's fences. Linux 6.0 and later
    /// do.
    fn exports_fences(&self) -> bool {
        let shape = Shape {
            width: 1,
            height: 1,
            format: TextureFormat::Bgra8,
        };
        self.make_exported(shape)
            .is_ok_and(|(native, _)| write_fence(native.fd.as_fd()).is_ok())
    }

    /// Records a barrier of `image`. With `acquire` it takes the image from the
    /// outside for `layout`; without it gives the image back from `layout`.
    fn share(&self, image: &Image, layout: vk::ImageLayout, acquire: bool) {
        let ignored = vk::QUEUE_FAMILY_IGNORED;
        let general = vk::ImageLayout::GENERAL;
        let (from, to, source, target) = match (image.holder.get(), acquire) {
            (Holder::Device, _) => return,
            (Holder::Nobody, true) => (vk::ImageLayout::UNDEFINED, layout, ignored, ignored),
            (Holder::Outside, true) => (general, layout, image.outside, self.family),
            (_, false) => (layout, general, self.family, image.outside),
        };
        self.barrier(image.image, from, to, source, target);
        if !acquire {
            image.holder.set(Holder::Outside);
        }
    }

    fn barrier(
        &self,
        image: vk::Image,
        from: vk::ImageLayout,
        to: vk::ImageLayout,
        source: u32,
        target: u32,
    ) {
        let range = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        let barrier = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::MEMORY_WRITE | vk::AccessFlags::MEMORY_READ)
            .dst_access_mask(vk::AccessFlags::MEMORY_WRITE | vk::AccessFlags::MEMORY_READ)
            .old_layout(from)
            .new_layout(to)
            .src_queue_family_index(source)
            .dst_queue_family_index(target)
            .image(image)
            .subresource_range(range);
        // SAFETY: the command buffer is recording and image is of this device
        unsafe {
            self.core.device.cmd_pipeline_barrier(
                self.core.commands,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier],
            );
        }
    }

    /// Records a copy between `from` and `to`.
    fn copy_image(&self, from: &Image, to: &Image, region: vk::ImageCopy) {
        let source = vk::ImageLayout::TRANSFER_SRC_OPTIMAL;
        let target = vk::ImageLayout::TRANSFER_DST_OPTIMAL;
        self.share(from, source, true);
        self.share(to, target, true);
        // SAFETY: the command buffer is recording and the images are in the
        // layouts named
        unsafe {
            self.core.device.cmd_copy_image(
                self.core.commands,
                from.image,
                source,
                to.image,
                target,
                &[region],
            );
        }
        self.share(to, target, false);
        self.share(from, source, false);
    }

    /// Records `copy` and keeps a fence it must wait on.
    fn record(
        &self,
        copy: &CopyStep<'_, Self>,
        fence: &mut Option<OwnedFd>,
    ) -> Result<(), GpuFramesError> {
        let wait = |fence: &mut Option<OwnedFd>, source: &Image| {
            let Some(fd) = source.fence.take() else {
                return Ok(());
            };
            if fence.replace(fd).is_some() {
                return Err(GpuFramesError::unsupported(
                    "a copy run reads two frames with fences",
                ));
            }
            Ok(())
        };
        match copy {
            CopyStep::Frame { from, to, region } => {
                wait(fence, from)?;
                let (x, y) = (region.x, region.y);
                let copied = region_copy(x, y, x, y, region.width, region.height);
                self.copy_image(from, to, copied);
            }
            CopyStep::Layer {
                from,
                to,
                width,
                height,
            } => {
                wait(fence, from)?;
                self.barrier(
                    to.image,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::QUEUE_FAMILY_IGNORED,
                    vk::QUEUE_FAMILY_IGNORED,
                );
                self.copy_image(from, to, region_copy(0, 0, 0, 0, *width, *height));
                self.barrier(
                    to.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    vk::QUEUE_FAMILY_IGNORED,
                    vk::QUEUE_FAMILY_IGNORED,
                );
            }
            CopyStep::Popup { from, to, place } => {
                let copied = region_copy(0, 0, place.x, place.y, place.width, place.height);
                self.copy_image(from, to, copied);
            }
            CopyStep::Staged { from, to, region } => {
                let layout = vk::ImageLayout::TRANSFER_DST_OPTIMAL;
                self.share(to, layout, true);
                let copied = vk::BufferImageCopy::default()
                    .buffer_offset((region.y as usize * from.stride + region.x as usize * 4) as u64)
                    .buffer_row_length((from.stride / 4) as u32)
                    .image_subresource(layers())
                    .image_offset(vk::Offset3D {
                        x: region.x as i32,
                        y: region.y as i32,
                        z: 0,
                    })
                    .image_extent(vk::Extent3D {
                        width: region.width,
                        height: region.height,
                        depth: 1,
                    });
                // SAFETY: the command buffer is recording and the slot is in
                // the layout named
                unsafe {
                    self.core.device.cmd_copy_buffer_to_image(
                        self.core.commands,
                        from.buffer,
                        to.image,
                        layout,
                        &[copied],
                    );
                }
                self.share(to, layout, false);
            }
        }
        Ok(())
    }

    /// Makes `fence` the wait of the next submit.
    fn wait_on(&self, fence: OwnedFd) -> Result<(), GpuFramesError> {
        let raw: RawFd = fence.as_raw_fd();
        let info = vk::ImportSemaphoreFdInfoKHR::default()
            .semaphore(self.core.written)
            .flags(vk::SemaphoreImportFlags::TEMPORARY)
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
            .fd(raw);
        // SAFETY: info lives through the call; the driver owns the descriptor
        // from a successful import on
        unsafe { self.core.semaphore_fd.import_semaphore_fd(&info) }
            .map_err(|e| failure("a frame's fence did not import", e))?;
        std::mem::forget(fence);
        Ok(())
    }

    /// Waits for the fence and reads it once a wait cannot be made. A fence
    /// that cannot be reset takes the device out of use.
    fn wait(&self) -> Result<(), GpuFramesError> {
        let core = &self.core;
        let lost = |e: vk::Result| {
            self.lost.set(true);
            CopyState::Lost(GpuFramesError::device_lost("the private device is lost").caused_by(e))
        };
        let waited = wait_for_copy(
            // SAFETY: the fence is of this device
            || match unsafe { core.device.wait_for_fences(&[core.fence], true, WAIT_SLICE) } {
                Ok(()) => Some(CopyState::Done),
                Err(vk::Result::TIMEOUT) => Some(CopyState::Running),
                Err(vk::Result::ERROR_DEVICE_LOST) => Some(lost(vk::Result::ERROR_DEVICE_LOST)),
                Err(_) => None,
            },
            // SAFETY: the fence is of this device
            || match unsafe { core.device.get_fence_status(core.fence) } {
                Ok(true) => CopyState::Done,
                Ok(false) => CopyState::Running,
                Err(e) => lost(e),
            },
        );
        // The copy ended or its device is lost and runs nothing more
        core.pending.set(false);
        waited?;
        // SAFETY: the fence has signaled and nothing waits on it
        if let Err(e) = unsafe { core.device.reset_fences(&[core.fence]) } {
            self.lost.set(true);
            return Err(GpuFramesError::device_lost("no fence reset").caused_by(e));
        }
        Ok(())
    }

    /// Returns a new image with a dmabuf of `shape` to export.
    fn make_exported(&self, shape: Shape) -> Result<(Native, Image), GpuFramesError> {
        let core = &self.core;
        let modifiers = [MOD_LINEAR];
        let mut list =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&modifiers);
        let mut external = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let create = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format(shape.format))
            .extent(vk::Extent3D {
                width: shape.width,
                height: shape.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(
                vk::ImageUsageFlags::TRANSFER_DST
                    | vk::ImageUsageFlags::TRANSFER_SRC
                    | vk::ImageUsageFlags::SAMPLED,
            )
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut list)
            .push_next(&mut external);
        // SAFETY: each info lives through its call, the image is fresh and the
        // memory is dedicated to it. The slot's drop frees what was made when a
        // step fails. The descriptor is the caller's alone
        unsafe {
            let mut slot = Image {
                core: Rc::clone(core),
                image: core.device.create_image(&create, None).map_err(|e| {
                    failure(format!("no slot of {}x{}", shape.width, shape.height), e)
                })?,
                memory: vk::DeviceMemory::null(),
                holder: Cell::new(Holder::Nobody),
                outside: vk::QUEUE_FAMILY_EXTERNAL,
                fence: Cell::new(None),
            };
            let needs = core.device.get_image_memory_requirements(slot.image);
            let index = core
                .memory_type(
                    needs.memory_type_bits,
                    vk::MemoryPropertyFlags::DEVICE_LOCAL,
                )
                .ok_or_else(|| GpuFramesError::unsupported("no memory type for a slot"))?;
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(slot.image);
            let mut export = vk::ExportMemoryAllocateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let allocate = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(index)
                .push_next(&mut dedicated)
                .push_next(&mut export);
            slot.memory = core
                .device
                .allocate_memory(&allocate, None)
                .map_err(|e| failure("no slot memory", e))?;
            core.device
                .bind_image_memory(slot.image, slot.memory, 0)
                .map_err(|e| failure("no slot memory", e))?;
            let fd = core
                .memory_fd
                .get_memory_fd(
                    &vk::MemoryGetFdInfoKHR::default()
                        .memory(slot.memory)
                        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
                )
                .map_err(|e| failure("no dmabuf of a slot", e))?;
            let fd = OwnedFd::from_raw_fd(fd);
            let layout = core.device.get_image_subresource_layout(
                slot.image,
                vk::ImageSubresource::default()
                    .aspect_mask(vk::ImageAspectFlags::MEMORY_PLANE_0_EXT),
            );
            let mut properties = vk::ImageDrmFormatModifierPropertiesEXT::default();
            core.modifiers
                .get_image_drm_format_modifier_properties(slot.image, &mut properties)
                .map_err(|e| failure("no modifier of a slot", e))?;
            let native = Native {
                fd,
                stride: layout.row_pitch as u32,
                offset: layout.offset,
                size: needs.size,
                modifier: properties.drm_format_modifier,
            };
            Ok((native, slot))
        }
    }

    /// Imports the dmabuf of `frame` with its planes in one buffer.
    fn import(
        &self,
        frame: &SharedTextureFrame<'_>,
        shape: Shape,
    ) -> Result<Image, GpuFramesError> {
        let core = &self.core;
        let planes: Vec<_> = frame.planes().collect();
        let first = planes
            .first()
            .ok_or_else(|| GpuFramesError::failed("a frame came without its planes"))?;
        let format = vk_format(shape.format);
        let modifier = frame.modifier();
        match core.modifier_planes(format, modifier) {
            Some(count) if count == planes.len() => {}
            Some(count) => {
                return Err(GpuFramesError::unsupported(format!(
                    "CEF's dmabuf has {} planes where modifier {modifier:#x} has {count}",
                    planes.len()
                )));
            }
            None => {
                return Err(GpuFramesError::unsupported(format!(
                    "this GPU's Vulkan cannot copy from a dmabuf of modifier {modifier:#x}"
                )));
            }
        }
        let layouts: Vec<vk::SubresourceLayout> = planes
            .iter()
            .map(|plane| vk::SubresourceLayout {
                offset: plane.offset,
                size: 0,
                row_pitch: u64::from(plane.stride),
                array_pitch: 0,
                depth_pitch: 0,
            })
            .collect();
        let mut explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(&layouts);
        let mut external = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let create = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width: shape.width,
                height: shape.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut explicit)
            .push_next(&mut external);
        // SAFETY: each info lives through its call and the image is fresh. The
        // driver owns the duplicate from a successful allocation on. The image's
        // drop frees what was made when a step fails
        unsafe {
            let mut image = Image {
                core: Rc::clone(core),
                image: core
                    .device
                    .create_image(&create, None)
                    .map_err(|e| failure("CEF's dmabuf does not import", e))?,
                memory: vk::DeviceMemory::null(),
                holder: Cell::new(Holder::Outside),
                outside: vk::QUEUE_FAMILY_FOREIGN_EXT,
                fence: Cell::new(None),
            };
            let needs = core.device.get_image_memory_requirements(image.image);
            let duplicate = first
                .fd
                .try_clone_to_owned()
                .map_err(|e| GpuFramesError::failed("no dmabuf descriptor").caused_by(e))?;
            let mut fd_bits = vk::MemoryFdPropertiesKHR::default();
            core.memory_fd
                .get_memory_fd_properties(
                    vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                    duplicate.as_raw_fd(),
                    &mut fd_bits,
                )
                .map_err(|e| failure("CEF's dmabuf does not import", e))?;
            let bits = needs.memory_type_bits & fd_bits.memory_type_bits;
            let index = core
                .memory_type(bits, vk::MemoryPropertyFlags::empty())
                .ok_or_else(|| GpuFramesError::unsupported("no memory type for CEF's dmabuf"))?;
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image.image);
            let mut import = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(duplicate.as_raw_fd());
            let allocate = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(index)
                .push_next(&mut dedicated)
                .push_next(&mut import);
            image.memory = core
                .device
                .allocate_memory(&allocate, None)
                .map_err(|e| failure("CEF's dmabuf does not import", e))?;
            std::mem::forget(duplicate);
            core.device
                .bind_image_memory(image.image, image.memory, 0)
                .map_err(|e| failure("CEF's dmabuf does not bind", e))?;
            Ok(image)
        }
    }
}

impl FrameDevice for Device {
    type Native = Native;
    type Slot = Image;
    type Texture = Rc<Image>;
    type Kept = Vec<Kept>;
    type Staging = Staging;

    fn make_slot(&self, shape: Shape) -> Result<(Native, Image), GpuFramesError> {
        self.make_exported(shape)
    }

    fn make_layer(&self, shape: Shape) -> Result<Rc<Image>, GpuFramesError> {
        let core = &self.core;
        let create = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format(shape.format))
            .extent(vk::Extent3D {
                width: shape.width,
                height: shape.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: each info lives through its call and the image is fresh. The
        // layer's drop frees what was made when a step fails
        unsafe {
            let mut layer = Image {
                core: Rc::clone(core),
                image: core
                    .device
                    .create_image(&create, None)
                    .map_err(|e| failure("no popup layer", e))?,
                memory: vk::DeviceMemory::null(),
                holder: Cell::new(Holder::Device),
                outside: vk::QUEUE_FAMILY_IGNORED,
                fence: Cell::new(None),
            };
            let needs = core.device.get_image_memory_requirements(layer.image);
            let index = core
                .memory_type(
                    needs.memory_type_bits,
                    vk::MemoryPropertyFlags::DEVICE_LOCAL,
                )
                .ok_or_else(|| GpuFramesError::unsupported("no memory type for a layer"))?;
            layer.memory = core
                .device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(needs.size)
                        .memory_type_index(index),
                    None,
                )
                .map_err(|e| failure("no popup layer", e))?;
            core.device
                .bind_image_memory(layer.image, layer.memory, 0)
                .map_err(|e| failure("no popup layer", e))?;
            Ok(Rc::new(layer))
        }
    }

    fn make_staging(&self, shape: Shape) -> Result<Staging, GpuFramesError> {
        let core = &self.core;
        let stride = shape.width as usize * 4;
        let size = (stride * shape.height as usize) as u64;
        // SAFETY: each info lives through its call; the buffer is fresh and maps
        // whole for its life. The staging's drop frees what was made when a step
        // fails
        unsafe {
            let mut staging = Staging {
                core: Rc::clone(core),
                buffer: core
                    .device
                    .create_buffer(
                        &vk::BufferCreateInfo::default()
                            .size(size)
                            .usage(vk::BufferUsageFlags::TRANSFER_SRC),
                        None,
                    )
                    .map_err(|e| failure("no staging memory", e))?,
                memory: vk::DeviceMemory::null(),
                mapped: std::ptr::null_mut(),
                stride,
                shape,
            };
            let needs = core.device.get_buffer_memory_requirements(staging.buffer);
            let flags =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let index = core
                .memory_type(needs.memory_type_bits, flags)
                .ok_or_else(|| GpuFramesError::unsupported("no memory type for staging"))?;
            staging.memory = core
                .device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(needs.size)
                        .memory_type_index(index),
                    None,
                )
                .map_err(|e| failure("no staging memory", e))?;
            core.device
                .bind_buffer_memory(staging.buffer, staging.memory, 0)
                .map_err(|e| failure("no staging memory", e))?;
            staging.mapped = core
                .device
                .map_memory(
                    staging.memory,
                    0,
                    vk::WHOLE_SIZE,
                    vk::MemoryMapFlags::empty(),
                )
                .map_err(|e| failure("no staging map", e))?
                .cast();
            Ok(staging)
        }
    }

    fn stage(&self, staging: &mut Staging, frame: &PixelFrame<'_>, region: PixelRect) {
        assert_staged(staging.shape, frame, region);
        let row_bytes = region.width as usize * 4;
        for row in region.y as usize..(region.y + region.height) as usize {
            let start = row * frame.stride() + region.x as usize * 4;
            let from = &frame.bytes()[start..start + row_bytes];
            // SAFETY: the mapping holds stride bytes for each row of its shape;
            // assert_staged holds the region inside that shape and no copy runs
            // while this writes
            unsafe {
                let to = staging
                    .mapped
                    .add(row * staging.stride + region.x as usize * 4);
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
        let core = &self.core;
        let mut fence = None;
        // SAFETY: the wait below ends the buffer's last use; that leaves it free
        // at each reset
        unsafe {
            core.device
                .reset_command_buffer(core.commands, vk::CommandBufferResetFlags::empty())
                .map_err(|e| failure("no command reset", e))?;
            core.device
                .begin_command_buffer(core.commands, &vk::CommandBufferBeginInfo::default())
                .map_err(|e| failure("no command begin", e))?;
        }
        for copy in copies {
            self.record(copy, &mut fence)?;
        }
        // SAFETY: the buffer is recording
        unsafe { core.device.end_command_buffer(core.commands) }
            .map_err(|e| failure("no command end", e))?;

        // Chromium writes one frame at a time; that leaves one fence to wait on
        let waits = fence
            .map(|fence| self.wait_on(fence))
            .transpose()?
            .is_some();
        let semaphores = [core.written];
        let stages = [vk::PipelineStageFlags::ALL_COMMANDS];
        let buffers = [core.commands];
        let mut submit = vk::SubmitInfo::default().command_buffers(&buffers);
        if waits {
            submit = submit
                .wait_semaphores(&semaphores)
                .wait_dst_stage_mask(&stages);
        }
        // SAFETY: every array lives through the call and the fence is unsignaled
        if let Err(e) = unsafe { core.device.queue_submit(self.queue, &[submit], core.fence) } {
            self.lost.set(e == vk::Result::ERROR_DEVICE_LOST);
            return Err(failure("no submit", e));
        }
        core.pending.set(true);
        self.wait()
    }

    fn is_lost(&self) -> bool {
        self.lost.get()
    }

    fn waits_on_textures(&self) -> bool {
        self.fences_dmabufs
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
    ) -> Result<Rc<Image>, GpuFramesError> {
        let first = frame
            .planes()
            .next()
            .ok_or_else(|| GpuFramesError::failed("a frame came without its planes"))?;
        let name = identity(first.fd.as_fd())?;
        // The image imports one dmabuf and waits on its fence alone
        for plane in frame.planes().skip(1) {
            if identity(plane.fd.as_fd())? != name {
                return Err(GpuFramesError::unsupported(
                    "CEF's frame has its planes in separate dmabufs",
                ));
            }
        }
        // A copy without the fence would read a frame Chromium is still writing
        let fence = write_fence(first.fd.as_fd())?;
        if let Some(found) = kept.iter().find(|kept| kept.name == name) {
            found.image.fence.set(Some(fence));
            return Ok(Rc::clone(&found.image));
        }
        let image = Rc::new(self.import(frame, shape)?);
        image.fence.set(Some(fence));
        let fd = first
            .fd
            .try_clone_to_owned()
            .map_err(|e| GpuFramesError::failed("no dmabuf descriptor").caused_by(e))?;
        if kept.len() == KEPT_OPEN {
            kept.remove(0);
        }
        kept.push(Kept {
            _fd: fd,
            name,
            image: Rc::clone(&image),
        });
        Ok(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn textures_need_a_fence_from_the_kernel_and_into_the_driver() {
        let unasked = || -> bool { panic!("the kernel is asked last") };
        assert!(no_texture_wait(NVIDIA, true, unasked).is_some());
        assert!(no_texture_wait(0x8086, false, unasked).is_some());
        assert!(no_texture_wait(0x8086, true, || false).is_some());
        assert_eq!(no_texture_wait(0x8086, true, || true), None);
    }

    #[test]
    fn a_coarse_transfer_family_is_not_the_fallback_for_graphics() {
        let coarse = (vk::QueueFlags::TRANSFER, (4, 4, 1));
        let graphics = (
            vk::QueueFlags::GRAPHICS | vk::QueueFlags::TRANSFER,
            (1, 1, 1),
        );
        assert_eq!(copy_family(&[coarse, graphics]), Some(1));
        assert_eq!(copy_family(&[coarse]), None);
        let fine = (vk::QueueFlags::TRANSFER, (1, 1, 1));
        assert_eq!(copy_family(&[fine, graphics]), Some(0));
    }
}
