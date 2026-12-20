//! Page's cursors as winit's.

use std::borrow::Cow;
use std::ops::Range;

use kurogane::{CursorImage, MouseCursor};
use winit::window::{CursorIcon, CustomCursor, CustomCursorSource};

/// Returns the page's `cursor` as winit's icon or None for a hidden or custom
/// one.
pub fn cursor_icon(cursor: &MouseCursor) -> Option<CursorIcon> {
    Some(match cursor {
        MouseCursor::Default => CursorIcon::Default,
        MouseCursor::Crosshair => CursorIcon::Crosshair,
        MouseCursor::Pointer => CursorIcon::Pointer,
        MouseCursor::Text => CursorIcon::Text,
        MouseCursor::Wait => CursorIcon::Wait,
        MouseCursor::Help => CursorIcon::Help,
        MouseCursor::EResize => CursorIcon::EResize,
        MouseCursor::NResize => CursorIcon::NResize,
        MouseCursor::NeResize => CursorIcon::NeResize,
        MouseCursor::NwResize => CursorIcon::NwResize,
        MouseCursor::SResize => CursorIcon::SResize,
        MouseCursor::SeResize => CursorIcon::SeResize,
        MouseCursor::SwResize => CursorIcon::SwResize,
        MouseCursor::WResize => CursorIcon::WResize,
        MouseCursor::NsResize => CursorIcon::NsResize,
        MouseCursor::EwResize => CursorIcon::EwResize,
        MouseCursor::NeswResize => CursorIcon::NeswResize,
        MouseCursor::NwseResize => CursorIcon::NwseResize,
        MouseCursor::ColResize => CursorIcon::ColResize,
        MouseCursor::RowResize => CursorIcon::RowResize,
        MouseCursor::AllScroll => CursorIcon::AllScroll,
        MouseCursor::Move => CursorIcon::Move,
        MouseCursor::VerticalText => CursorIcon::VerticalText,
        MouseCursor::Cell => CursorIcon::Cell,
        MouseCursor::ContextMenu => CursorIcon::ContextMenu,
        MouseCursor::Alias => CursorIcon::Alias,
        MouseCursor::Progress => CursorIcon::Progress,
        MouseCursor::NoDrop => CursorIcon::NoDrop,
        MouseCursor::Copy => CursorIcon::Copy,
        MouseCursor::NotAllowed => CursorIcon::NotAllowed,
        MouseCursor::ZoomIn => CursorIcon::ZoomIn,
        MouseCursor::ZoomOut => CursorIcon::ZoomOut,
        MouseCursor::Grab => CursorIcon::Grab,
        MouseCursor::Grabbing => CursorIcon::Grabbing,
        MouseCursor::Hidden | MouseCursor::Custom(_) => return None,
        // A cursor Kurogane adds shows the default until it has a match
        _ => CursorIcon::Default,
    })
}

/// Returns the page's `image` as winit's cursor for a window of scale factor
/// `scale` or None for one winit refuses. winit takes straight alpha; the
/// page's is premultiplied. The image goes to its size on the screen as Chrome
/// draws it (in points for winit's macOS cursor and in pixels elsewhere).
pub fn custom_cursor(image: &CursorImage, scale: f64) -> Option<CustomCursorSource> {
    let full = Shape {
        bgra: Cow::Borrowed(image.bgra()),
        width: image.width(),
        height: image.height(),
        hotspot: image.hotspot(),
    };
    let factor = if cfg!(target_os = "macos") {
        1.0 / image.scale()
    } else {
        scale as f32 / image.scale()
    };
    let shape = if (factor - 1.0).abs() > 0.01 {
        full.resized(factor)
    } else {
        full
    };
    let rgba: Vec<u8> = shape
        .bgra
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[blue, green, red, alpha]| {
            [red, green, blue]
                .map(|channel| straight(channel, alpha))
                .into_iter()
                .chain([alpha])
        })
        .collect();
    let side = |pixels: u32| u16::try_from(pixels).ok();
    CustomCursor::from_rgba(
        rgba,
        side(shape.width)?,
        side(shape.height)?,
        side(shape.hotspot.0)?,
        side(shape.hotspot.1)?,
    )
    .ok()
}

/// Longest side of a cursor drawn in pixels (past any an OS shows).
const MAX_SIDE: u32 = 1024;

