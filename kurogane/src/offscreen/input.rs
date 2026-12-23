//! Pointer and wheel input to an offscreen browser.
//!
//! The host gives positions in surface pixels; CEF takes whole DIPs. The
//! last position, the held buttons, the modifiers and the click count are
//! state Kurogane keeps between calls.

use std::time::{Duration, Instant};

use tanso::MouseButtonType;

use crate::keys::{Modifiers, flag};

/// Mouse button. CEF sends no other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PointerButton {
    Left,
    Middle,
    Right,
}

impl PointerButton {
    /// Returns the button as CEF's flag of a held button.
    fn held(self) -> u32 {
        match self {
            Self::Left => flag::LEFT_MOUSE_BUTTON,
            Self::Middle => flag::MIDDLE_MOUSE_BUTTON,
            Self::Right => flag::RIGHT_MOUSE_BUTTON,
        }
    }

    /// Returns the button as CEF's button type.
    pub(crate) fn cef(self) -> MouseButtonType {
        match self {
            Self::Left => MouseButtonType::LEFT,
            Self::Middle => MouseButtonType::MIDDLE,
            Self::Right => MouseButtonType::RIGHT,
        }
    }
}

/// How far a wheel turned. Positive `y` reveals the content above; positive
/// `x` reveals the content to the left.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum WheelDelta {
    /// Notches of a mouse wheel. Each scrolls as far as the OS scrolls a
    /// windowed browser.
    Lines { x: f64, y: f64 },
    /// Surface pixels of a touchpad or a smooth wheel scrolled exactly.
    Pixels { x: f64, y: f64 },
}

impl WheelDelta {
    /// Returns whether both of its parts are finite numbers.
    pub fn is_finite(self) -> bool {
        let (Self::Lines { x, y } | Self::Pixels { x, y }) = self;
        x.is_finite() && y.is_finite()
    }
}

/// Pixels one turn of the wheel scrolls at most each way. CEF takes a turn as
/// an i32 of its units at up to 3.6 a pixel on Windows; past this one would not
/// fit.
const MAX_TURN: f64 = (i32::MAX / 4) as f64;

/// Pointer event as CEF takes it in whole DIPs of the view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PointerEvent {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) modifiers: u32,
}

/// Bounds within which a press counts as one click more.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DoubleClick {
    /// Longest time from the last press.
    time: Duration,
    /// Width of the box around the last press in surface pixels.
    width: f64,
    /// Height of the box around the last press in surface pixels.
    height: f64,
}

impl DoubleClick {
    /// Chromium's bounds where the OS has none (`ui/events/event.cc`).
    const CHROMIUM: Self = Self {
        time: Duration::from_millis(500),
        width: 4.0,
        height: 4.0,
    };

    /// Returns the OS's bounds or Chromium's where the OS has none.
    pub(crate) fn of_os() -> Self {
        #[cfg(target_os = "windows")]
        {
            use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetSystemMetrics, SM_CXDOUBLECLK, SM_CYDOUBLECLK,
            };
            // SAFETY: neither call takes arguments that point anywhere
            let (time, width, height) = unsafe {
                (
                    GetDoubleClickTime(),
                    GetSystemMetrics(SM_CXDOUBLECLK),
                    GetSystemMetrics(SM_CYDOUBLECLK),
                )
            };
            // Each call answers 0 when it fails
            let or_chromium =
                |value: f64, chromium: f64| if value > 0.0 { value } else { chromium };
            Self {
                time: if time > 0 {
                    Duration::from_millis(u64::from(time))
                } else {
                    Self::CHROMIUM.time
                },
                width: or_chromium(f64::from(width), Self::CHROMIUM.width),
                height: or_chromium(f64::from(height), Self::CHROMIUM.height),
            }
        }
        #[cfg(target_os = "macos")]
        {
            let interval = objc2_app_kit::NSEvent::doubleClickInterval();
            Self {
                time: Duration::try_from_secs_f64(interval).unwrap_or(Self::CHROMIUM.time),
                ..Self::CHROMIUM
            }
        }
        #[cfg(target_os = "linux")]
        {
            Self::CHROMIUM
        }
    }
}

