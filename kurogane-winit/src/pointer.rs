//! winit's pointer buttons and wheel as Kurogane's.

use kurogane::{PointerButton, WheelDelta};
use winit::event::{MouseButton, MouseScrollDelta};

/// Returns `button` as the browser's button or None for one it lacks.
pub fn pointer_button(button: MouseButton) -> Option<PointerButton> {
    match button {
        MouseButton::Left => Some(PointerButton::Left),
        MouseButton::Middle => Some(PointerButton::Middle),
        MouseButton::Right => Some(PointerButton::Right),
        _ => None,
    }
}

/// Returns how far winit's `delta` turns the wheel. Positive values reveal the
/// content above and to the left in both.
pub fn wheel_delta(delta: MouseScrollDelta) -> WheelDelta {
    match delta {
        MouseScrollDelta::LineDelta(x, y) => WheelDelta::Lines {
            x: f64::from(x),
            y: f64::from(y),
        },
        MouseScrollDelta::PixelDelta(position) => WheelDelta::Pixels {
            x: position.x,
            y: position.y,
        },
    }
}

#[cfg(test)]
mod tests {
    use winit::dpi::PhysicalPosition;

    use super::*;

    #[test]
    fn buttons_beyond_three_have_none() {
        assert_eq!(pointer_button(MouseButton::Left), Some(PointerButton::Left));
        assert_eq!(pointer_button(MouseButton::Back), None);
    }

    #[test]
    fn wheel_keeps_its_signs() {
        assert_eq!(
            wheel_delta(MouseScrollDelta::LineDelta(1.0, -2.0)),
            WheelDelta::Lines { x: 1.0, y: -2.0 }
        );
        assert_eq!(
            wheel_delta(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
                -3.5, 4.0
            ))),
            WheelDelta::Pixels { x: -3.5, y: 4.0 }
        );
    }
}