/// Page's cursor image sized for winit (premultiplied BGRA rows top to bottom).
struct Shape<'a> {
    bgra: Cow<'a, [u8]>,
    width: u32,
    height: u32,
    hotspot: (u32, u32),
}

impl Shape<'_> {
    /// Returns the image at `factor` times its size with no side past
    /// `MAX_SIDE`. Each pixel is the average of those it covers. An image short
    /// of its pixels stays as it is.
    fn resized(self, factor: f32) -> Self {
        let side = |pixels: u32| ((pixels as f32 * factor).round() as u32).clamp(1, MAX_SIDE);
        let (width, height) = (side(self.width), side(self.height));
        if self.bgra.len() < self.width as usize * self.height as usize * 4 {
            return self;
        }
        let mut bgra = Vec::with_capacity(width as usize * height as usize * 4);
        for row in 0..height {
            let rows = span(row, height, self.height);
            for column in 0..width {
                let columns = span(column, width, self.width);
                let mut sum = [0u32; 4];
                for source_row in rows.clone() {
                    for source_column in columns.clone() {
                        let at = (source_row * self.width + source_column) as usize * 4;
                        for (total, value) in sum.iter_mut().zip(&self.bgra[at..at + 4]) {
                            *total += u32::from(*value);
                        }
                    }
                }
                let count = rows.len() as u32 * columns.len() as u32;
                bgra.extend(sum.map(|total| ((total + count / 2) / count) as u8));
            }
        }
        let point = |pixels: u32, side: u32| ((pixels as f32 * factor) as u32).min(side - 1);
        Self {
            bgra: Cow::Owned(bgra),
            width,
            height,
            hotspot: (point(self.hotspot.0, width), point(self.hotspot.1, height)),
        }
    }
}

/// Returns the source rows or columns behind `index` of `target` taken from
/// `source`.
fn span(index: u32, target: u32, source: u32) -> Range<u32> {
    let start = index * source / target;
    let end = ((index + 1) * source / target).max(start + 1);
    start..end.min(source)
}

/// Returns premultiplied `channel` of `alpha` with the alpha divided out.
fn straight(channel: u8, alpha: u8) -> u8 {
    if alpha == 0 {
        return 0;
    }
    let value = (u32::from(channel) * 255 + u32::from(alpha) / 2) / u32::from(alpha);
    u8::try_from(value).unwrap_or(u8::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_cursors_have_icons() {
        assert_eq!(cursor_icon(&MouseCursor::Text), Some(CursorIcon::Text));
        assert_eq!(
            cursor_icon(&MouseCursor::NwseResize),
            Some(CursorIcon::NwseResize)
        );
        assert_eq!(cursor_icon(&MouseCursor::Hidden), None);
    }

    #[test]
    fn a_halved_image_averages_what_it_covers() {
        let bgra = [
            255, 0, 0, 255, 0, 0, 0, 255, //
            0, 0, 0, 255, 0, 0, 0, 255,
        ];
        let shape = Shape {
            bgra: Cow::Borrowed(&bgra),
            width: 2,
            height: 2,
            hotspot: (1, 1),
        }
        .resized(0.5);
        assert_eq!((shape.width, shape.height, shape.hotspot), (1, 1, (0, 0)));
        assert_eq!(&*shape.bgra, &[64, 0, 0, 255]);
    }

    #[test]
    fn a_doubled_image_repeats_each_pixel() {
        let bgra = [10, 20, 30, 255];
        let shape = Shape {
            bgra: Cow::Borrowed(&bgra),
            width: 1,
            height: 1,
            hotspot: (0, 0),
        }
        .resized(2.0);
        assert_eq!((shape.width, shape.height, shape.hotspot), (2, 2, (0, 0)));
        assert_eq!(&*shape.bgra, &[10, 20, 30, 255].repeat(4)[..]);
    }

    #[test]
    fn a_resize_stops_at_the_longest_side() {
        let bgra = [10, 20, 30, 255];
        let shape = Shape {
            bgra: Cow::Borrowed(&bgra),
            width: 1,
            height: 1,
            hotspot: (0, 0),
        }
        .resized(1e9);
        assert_eq!((shape.width, shape.height), (MAX_SIDE, MAX_SIDE));
    }

    #[test]
    fn premultiplied_channels_turn_straight() {
        assert_eq!(straight(0, 0), 0);
        assert_eq!(straight(255, 255), 255);
        assert_eq!(straight(64, 128), 128);
        assert_eq!(straight(200, 100), 255);
    }
}