/// Last press for counting clicks.
#[derive(Clone, Copy, Debug)]
struct Press {
    at: Instant,
    position: (f64, f64),
    button: PointerButton,
    count: i32,
}

/// Pointer state of an offscreen browser.
#[derive(Debug)]
pub(crate) struct Pointer {
    /// Last position in surface pixels.
    position: (f64, f64),
    /// Held buttons as CEF's flags.
    buttons: u32,
    /// Modifiers as CEF's flags.
    modifiers: u32,
    double_click: DoubleClick,
    last_press: Option<Press>,
    /// Wheel DIPs not scrolled yet (each under one).
    wheel_rest: (f64, f64),
}

impl Pointer {
    /// Pointer at the view's origin with nothing held.
    pub(crate) fn new(double_click: DoubleClick) -> Self {
        Self {
            position: (0.0, 0.0),
            buttons: 0,
            modifiers: 0,
            double_click,
            last_press: None,
            wheel_rest: (0.0, 0.0),
        }
    }

    /// Modifiers as CEF's flags.
    pub(crate) fn modifiers(&self) -> u32 {
        self.modifiers
    }

    /// Sets the modifiers every later event carries.
    pub(crate) fn set_modifiers(&mut self, modifiers: Modifiers) {
        self.modifiers = modifiers.state();
    }

    /// Returns the event at the last position for a view at `scale`.
    pub(crate) fn event(&self, scale: f64) -> PointerEvent {
        let dip = |pixels: f64| (pixels / scale).floor() as i32;
        PointerEvent {
            x: dip(self.position.0),
            y: dip(self.position.1),
            modifiers: self.modifiers | self.buttons,
        }
    }

    /// Moves to `(x, y)` and returns the event there.
    pub(crate) fn moved(&mut self, x: f64, y: f64, scale: f64) -> PointerEvent {
        self.position = (x, y);
        self.event(scale)
    }

    /// Presses `button` at `(x, y)` at `at` and returns the event with its
    /// click count. The count goes up to three as Chromium counts.
    pub(crate) fn pressed(
        &mut self,
        x: f64,
        y: f64,
        button: PointerButton,
        scale: f64,
        at: Instant,
    ) -> (PointerEvent, i32) {
        self.position = (x, y);
        self.buttons |= button.held();
        let bounds = self.double_click;
        let repeated = self.last_press.is_some_and(|last| {
            last.button == button
                && at.saturating_duration_since(last.at) <= bounds.time
                && (x - last.position.0).abs() <= bounds.width / 2.0
                && (y - last.position.1).abs() <= bounds.height / 2.0
        });
        let count = match self.last_press {
            Some(last) if repeated => (last.count + 1).min(3),
            _ => 1,
        };
        self.last_press = Some(Press {
            at,
            position: (x, y),
            button,
            count,
        });
        (self.event(scale), count)
    }

    /// Releases `button` at `(x, y)` and returns the event with its press's
    /// click count.
    pub(crate) fn released(
        &mut self,
        x: f64,
        y: f64,
        button: PointerButton,
        scale: f64,
    ) -> (PointerEvent, i32) {
        self.position = (x, y);
        self.buttons &= !button.held();
        let count = self
            .last_press
            .filter(|last| last.button == button)
            .map_or(1, |last| last.count);
        (self.event(scale), count)
    }

    /// Returns whether a button is held. A drag the page starts needs one.
    pub(crate) fn holds_button(&self) -> bool {
        self.buttons != 0
    }

    /// Lets go of every held button without a click.
    pub(crate) fn cancel(&mut self) {
        self.buttons = 0;
        self.last_press = None;
    }

