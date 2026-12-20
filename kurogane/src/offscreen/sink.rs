//! Where an offscreen browser's frames go.

use std::fmt;

use super::paint::{OnSharedTexture, PixelSink};
use super::{Layer, PixelFrame, SharedTextureFrame};

/// Where an offscreen browser's frames go for
/// [`OffscreenOptions::frames`](crate::OffscreenOptions::frames).
///
/// A callback runs on the thread that started the application (CEF's UI
/// thread). It runs inside [`AppInstance::pump`](crate::AppInstance::pump) for
/// an application that pumps. It may hold what cannot leave that thread (a
/// texture of the host's for example). A callback that panics ends the
/// browser's frames.
pub struct FrameSink(pub(super) Sink);

/// Where frames go as the application chose.
pub(super) enum Sink {
    Pixels(PixelSink),
    SharedTexture {
        texture: OnSharedTexture,
        software: Option<PixelSink>,
    },
    /// Frame ring made as the browser opens.
    #[cfg(feature = "gpu-frames")]
    GpuFrames,
}

impl FrameSink {
    /// Each frame as pixels with a popup the page opens (a `<select>`'s for
    /// example) drawn into it.
    pub fn pixels<F>(f: F) -> Self
    where
        F: FnMut(PixelFrame<'_>) + 'static,
    {
        Self(Sink::Pixels(PixelSink::Whole(Box::new(f))))
    }

    /// Each frame as pixels with a popup the page opens as a layer of its own
    /// for the host to draw over the view. `f` gets in order the view's frames,
    /// the popup's frames with their place and the popup's end.
    pub fn pixel_layers<F>(f: F) -> Self
    where
        F: FnMut(Layer<PixelFrame<'_>>) + 'static,
    {
        Self(Sink::Pixels(PixelSink::Layers(Box::new(f))))
    }

    /// Each frame as CEF's GPU texture while Chromium composites on the GPU. A
    /// popup the page opens comes as a layer of its own.
    ///
    /// Chromium composites in software when its GPU is blocked or turned off.
    /// Those frames are dropped here;
    /// [`shared_texture_or_pixels`](Self::shared_texture_or_pixels) and
    /// [`shared_texture_or_pixel_layers`](Self::shared_texture_or_pixel_layers)
    /// take them.
    pub fn shared_texture<F>(f: F) -> Self
    where
        F: FnMut(Layer<SharedTextureFrame<'_>>) + 'static,
    {
        Self(Sink::SharedTexture {
            texture: Box::new(f),
            software: None,
        })
    }

    /// Textures to `texture` as [`shared_texture`](Self::shared_texture)
    /// gives them. The frames Chromium composites in software go to `pixels`
    /// as [`pixels`](Self::pixels) gives them.
    pub fn shared_texture_or_pixels<F, G>(texture: F, pixels: G) -> Self
    where
        F: FnMut(Layer<SharedTextureFrame<'_>>) + 'static,
        G: FnMut(PixelFrame<'_>) + 'static,
    {
        Self(Sink::SharedTexture {
            texture: Box::new(texture),
            software: Some(PixelSink::Whole(Box::new(pixels))),
        })
    }

    /// Textures to `texture` as [`shared_texture`](Self::shared_texture)
    /// gives them. The frames Chromium composites in software go to `layers`
    /// as [`pixel_layers`](Self::pixel_layers) gives them.
    pub fn shared_texture_or_pixel_layers<F, G>(texture: F, layers: G) -> Self
    where
        F: FnMut(Layer<SharedTextureFrame<'_>>) + 'static,
        G: FnMut(Layer<PixelFrame<'_>>) + 'static,
    {
        Self(Sink::SharedTexture {
            texture: Box::new(texture),
            software: Some(PixelSink::Layers(Box::new(layers))),
        })
    }

    /// Each frame in a ring of GPU textures the host leases from through
    /// [`OffscreenBrowser::gpu_frames`](crate::OffscreenBrowser::gpu_frames).
    ///
    /// The application starts with [`App::gpu_frames`](crate::App::gpu_frames).
    /// The ring copies each frame on a device of its own and waits only for that
    /// copy. A lease stays valid as long as the host holds it.
    ///
    /// NVIDIA's Linux driver attaches no fence to CEF's textures. On it the
    /// ring fills from Chromium's pixel frames. The host's code stays the same.
    #[cfg(feature = "gpu-frames")]
    pub fn gpu_frames() -> Self {
        Self(Sink::GpuFrames)
    }
}

// By hand because the callbacks have no Debug
impl fmt::Debug for FrameSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match &self.0 {
            Sink::Pixels(PixelSink::Whole(_)) => "pixels",
            Sink::Pixels(PixelSink::Layers(_)) => "pixel_layers",
            Sink::SharedTexture { software: None, .. } => "shared_texture",
            Sink::SharedTexture {
                software: Some(PixelSink::Whole(_)),
                ..
            } => "shared_texture_or_pixels",
            Sink::SharedTexture {
                software: Some(PixelSink::Layers(_)),
                ..
            } => "shared_texture_or_pixel_layers",
            #[cfg(feature = "gpu-frames")]
            Sink::GpuFrames => "gpu_frames",
        };
        f.debug_tuple("FrameSink").field(&kind).finish()
    }
}
