//! Delivers offscreen browsers' frames on CEF's UI thread.
//!
//! The application's frame callbacks need not be `Send`. They live in storage
//! of the UI thread. That is the only thread that paints, runs them and drops
//! them. The render handler holds their key; CEF may release it on any thread.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::raw::c_int;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use tanso::*;
use tracing::{debug, error, warn};

use super::{Layer, OffscreenEvent, PixelFrame, PixelRect, Shared, SharedTextureFrame};
#[cfg(feature = "gpu-frames")]
use super::ring::{GpuFramesError, chain};

/// Frame callback the application gives with
/// [`FrameSink::pixels`](crate::FrameSink::pixels).
pub(crate) type OnPixels = Box<dyn FnMut(PixelFrame<'_>)>;

/// Frame callback the application gives with
/// [`FrameSink::pixel_layers`](crate::FrameSink::pixel_layers).
pub(crate) type OnPixelLayers = Box<dyn FnMut(Layer<PixelFrame<'_>>)>;

/// Frame callback the application gives with
/// [`FrameSink::shared_texture`](crate::FrameSink::shared_texture).
pub(crate) type OnSharedTexture = Box<dyn FnMut(Layer<SharedTextureFrame<'_>>)>;

/// Where pixel frames go.
pub(crate) enum PixelSink {
    /// Whole frames with any popup drawn in.
    Whole(OnPixels),
    /// Frames of the view and of the popup as a layer each.
    Layers(OnPixelLayers),
}

/// Where an offscreen browser's frames go.
pub(crate) enum Delivery {
    /// Application's pixel frames.
    Pixels(PixelSink),
    /// Application's textures. The frames Chromium composites in software go
    /// where `software` says or nowhere.
    SharedTexture {
        texture: OnSharedTexture,
        software: Option<PixelSink>,
    },
    /// Frame ring taking textures and pixels alike.
    #[cfg(feature = "gpu-frames")]
    Ring(super::ring::Writer),
}

thread_local! {
    /// Painters of this thread's offscreen browsers. Only CEF's UI thread has any.
    static PAINTERS: RefCell<Painters> = RefCell::new(Painters::default());
}

/// Key of an offscreen browser's painter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PainterKey(u64);

#[derive(Default)]
struct Painters {
    next: u64,
    /// Painters by key (`None` while one is out delivering a frame).
    slots: HashMap<PainterKey, Option<Painter>>,
}

/// Keeps `painter` on this thread and returns its key.
pub(crate) fn keep(painter: Painter) -> PainterKey {
    PAINTERS.with_borrow_mut(|painters| {
        painters.next += 1;
        let key = PainterKey(painters.next);
        painters.slots.insert(key, Some(painter));
        key
    })
}

/// Drops the painter of `key` and its callbacks.
pub(crate) fn drop_painter(key: PainterKey) {
    // Dropped outside the borrow; a callback's drop may reach this storage
    let painter = PAINTERS.with_borrow_mut(|painters| painters.slots.remove(&key));
    drop(painter);
}

/// Runs `f` on the painter of `key`. The painter stays out of the storage
/// while `f` runs application code. Does nothing for a painter already out or
/// gone.
fn with_painter<R>(key: PainterKey, f: impl FnOnce(&mut Painter) -> R) -> Option<R> {
    let mut painter = PAINTERS.with_borrow_mut(|painters| painters.slots.get_mut(&key)?.take())?;
    let result = f(&mut painter);
    // A painter dropped meanwhile stays dropped
    let left = PAINTERS.with_borrow_mut(|painters| match painters.slots.get_mut(&key) {
        Some(slot) => {
            *slot = Some(painter);
            None
        }
        None => Some(painter),
    });
    drop(left);
    Some(result)
}

/// Returns `event` where CEF looks for it. CEF finds a popup under the pointer
/// by the popup's own place; the frames may show it moved into the view.
pub(super) fn over_popup(key: PainterKey, event: MouseEvent) -> MouseEvent {
    let moved = with_painter(key, |painter| painter.moved).flatten();
    match moved {
        Some(moved) => moved.carry(event),
        None => event,
    }
}

/// Popup drawn away from its own place. Both are in view DIPs.
#[derive(Clone, Copy)]
struct MovedPopup {
    drawn: (c_int, c_int),
    size: (c_int, c_int),
    own: (c_int, c_int),
}

impl MovedPopup {
    /// Popup CEF places at `own` and the frames show at `drawn` or `None` when
    /// it has not moved.
    fn new(own: &Rect, drawn: &Rect) -> Option<Self> {
        ((own.x, own.y) != (drawn.x, drawn.y)).then_some(Self {
            drawn: (drawn.x, drawn.y),
            size: (drawn.width, drawn.height),
            own: (own.x, own.y),
        })
    }

    /// Returns `event` on the popup's own place when it lies on the drawn one.
    fn carry(self, event: MouseEvent) -> MouseEvent {
        let (x, y) = (
            event.x.saturating_sub(self.drawn.0),
            event.y.saturating_sub(self.drawn.1),
        );
        if !(0..self.size.0).contains(&x) || !(0..self.size.1).contains(&y) {
            return event;
        }
        MouseEvent {
            x: self.own.0.saturating_add(x),
            y: self.own.1.saturating_add(y),
            ..event
        }
    }
}

/// Frames of one offscreen browser on their way out.
pub(crate) struct Painter {
    /// Where frames go or `None` once a callback panicked or the ring stopped.
    delivery: Option<Delivery>,
    /// Damage of the frame being delivered. Kept to spare an allocation each
    /// frame.
    damage: Vec<PixelRect>,
    /// Popup composed into whole frames.
    popup: Popup,
    /// Popup's place over the view in pixels for the layers.
    place: PixelRect,
    /// Popup the frames show away from its own place.
    moved: Option<MovedPopup>,
    /// Whether a software frame has come to a browser that takes textures
    /// alone.
    software_dropped: bool,
}

impl Painter {
    /// Painter delivering frames to `delivery`.
    pub(crate) fn new(delivery: Delivery) -> Self {
        Self {
            delivery: Some(delivery),
            damage: Vec::new(),
            popup: Popup::default(),
            place: PixelRect::default(),
            moved: None,
            software_dropped: false,
        }
    }

    /// Takes a frame in pixels of the view or of its popup that Chromium
    /// composited in software.
    fn paint(&mut self, element: PaintElementType, dirty: &[Rect], frame: Pixels<'_>) -> Painted {
        let Some(mut delivery) = self.delivery.take() else {
            return Painted::default();
        };
        let (goes_on, painted) = match &mut delivery {
            Delivery::Pixels(PixelSink::Whole(f))
            | Delivery::SharedTexture {
                software: Some(PixelSink::Whole(f)),
                ..
            } => (
                self.paint_whole(element, dirty, frame, &mut |frame| {
                    guarded("on_pixels", || f(frame))
                })
                .is_ok(),
                Painted::default(),
            ),
            Delivery::Pixels(PixelSink::Layers(f))
            | Delivery::SharedTexture {
                software: Some(PixelSink::Layers(f)),
                ..
            } => {
                self.damage.clear();
                self.damage.extend(dirty.iter().map(PixelRect::from_cef));
                let frame = frame.with_damage(&self.damage);
                let layer = if element == PaintElementType::POPUP {
                    Layer::Popup {
                        frame,
                        place: self.place,
                    }
                } else {
                    Layer::View(frame)
                };
                (
                    guarded("on_pixel_layers", || f(layer)).is_ok(),
                    Painted::default(),
                )
            }
            Delivery::SharedTexture { software: None, .. } => {
                if !self.software_dropped {
                    self.software_dropped = true;
                    warn!(
                        "an offscreen browser that takes shared textures alone got a frame Chromium composited in software; it drops such frames"
                    );
                }
                (true, Painted::default())
            }
            #[cfg(feature = "gpu-frames")]
            Delivery::Ring(writer) => {
                let mut published = false;
                let written = self.paint_whole(element, dirty, frame, &mut |frame| {
                    let result = writer.pixels(&frame);
                    published = writer.take_published();
                    result
                });
                // A frame of the view holds the popup the painter composes
                let mut painted = Painted::default();
                painted.repaints.view = writer.take_lost_frames();
                (painted.ring(written, published), painted)
            }
        };
        if goes_on {
            self.delivery = Some(delivery);
        }
        painted
    }

    /// Takes a frame in CEF's texture of the view or of its popup.
    fn paint_texture(
        &mut self,
        element: PaintElementType,
        dirty: &[Rect],
        info: &AcceleratedPaintInfo,
    ) -> Painted {
        let Some(mut delivery) = self.delivery.take() else {
            return Painted::default();
        };
        self.damage.clear();
        self.damage.extend(dirty.iter().map(PixelRect::from_cef));
        // SAFETY: info is the one CEF passed to the running on_accelerated_paint
        let frame = unsafe { SharedTextureFrame::new(info, &self.damage) };
        let (goes_on, painted) = match (&mut delivery, frame) {
            (_, None) => {
                debug!("an offscreen frame came without its texture");
                #[cfg(feature = "gpu-frames")]
                if matches!(&delivery, Delivery::Ring(_)) {
                    let mut painted = Painted::default();
                    let goes_on = painted.ring(
                        Err(GpuFramesError::failed(
                            "an offscreen frame came without its texture",
                        )),
                        false,
                    );
                    return {
                        if goes_on {
                            self.delivery = Some(delivery);
                        }
                        painted
                    };
                }
                (true, Painted::default())
            }
            (Delivery::SharedTexture { texture, .. }, Some(frame)) => {
                let layer = if element == PaintElementType::POPUP {
                    Layer::Popup {
                        frame,
                        place: self.place,
                    }
                } else {
                    Layer::View(frame)
                };
                (
                    guarded("on_shared_texture", || texture(layer)).is_ok(),
                    Painted::default(),
                )
            }
            #[cfg(feature = "gpu-frames")]
            (Delivery::Ring(writer), Some(frame)) => {
                let written = if element == PaintElementType::POPUP {
                    writer.popup_frame(&frame).map(|()| true)
                } else {
                    let damage = dirty.first().map(PixelRect::from_cef).unwrap_or_default();
                    writer.view_frame(&frame, damage).map(|()| false)
                };
                let published = writer.take_published();
                let lost = writer.take_lost_frames();
                // A loss takes the view and the popup's layer with it
                let mut painted = Painted {
                    repaints: Repaints {
                        view: lost || written.as_ref().is_ok_and(|needs_view| *needs_view),
                        popup: lost && self.popup.shown,
                    },
                    ..Painted::default()
                };
                (painted.ring(written.map(|_| ()), published), painted)
            }
            // CEF sends a browser of pixels no textures
            (Delivery::Pixels(_), Some(_)) => (true, Painted::default()),
        };
        if goes_on {
            self.delivery = Some(delivery);
        }
        painted
    }

    /// Shows or hides the popup.
    fn popup_shown(&mut self, shown: bool) -> Painted {
        self.popup.shown = shown;
        // CEF places a popup after it shows
        self.moved = None;
        let Some(mut delivery) = self.delivery.take() else {
            return Painted::default();
        };
        let mut painted = Painted::default();
        // The layers hear of the popup's end
        let mut goes_on = shown
            || match &mut delivery {
                Delivery::Pixels(PixelSink::Layers(f)) => {
                    guarded("on_pixel_layers", || f(Layer::PopupHidden)).is_ok()
                }
                Delivery::SharedTexture { texture, software } => {
                    guarded("on_shared_texture", || texture(Layer::PopupHidden)).is_ok()
                        && match software {
                            Some(PixelSink::Layers(f)) => {
                                guarded("on_pixel_layers", || f(Layer::PopupHidden)).is_ok()
                            }
                            _ => true,
                        }
                }
                _ => true,
            };
        // Whole frames draw the popup in
        goes_on = goes_on
            && match &mut delivery {
                Delivery::Pixels(PixelSink::Whole(f))
                | Delivery::SharedTexture {
                    software: Some(PixelSink::Whole(f)),
                    ..
                } => match self
                    .whole_popup_shown(shown, &mut |frame| guarded("on_pixels", || f(frame)))
                {
                    Ok(needs_view) => {
                        painted.repaints.view = needs_view;
                        true
                    }
                    Err(Panicked) => false,
                },
                #[cfg(feature = "gpu-frames")]
                Delivery::Ring(writer) => {
                    let written = self.whole_popup_shown(shown, &mut |frame| writer.pixels(&frame));
                    let published = writer.take_published();
                    // The ring's own popup layer for frames of textures
                    let moved = !shown && writer.place_popup(None);
                    // A frame of the view holds the popup the painter composes
                    let lost = writer.take_lost_frames();
                    painted.repaints.view =
                        moved || lost || written.as_ref().is_ok_and(|needs_view| *needs_view);
                    painted.ring(written.map(|_| ()), published)
                }
                _ => true,
            };
        if goes_on {
            self.delivery = Some(delivery);
        }
        painted
    }

    /// Places the popup at `place` in view pixels.
    fn popup_placed(&mut self, place: PixelRect) -> Painted {
        self.place = place;
        let Some(mut delivery) = self.delivery.take() else {
            return Painted::default();
        };
        let mut painted = Painted::default();
        // A layer takes a frame of the popup to carry the new place
        let layered = matches!(
            delivery,
            Delivery::Pixels(PixelSink::Layers(_)) | Delivery::SharedTexture { .. }
        );
        painted.repaints.popup = self.popup.shown && layered;
        let goes_on = match &mut delivery {
            Delivery::Pixels(PixelSink::Whole(f))
            | Delivery::SharedTexture {
                software: Some(PixelSink::Whole(f)),
                ..
            } => {
                self.popup.place = (place.x as i32, place.y as i32);
                self.deliver_composed(&mut |frame| guarded("on_pixels", || f(frame)))
                    .is_ok()
            }
            #[cfg(feature = "gpu-frames")]
            Delivery::Ring(writer) => {
                self.popup.place = (place.x as i32, place.y as i32);
                let composed = self.deliver_composed(&mut |frame| writer.pixels(&frame));
                let published = writer.take_published();
                let moved = writer.place_popup(Some(place));
                // A frame of the view holds the popup the painter composes
                let lost = writer.take_lost_frames();
                painted.repaints.view = moved || lost;
                painted.ring(composed, published)
            }
            _ => true,
        };
        if goes_on {
            self.delivery = Some(delivery);
        }
        painted
    }

    /// Delivers a whole frame of the view through `deliver` with the popup
    /// drawn in while it shows.
    fn paint_whole<E>(
        &mut self,
        element: PaintElementType,
        dirty: &[Rect],
        frame: Pixels<'_>,
        deliver: &mut impl FnMut(PixelFrame<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        if element == PaintElementType::POPUP {
            self.popup.pixels.copy_from(frame);
            return self.deliver_composed(deliver);
        }
        if !self.popup.shown {
            self.damage.clear();
            self.damage.extend(dirty.iter().map(PixelRect::from_cef));
            return deliver(frame.with_damage(&self.damage));
        }
        self.popup.view.copy_from(frame);
        self.deliver_composed(deliver)
    }

    /// Delivers the view through `deliver` with the popup drawn over it once
    /// the popup has a frame. The view goes alone before that.
    fn deliver_composed<E>(
        &mut self,
        deliver: &mut impl FnMut(PixelFrame<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        let popup = &mut self.popup;
        if !popup.shown || popup.view.is_empty() {
            return Ok(());
        }
        popup.composed.clear();
        popup.composed.extend_from_slice(&popup.view.bytes);
        if !popup.pixels.is_empty() {
            blit(&mut popup.composed, &popup.view, &popup.pixels, popup.place);
        }
        let view = Pixels {
            bytes: &popup.composed,
            width: popup.view.width,
            height: popup.view.height,
        };
        self.damage.clear();
        self.damage.push(view.whole());
        deliver(view.with_damage(&self.damage))
    }

    /// Takes the popup's showing for whole frames delivered through
    /// `deliver`. Returns whether they need a frame of the view.
    fn whole_popup_shown<E>(
        &mut self,
        shown: bool,
        deliver: &mut impl FnMut(PixelFrame<'_>) -> Result<(), E>,
    ) -> Result<bool, E> {
        if shown {
            return Ok(self.popup.view.is_empty());
        }
        // The kept view is the latest; delivering it takes the popup away
        let view = std::mem::take(&mut self.popup.view);
        self.popup = Popup::default();
        if !view.is_empty() {
            let frame = view.as_pixels();
            self.damage.clear();
            self.damage.push(frame.whole());
            deliver(frame.with_damage(&self.damage))?;
        }
        Ok(false)
    }
}

/// Panic of an application's frame callback. The callback takes no more
/// frames.
struct Panicked;

/// Runs the application's frame callback `name` through `call`.
fn guarded(name: &str, call: impl FnOnce()) -> Result<(), Panicked> {
    catch_unwind(AssertUnwindSafe(call)).map_err(|_| {
        error!("an offscreen browser's {name} panicked; it takes no more frames");
        Panicked
    })
}

/// Popup of a `<select>` or picker and the frames composed with it.
#[derive(Default)]
struct Popup {
    shown: bool,
    /// Top-left corner in view pixels.
    place: (i32, i32),
    /// Latest frame of the view while the popup shows.
    view: Owned,
    /// Latest frame of the popup.
    pixels: Owned,
    composed: Vec<u8>,
}

/// BGRA frame lent by CEF.
#[derive(Clone, Copy)]
struct Pixels<'a> {
    bytes: &'a [u8],
    width: u32,
    height: u32,
}

impl<'a> Pixels<'a> {
    /// Frame CEF lends as `buffer` of `width` by `height` pixels or `None` when
    /// the sizes disagree.
    fn new(buffer: &'a [u8], width: c_int, height: c_int) -> Option<Self> {
        let width = u32::try_from(width).ok()?;
        let height = u32::try_from(height).ok()?;
        let len = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        (buffer.len() == len).then_some(Self {
            bytes: buffer,
            width,
            height,
        })
    }

    /// Rectangle of the whole frame.
    fn whole(&self) -> PixelRect {
        PixelRect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        }
    }

    fn with_damage(self, damage: &'a [PixelRect]) -> PixelFrame<'a> {
        PixelFrame {
            bytes: self.bytes,
            width: self.width,
            height: self.height,
            damage,
        }
    }
}

/// BGRA frame kept by Kurogane.
#[derive(Default)]
struct Owned {
    bytes: Vec<u8>,
    width: u32,
    height: u32,
}

impl Owned {
    fn copy_from(&mut self, frame: Pixels<'_>) {
        self.bytes.clear();
        self.bytes.extend_from_slice(frame.bytes);
        self.width = frame.width;
        self.height = frame.height;
    }

    fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    fn as_pixels(&self) -> Pixels<'_> {
        Pixels {
            bytes: &self.bytes,
            width: self.width,
            height: self.height,
        }
    }
}

/// Copies `popup` with its top-left corner at `place` into `out` (a frame the
/// size of `view`); what falls outside is cut.
fn blit(out: &mut [u8], view: &Owned, popup: &Owned, place: (i32, i32)) {
    let (left, top) = (i64::from(place.0), i64::from(place.1));
    let (view_w, view_h) = (i64::from(view.width), i64::from(view.height));
    let popup_w = i64::from(popup.width);
    let first_x = left.max(0);
    let last_x = (left + popup_w).min(view_w);
    if first_x >= last_x {
        return;
    }
    let row_bytes = ((last_x - first_x) * 4) as usize;
    for row in 0..i64::from(popup.height) {
        let y = top + row;
        if !(0..view_h).contains(&y) {
            continue;
        }
        let from = ((row * popup_w + (first_x - left)) * 4) as usize;
        let to = ((y * view_w + first_x) * 4) as usize;
        out[to..to + row_bytes].copy_from_slice(&popup.bytes[from..from + row_bytes]);
    }
}

// Asks CEF for a fresh frame of the view or the popup outside the callback
// that needs it
wrap_task! {
    struct Repaint {
        browser: Browser,
        element: PaintElementType,
    }

    impl Task {
        fn execute(&self) {
            if let Some(host) = self.browser.host() {
                host.invalidate(self.element);
            }
        }
    }
}

/// Posts a repaint of `element` of `browser` to the UI thread.
fn repaint_later(browser: &Browser, element: PaintElementType) {
    let mut task = Repaint::new(browser.clone(), element);
    if !crate::pump::post_ui(&mut task) {
        debug!("CEF refused a repaint of an offscreen browser");
    }
}

wrap_render_handler! {
    pub(crate) struct OffscreenRenderHandler {
        key: PainterKey,
        shared: Arc<Shared>,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: &mut Browser, rect: &mut Rect) {
            let (width, height) = self.shared.view().dip_size();
            *rect = Rect { x: 0, y: 0, width, height };
        }

        // The page's window on the screen that its screenX and screenY read
        fn root_screen_rect(&self, _browser: &mut Browser, rect: &mut Rect) -> c_int {
            let (x, y, width, height) = self.shared.view().screen_rect();
            *rect = Rect { x, y, width, height };
            1
        }

        fn screen_point(
            &self,
            _browser: &mut Browser,
            view_x: c_int,
            view_y: c_int,
            screen_x: &mut c_int,
            screen_y: &mut c_int,
        ) -> c_int {
            (*screen_x, *screen_y) = self.shared.view().screen_point(view_x, view_y);
            1
        }

        // The screen is the view; that keeps popups inside the frame
        fn screen_info(&self, _browser: &mut Browser, screen_info: &mut ScreenInfo) -> c_int {
            let view = self.shared.view();
            let (width, height) = view.dip_size();
            let rect = Rect { x: 0, y: 0, width, height };
            screen_info.device_scale_factor = view.scale() as f32;
            screen_info.depth = 24;
            screen_info.depth_per_component = 8;
            screen_info.is_monochrome = 0;
            screen_info.rect = rect;
            screen_info.available_rect = rect;
            1
        }

        fn on_popup_show(&self, browser: &mut Browser, show: c_int) {
            if let Some(painted) = with_painter(self.key, |painter| painter.popup_shown(show != 0)) {
                painted.settle(browser, &self.shared);
            }
        }

        // The rectangle is in view DIPs and may reach past the view
        fn on_popup_size(&self, browser: &mut Browser, rect: &Rect) {
            let view = self.shared.view();
            let (width, height) = view.dip_size();
            let drawn = popup_inside(rect, (width, height));
            let place = pixels_of(&drawn, view.scale());
            let painted = with_painter(self.key, |painter| {
                painter.moved = MovedPopup::new(rect, &drawn);
                painter.popup_placed(place)
            });
            if let Some(painted) = painted {
                painted.settle(browser, &self.shared);
            }
        }

        fn start_dragging(
            &self,
            browser: &mut Browser,
            drag_data: &mut DragData,
            allowed_ops: DragOperationsMask,
            _x: c_int,
            _y: c_int,
        ) -> c_int {
            let (held, event) = self
                .shared
                .pointer(|pointer, scale| (pointer.holds_button(), pointer.event(scale)));
            let event = super::mouse_event(event);
            super::drag::start(
                self.key,
                browser,
                drag_data,
                allowed_ops,
                event,
                held,
                self.shared.view().dip_size(),
            )
            .into()
        }

        fn update_drag_cursor(&self, _browser: &mut Browser, operation: DragOperationsMask) {
            super::drag::accept(self.key, operation);
        }

        // The characters' bounds are in view DIPs
        fn on_ime_composition_range_changed(
            &self,
            _browser: &mut Browser,
            _selected_range: &Range,
            character_bounds: &[Rect],
        ) {
            let Some(area) = character_bounds.iter().copied().reduce(union) else {
                self.shared.set_ime_ended(true);
                if let Some(area) = self.shared.ime_field() {
                    self.shared.events.push(OffscreenEvent::ImeArea(area));
                }
                return;
            };
            if self.shared.ime_ended() {
                return;
            }
            let area = pixels_of(&area, self.shared.view().scale());
            self.shared.events.push(OffscreenEvent::ImeArea(area));
        }

        fn on_paint(
            &self,
            browser: &mut Browser,
            type_: PaintElementType,
            dirty_rects: &[Rect],
            buffer: &[u8],
            width: c_int,
            height: c_int,
        ) {
            let Some(frame) = Pixels::new(buffer, width, height) else {
                debug!("an offscreen frame of {width}x{height} came with {} bytes", buffer.len());
                return;
            };
            if let Some(painted) = with_painter(self.key, |painter| painter.paint(type_, dirty_rects, frame)) {
                painted.settle(browser, &self.shared);
            }
        }

        fn on_accelerated_paint(
            &self,
            browser: &mut Browser,
            type_: PaintElementType,
            dirty_rects: &[Rect],
            info: &AcceleratedPaintInfo,
        ) {
            if let Some(painted) = with_painter(self.key, |painter| painter.paint_texture(type_, dirty_rects, info)) {
                painted.settle(browser, &self.shared);
            }
        }
    }
}

/// Frames to ask CEF for again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Repaints {
    /// Whether to ask for a frame of the view.
    view: bool,
    /// Whether to ask for a frame of the popup.
    popup: bool,
}

impl Repaints {
    /// Posts the repaints of `browser` that bring the frames.
    fn post(self, browser: &Browser) {
        if self.view {
            repaint_later(browser, PaintElementType::VIEW);
        }
        if self.popup {
            repaint_later(browser, PaintElementType::POPUP);
        }
    }
}

/// What a frame or a popup's change leaves to the render handler.
#[derive(Debug, Default)]
#[must_use]
struct Painted {
    /// Frames to ask CEF for again.
    repaints: Repaints,
    /// Whether the ring wrote a frame the host may lease.
    #[cfg(feature = "gpu-frames")]
    ring_written: bool,
    /// Why the ring stopped for the host.
    #[cfg(feature = "gpu-frames")]
    ring_failed: Option<GpuFramesError>,
}

impl Painted {
    /// Takes how a write to the ring went and whether it published a slot.
    /// Returns whether the ring goes on.
    #[cfg(feature = "gpu-frames")]
    fn ring(&mut self, written: Result<(), GpuFramesError>, published: bool) -> bool {
        match written {
            Ok(()) => {
                self.ring_written = published;
                true
            }
            Err(problem) => {
                self.ring_failed = Some(problem);
                false
            }
        }
    }

    /// Posts the repaints of `browser` and tells the host of `shared` how the
    /// ring went.
    fn settle(self, browser: &Browser, shared: &Shared) {
        self.repaints.post(browser);
        #[cfg(feature = "gpu-frames")]
        if let Some(problem) = self.ring_failed {
            error!(
                "an offscreen browser's frame ring stopped: {}",
                chain(&problem)
            );
            shared.events.push(OffscreenEvent::GpuFramesFailed(problem));
        } else if self.ring_written {
            shared.events.wake();
        }
        #[cfg(not(feature = "gpu-frames"))]
        let _ = shared;
    }
}

/// Returns the popup `rect` placed inside a view of `view` DIPs as CEF's
/// sample client places popups. A popup larger than the view starts at zero
/// and may still reach past the view for the host to crop.
fn popup_inside(rect: &Rect, view: (i32, i32)) -> Rect {
    let inside =
        |origin: c_int, size: c_int, limit: c_int| origin.min(limit.saturating_sub(size)).max(0);
    Rect {
        x: inside(rect.x, rect.width, view.0),
        y: inside(rect.y, rect.height, view.1),
        ..*rect
    }
}

/// Returns the pixels of `rect` of view DIPs at `scale` with its origin
/// floored and its size ceiled, as CEF sizes a popup frame.
fn pixels_of(rect: &Rect, scale: f64) -> PixelRect {
    let scaled = |dips: c_int, round: fn(f64) -> f64| round(f64::from(dips) * scale) as c_int;
    PixelRect::from_cef(&Rect {
        x: scaled(rect.x, f64::floor),
        y: scaled(rect.y, f64::floor),
        width: scaled(rect.width, f64::ceil),
        height: scaled(rect.height, f64::ceil),
    })
}

/// Returns the smallest rectangle holding `a` and `b`. Its edges saturate at
/// the ends of the numbers the renderer can give.
fn union(a: Rect, b: Rect) -> Rect {
    let (left, top) = (a.x.min(b.x), a.y.min(b.y));
    let right = a.x.saturating_add(a.width).max(b.x.saturating_add(b.width));
    let bottom =
        a.y.saturating_add(a.height)
            .max(b.y.saturating_add(b.height));
    Rect {
        x: left,
        y: top,
        width: right.saturating_sub(left),
        height: bottom.saturating_sub(top),
    }
}

/// Render handler of the offscreen browser whose painter is `key`.
pub(crate) fn render_handler(key: PainterKey, shared: Arc<Shared>) -> RenderHandler {
    OffscreenRenderHandler::new(key, shared)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, value: u8) -> Owned {
        Owned {
            bytes: vec![value; (width * height * 4) as usize],
            width,
            height,
        }
    }

    #[test]
    fn a_union_of_the_renderers_extremes_saturates() {
        let far = Rect {
            x: i32::MAX - 1,
            y: 0,
            width: 10,
            height: 10,
        };
        let near = Rect {
            x: i32::MIN,
            y: 0,
            width: 1,
            height: 1,
        };
        let both = union(far, near);
        assert_eq!((both.x, both.width, both.height), (i32::MIN, i32::MAX, 10));
    }

    #[test]
    fn a_popup_rect_floors_its_origin_and_ceils_its_size() {
        // A popup at (20, 231) of 160x108 DIPs at 1.5; CEF sizes its frame as
        // 240x162 pixels
        let rect = Rect {
            x: 20,
            y: 231,
            width: 160,
            height: 108,
        };
        assert_eq!(
            pixels_of(&rect, 1.5),
            PixelRect {
                x: 30,
                y: 346,
                width: 240,
                height: 162,
            }
        );
    }

    #[test]
    fn a_popup_outside_the_view_moves_back_inside() {
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        assert_eq!(
            pixels_of(&popup_inside(&rect(-10, -20, 160, 108), (600, 400)), 1.0),
            PixelRect {
                x: 0,
                y: 0,
                width: 160,
                height: 108,
            }
        );
        assert_eq!(
            pixels_of(&popup_inside(&rect(500, 350, 160, 108), (600, 400)), 1.0),
            PixelRect {
                x: 440,
                y: 292,
                width: 160,
                height: 108,
            }
        );
        // A popup larger than the view starts at zero and reaches past it
        assert_eq!(
            pixels_of(&popup_inside(&rect(100, 100, 700, 500), (600, 400)), 1.0),
            PixelRect {
                x: 0,
                y: 0,
                width: 700,
                height: 500,
            }
        );
        // The origin and size scale after the popup moves
        assert_eq!(
            pixels_of(&popup_inside(&rect(500, 350, 160, 108), (600, 400)), 1.5),
            PixelRect {
                x: 660,
                y: 438,
                width: 240,
                height: 162,
            }
        );
    }

    #[test]
    fn the_pointer_over_a_moved_popup_goes_to_its_own_place() {
        let own = Rect {
            x: 500,
            y: -20,
            width: 160,
            height: 108,
        };
        let drawn = popup_inside(&own, (600, 400));
        let moved = MovedPopup::new(&own, &drawn).expect("a moved popup");
        let carried = |x, y| {
            let event = moved.carry(MouseEvent { x, y, modifiers: 7 });
            assert_eq!(event.modifiers, 7);
            (event.x, event.y)
        };
        // Drawn at 440,0
        assert_eq!(carried(440, 0), (500, -20));
        assert_eq!(carried(599, 107), (659, 87));
        assert_eq!(carried(439, 0), (439, 0));
        assert_eq!(carried(440, 108), (440, 108));
        assert!(MovedPopup::new(&drawn, &drawn).is_none());
    }

    #[test]
    fn a_popup_is_drawn_at_its_place_and_cut_at_the_edge() {
        let view = frame(4, 3, 0);
        let popup = frame(2, 2, 9);
        let mut out = view.bytes.clone();
        blit(&mut out, &view, &popup, (3, 2));
        let painted: Vec<usize> = out
            .chunks(4)
            .enumerate()
            .filter(|(_, px)| px[0] == 9)
            .map(|(i, _)| i)
            .collect();
        // Only the pixel at (3, 2) lies inside the view
        assert_eq!(painted, [3 + 2 * 4]);
    }

    #[test]
    fn a_moved_popup_asks_for_a_frame_only_where_layers_take_it() {
        let mut layered = Painter::new(Delivery::SharedTexture {
            texture: Box::new(|_| {}),
            software: Some(PixelSink::Whole(Box::new(|_| {}))),
        });
        let _ = layered.popup_shown(true);
        assert!(layered.popup_placed(PixelRect::default()).repaints.popup);

        let mut composed = Painter::new(Delivery::Pixels(PixelSink::Whole(Box::new(|_| {}))));
        let _ = composed.popup_shown(true);
        assert!(!composed.popup_placed(PixelRect::default()).repaints.popup);
    }

    #[cfg(feature = "gpu-frames")]
    #[test]
    fn only_a_published_frame_wakes_the_host() {
        let mut dropped = Painted::default();
        assert!(dropped.ring(Ok(()), false));
        assert!(!dropped.ring_written);

        let mut published = Painted::default();
        assert!(published.ring(Ok(()), true));
        assert!(published.ring_written);

        let mut failed = Painted::default();
        assert!(!failed.ring(Err(GpuFramesError::failed("stopped")), true));
        assert!(failed.ring_failed.is_some());
        assert!(!failed.ring_written);
    }
}