    /// Turns the wheel by `delta` at the last position. Returns the event and
    /// CEF's whole units or `None` while they come to nothing.
    pub(crate) fn wheel(
        &mut self,
        delta: WheelDelta,
        scale: f64,
    ) -> Option<(PointerEvent, (i32, i32))> {
        let dips = match delta {
            WheelDelta::Lines { x, y } => (
                if x == 0.0 {
                    0.0
                } else {
                    x * notch_pixels(true)
                },
                if y == 0.0 {
                    0.0
                } else {
                    y * notch_pixels(false)
                },
            ),
            WheelDelta::Pixels { x, y } => (x / scale, y / scale),
        };
        let total = (self.wheel_rest.0 + dips.0, self.wheel_rest.1 + dips.1);
        let turn = (
            total.0.clamp(-MAX_TURN, MAX_TURN),
            total.1.clamp(-MAX_TURN, MAX_TURN),
        );
        // Rounded as a window's page rounds a notch of a fraction of pixels
        let ((across, scrolled_x), (down, scrolled_y)) = (
            pixel_units(turn.0.round(), true),
            pixel_units(turn.1.round(), false),
        );
        // What CEF scrolls short or past stays for the next turn; a turn cut to
        // what CEF takes carries nothing on
        let rest = |turn: f64, total: f64, scrolled: i32| {
            if turn == total {
                let rest = turn - f64::from(scrolled);
                // A large turn can overshoot in f32; drop it rather than
                // carry it into the next normal wheel event.
                if rest.abs() < 1.0 { rest } else { 0.0 }
            } else {
                0.0
            }
        };
        self.wheel_rest = (
            rest(turn.0, total.0, scrolled_x),
            rest(turn.1, total.1, scrolled_y),
        );
        let units = (across, down);
        (units != (0, 0)).then(|| {
            let mut event = self.event(scale);
            // Chromium animates a wheel scroll of pixels without it; the steps
            // of a touchpad's pixels are smooth already
            if let WheelDelta::Pixels { .. } = delta {
                event.modifiers |= flag::PRECISION_SCROLLING_DELTA;
            }
            (event, units)
        })
    }
}

/// Returns the pixels a notch of a mouse wheel scrolls a windowed browser
/// `across` or down. Windows scrolls 100/3 pixels a line or character of its
/// settings.
#[cfg(target_os = "windows")]
fn notch_pixels(across: bool) -> f64 {
    f64::from(scroll_count(across)) * 100.0 / 3.0
}

/// Returns the pixels a notch of a mouse wheel scrolls a windowed browser
/// (Chromium's 120 on Linux).
#[cfg(target_os = "linux")]
fn notch_pixels(_across: bool) -> f64 {
    120.0
}

/// Returns the pixels a notch of a mouse wheel scrolls a windowed browser
/// (Chromium's 40 a tick on macOS).
#[cfg(target_os = "macos")]
fn notch_pixels(_across: bool) -> f64 {
    40.0
}

/// Returns Windows' characters a notch `across` or lines a notch down.
#[cfg(target_os = "windows")]
fn scroll_count(across: bool) -> f32 {
    use std::ffi::c_void;

    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETWHEELSCROLLCHARS, SPI_GETWHEELSCROLLLINES, SystemParametersInfoW,
    };
    let action = if across {
        SPI_GETWHEELSCROLLCHARS
    } else {
        SPI_GETWHEELSCROLLLINES
    };
    let mut count: u32 = 3;
    // SAFETY: both actions write one u32 through the pointer
    let read = unsafe { SystemParametersInfoW(action, 0, (&raw mut count).cast::<c_void>(), 0) };
    // No scrolling and a page a notch scale nothing CEF can invert
    if read == 0 || count == 0 || count == u32::MAX {
        count = 3;
    }
    count as f32
}

