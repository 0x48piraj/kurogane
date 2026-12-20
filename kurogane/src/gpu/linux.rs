//! Linux GPU flags configuration.

use crate::chromium_flags::ChromiumFlags;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GpuVendor {
    Nvidia,
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DisplayServer {
    Wayland,
    X11,
}

pub(super) fn apply_hardware(flags: &mut ChromiumFlags) {
    let vendor = detect_gpu_vendor();
    let display = detect_display_server();

    match (vendor, display) {
        (GpuVendor::Nvidia, DisplayServer::Wayland) => {
            // NVIDIA's EGL and Wayland path seems unstable; force X11 through
            // the ozone platform selector
            flags.set_with_value("ozone-platform", "x11");
        }

        _ => {
            // Stacks that seem stable (AMD or Intel, X11, Mesa on Wayland) let
            // Chromium pick the platform
            flags.set_with_value("ozone-platform-hint", "auto");
        }
    }
}

/// Puts ANGLE on EGL for offscreen browsers on a GPU the way cefclient does.
///
/// A frame's texture carries a fence and reaches the kernel from that backend
/// alone. Through GLX a frame stays in the driver's batch up to several frames
/// behind the page. A backend already chosen stays.
pub(crate) fn apply_offscreen(flags: &mut ChromiumFlags) {
    if !flags.contains("use-angle") && !flags.contains("disable-gpu") {
        flags.set_with_value("use-angle", "gl-egl");
    }
}

fn detect_display_server() -> DisplayServer {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        DisplayServer::Wayland
    } else {
        DisplayServer::X11
    }
}

/// Returns the vendor IDs of the PCI devices present.
pub(super) fn pci_vendors() -> Vec<u16> {
    std::fs::read_to_string("/proc/bus/pci/devices")
        .map(|devices| parse_pci_vendors(&devices))
        .unwrap_or_default()
}

/// Parses the vendor ID from each line of `/proc/bus/pci/devices`.
///
/// The vendor ID is the first four hex digits of the second field.
fn parse_pci_vendors(devices: &str) -> Vec<u16> {
    devices
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1)?.get(..4))
        .filter_map(|vendor| u16::from_str_radix(vendor, 16).ok())
        .collect()
}

fn detect_gpu_vendor() -> GpuVendor {
    // An NVIDIA device in the PCI list (vendor ID 10de)
    if pci_vendors().contains(&0x10de) {
        return GpuVendor::Nvidia;
    }

    // Otherwise a loaded nvidia kernel module
    if let Ok(s) = std::fs::read_to_string("/proc/modules")
        && s.lines().any(|l| l.starts_with("nvidia "))
    {
        return GpuVendor::Nvidia;
    }

    GpuVendor::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offscreen_browsers_put_angle_on_egl() {
        let mut flags = ChromiumFlags::default();
        apply_offscreen(&mut flags);
        assert_eq!(flags.to_string(), "--use-angle=gl-egl\n");
    }

    #[test]
    fn a_chosen_backend_stays() {
        let mut flags = ChromiumFlags::default();
        flags.set_with_value("use-angle", "swiftshader");
        apply_offscreen(&mut flags);
        assert_eq!(flags.to_string(), "--use-angle=swiftshader\n");

        let mut flags = ChromiumFlags::default();
        flags.set("disable-gpu");
        apply_offscreen(&mut flags);
        assert_eq!(flags.to_string(), "--disable-gpu\n");
    }

    #[test]
    fn vendors_are_read_from_the_id_column_only() {
        // An Intel and an AMD device whose addresses contain "1af4" (virtio)
        // and "10de" (NVIDIA)
        let devices = "0010\t80869a49\t9f\t00000000a1af4004\t0\ti915\n\
                       0300\t100273bf\t7e\t00000000f10de00c\t0\tamdgpu\n";

        assert_eq!(parse_pci_vendors(devices), [0x8086, 0x1002]);
    }
}