/// Returns CEF's whole wheel units of `pixels` whole pixels `across` or down
/// with the pixels CEF scrolls for them.
#[cfg(target_os = "windows")]
fn pixel_units(pixels: f64, across: bool) -> (i32, i32) {
    if pixels == 0.0 {
        return (0, 0);
    }
    let count = scroll_count(across);
    let units = units_for_pixels(pixels, count);
    (units, cef_pixels(units, count))
}

/// Returns CEF's whole wheel units of `pixels` whole pixels with the pixels
/// CEF scrolls for them. macOS and Linux take the units as pixels.
#[cfg(not(target_os = "windows"))]
fn pixel_units(pixels: f64, _across: bool) -> (i32, i32) {
    (pixels as i32, pixels as i32)
}

/// Returns CEF's pixels of a wheel event of `units` at `count` lines or
/// characters a notch. Windows scales in f32 at 100/3 pixels each and
/// truncates (`browser_platform_delegate_native_win.cc`).
#[cfg(target_os = "windows")]
fn cef_pixels(units: i32, count: f32) -> i32 {
    (units as f32 / 120.0 * (count * (100.0_f32 / 3.0))) as i32
}

/// Returns the fewest whole units CEF makes at least `pixels` whole pixels of
/// at `count` lines or characters a notch. Up to three a notch each pixel has
/// its units; past that a unit is more than a pixel.
#[cfg(target_os = "windows")]
fn units_for_pixels(pixels: f64, count: f32) -> i32 {
    let target = pixels.abs() as i32;
    let mut units = (f64::from(target) * 120.0 / (f64::from(count) * 100.0 / 3.0)).floor() as i32;
    while cef_pixels(units, count) < target {
        units += 1;
    }
    if pixels < 0.0 { -units } else { units }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOUNDS: DoubleClick = DoubleClick::CHROMIUM;

    #[test]
    fn positions_floor_to_whole_dips() {
        let mut pointer = Pointer::new(BOUNDS);
        assert_eq!(
            pointer.moved(101.0, 51.0, 2.0),
            PointerEvent {
                x: 50,
                y: 25,
                modifiers: 0
            }
        );
        assert_eq!(pointer.moved(149.9, 0.0, 1.5).x, 99);
        assert_eq!(pointer.moved(-1.0, 0.0, 1.0).x, -1);
    }

    #[test]
    fn positions_floor_to_whole_dips_with_extremes_kept_in_range() {
        let mut pointer = Pointer::new(BOUNDS);
        assert_eq!(
            pointer.moved(f64::NAN, f64::INFINITY, 2.0),
            PointerEvent {
                x: 0,
                y: i32::MAX,
                modifiers: 0
            }
        );
        assert_eq!(
            pointer.moved(f64::NEG_INFINITY, f64::MAX, 1.0),
            PointerEvent {
                x: i32::MIN,
                y: i32::MAX,
                modifiers: 0
            }
        );
    }

    #[test]
    fn events_carry_the_modifiers_and_the_held_buttons() {
        let mut pointer = Pointer::new(BOUNDS);
        pointer.set_modifiers(Modifiers::SHIFT | Modifiers::CONTROL);
        let (down, _) = pointer.pressed(0.0, 0.0, PointerButton::Left, 1.0, Instant::now());
        assert_eq!(
            down.modifiers,
            flag::SHIFT_DOWN | flag::CONTROL_DOWN | flag::LEFT_MOUSE_BUTTON
        );
        assert_eq!(
            pointer.moved(10.0, 0.0, 1.0).modifiers & flag::LEFT_MOUSE_BUTTON,
            flag::LEFT_MOUSE_BUTTON
        );
        let (up, _) = pointer.released(10.0, 0.0, PointerButton::Left, 1.0);
        assert_eq!(up.modifiers, flag::SHIFT_DOWN | flag::CONTROL_DOWN);
    }

    #[test]
    fn quick_presses_in_place_count_up_to_three() {
        let mut pointer = Pointer::new(BOUNDS);
        let start = Instant::now();
        let mut count = |x: f64, button, after: u64| {
            pointer
                .pressed(x, 0.0, button, 1.0, start + Duration::from_millis(after))
                .1
        };
        assert_eq!(count(0.0, PointerButton::Left, 0), 1);
        assert_eq!(count(1.0, PointerButton::Left, 100), 2);
        assert_eq!(count(1.0, PointerButton::Left, 200), 3);
        assert_eq!(count(1.0, PointerButton::Left, 300), 3);
        // Too far, too late and another button start over
        assert_eq!(count(10.0, PointerButton::Left, 400), 1);
        assert_eq!(count(10.0, PointerButton::Left, 1000), 1);
        assert_eq!(count(10.0, PointerButton::Right, 1100), 1);
    }

    #[test]
    fn the_double_click_box_counts_surface_pixels_at_any_scale() {
        let mut pointer = Pointer::new(BOUNDS);
        let start = Instant::now();
        assert_eq!(
            pointer
                .pressed(10.0, 10.0, PointerButton::Left, 2.0, start)
                .1,
            1
        );
        let inside = start + Duration::from_millis(100);
        assert_eq!(
            pointer
                .pressed(12.0, 12.0, PointerButton::Left, 2.0, inside)
                .1,
            2
        );
        let outside = start + Duration::from_millis(200);
        assert_eq!(
            pointer
                .pressed(15.0, 10.0, PointerButton::Left, 2.0, outside)
                .1,
            1
        );
    }

    #[test]
    fn a_release_has_its_press_s_count() {
        let mut pointer = Pointer::new(BOUNDS);
        let start = Instant::now();
        pointer.pressed(0.0, 0.0, PointerButton::Left, 1.0, start);
        pointer.pressed(
            0.0,
            0.0,
            PointerButton::Left,
            1.0,
            start + Duration::from_millis(50),
        );
        assert_eq!(pointer.released(0.0, 0.0, PointerButton::Left, 1.0).1, 2);
        assert_eq!(pointer.released(0.0, 0.0, PointerButton::Middle, 1.0).1, 1);
    }

    #[test]
    fn a_button_is_held_from_its_press_to_its_release() {
        let mut pointer = Pointer::new(BOUNDS);
        assert!(!pointer.holds_button());
        pointer.pressed(0.0, 0.0, PointerButton::Left, 1.0, Instant::now());
        assert!(pointer.holds_button());
        pointer.released(0.0, 0.0, PointerButton::Left, 1.0);
        assert!(!pointer.holds_button());
    }

    #[test]
    fn a_cancel_lets_go_and_starts_the_click_count_over() {
        let mut pointer = Pointer::new(BOUNDS);
        let start = Instant::now();
        pointer.set_modifiers(Modifiers::SHIFT);
        pointer.pressed(0.0, 0.0, PointerButton::Left, 1.0, start);
        pointer.cancel();
        assert_eq!(pointer.event(1.0).modifiers, flag::SHIFT_DOWN);
        let again = start + Duration::from_millis(50);
        let (_, count) = pointer.pressed(0.0, 0.0, PointerButton::Left, 1.0, again);
        assert_eq!(count, 1);
    }

    #[test]
    fn lines_scroll_the_way_they_turn() {
        let mut pointer = Pointer::new(BOUNDS);
        let mut units = |y: f64| {
            pointer
                .wheel(WheelDelta::Lines { x: 0.0, y }, 1.0)
                .map_or((0, 0), |(_, units)| units)
        };
        assert!(units(1.0).1 > 0);
        assert!(units(-2.0).1 < 0);
    }

    #[test]
    fn pixels_are_the_surface_s() {
        let mut pointer = Pointer::new(BOUNDS);
        let (_, units) = pointer
            .wheel(WheelDelta::Pixels { x: 0.0, y: -120.0 }, 2.0)
            .expect("a turn");
        assert_eq!(units, (0, pixel_units(-60.0, false).0));
    }

    #[test]
    fn pixels_scroll_precisely_and_lines_as_a_wheel() {
        let mut pointer = Pointer::new(BOUNDS);
        let mut modifiers = |delta| pointer.wheel(delta, 1.0).expect("a turn").0.modifiers;
        assert_eq!(
            modifiers(WheelDelta::Pixels { x: 0.0, y: -30.0 }),
            flag::PRECISION_SCROLLING_DELTA
        );
        assert_eq!(modifiers(WheelDelta::Lines { x: 0.0, y: -1.0 }), 0);
    }

    #[test]
    fn a_delta_is_finite_with_both_parts_numbers() {
        assert!(WheelDelta::Lines { x: 0.0, y: -3.0 }.is_finite());
        assert!(
            !WheelDelta::Pixels {
                x: f64::NAN,
                y: 0.0
            }
            .is_finite()
        );
        assert!(
            !WheelDelta::Lines {
                x: 0.0,
                y: f64::INFINITY
            }
            .is_finite()
        );
    }

    #[test]
    fn a_large_finite_turn_leaves_no_remainder_for_the_next_turn() {
        let mut pointer = Pointer::new(BOUNDS);
        let huge = pointer
            .wheel(
                WheelDelta::Pixels {
                    x: 0.0,
                    y: MAX_TURN - 10.0,
                },
                1.0,
            )
            .expect("a turn");
        assert!(huge.1.1 > 0);
        let next = pointer
            .wheel(WheelDelta::Pixels { x: 0.0, y: 3.0 }, 1.0)
            .expect("a normal turn");
        assert_eq!(next.1, (0, pixel_units(3.0, false).0));
    }

    #[test]
    fn a_turn_past_what_cef_takes_scrolls_once_and_carries_nothing() {
        let mut pointer = Pointer::new(BOUNDS);
        let mut turn = |delta| pointer.wheel(delta, 1.0).map(|(_, units)| units);
        let (_, huge) = turn(WheelDelta::Pixels { x: 0.0, y: 1e300 }).expect("a turn");
        assert!(huge > 0);
        assert_eq!(
            turn(WheelDelta::Pixels { x: 0.0, y: 3.0 }),
            Some((0, pixel_units(3.0, false).0))
        );
        let (_, notches) = turn(WheelDelta::Lines {
            x: 0.0,
            y: -f64::MAX,
        })
        .expect("a turn");
        assert!(notches < 0);
        assert_eq!(
            turn(WheelDelta::Pixels { x: 0.0, y: -3.0 }),
            Some((0, pixel_units(-3.0, false).0))
        );
    }

    #[test]
    fn half_pixels_send_every_second_time() {
        let mut pointer = Pointer::new(BOUNDS);
        let sent = (0..10)
            .filter(|_| {
                pointer
                    .wheel(WheelDelta::Pixels { x: 0.0, y: -0.5 }, 1.0)
                    .is_some()
            })
            .count();
        assert_eq!(sent, 5);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_units_land_on_whole_pixels() {
        for count in [1.0, 2.0, 3.0, 5.0] {
            for pixels in [1.0_f64, 5.0, 30.0, 119.0, 120.0, -7.0] {
                let units = units_for_pixels(pixels, count);
                let scrolled = cef_pixels(units, count).abs();
                let fewer = cef_pixels(units - units.signum(), count).abs();
                let target = pixels.abs() as i32;
                assert!(scrolled >= target && fewer < target, "{pixels} at {count}");
                if count <= 3.0 {
                    assert_eq!(scrolled, target, "{pixels} at {count}");
                }
            }
        }
        assert_eq!(units_for_pixels(0.0, 2.0), 0);
        assert_eq!(pixel_units(0.0, false), (0, 0));
        assert_eq!(pixel_units(-0.0, true), (0, 0));
    }
}
