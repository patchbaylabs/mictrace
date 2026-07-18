//! cpal device enumeration (M0.8): lists inputs/outputs with channel counts and
//! sample rates for display in the desktop UI. Capture streams land at M1.5.

use cpal::traits::{DeviceTrait, HostTrait};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    Input,
    Output,
}

#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub name: String,
    pub kind: DeviceKind,
    pub channels: u16,
    pub sample_rate: u32,
    pub is_default: bool,
}

/// Enumerates all input and output devices on the default host. Devices that
/// fail to report a config are skipped rather than surfaced as errors: a
/// stale/disconnected device shouldn't blank the whole list.
pub fn enumerate_devices() -> Vec<DeviceInfo> {
    let host = cpal::default_host();
    let default_input_name = host
        .default_input_device()
        .and_then(|d| d.description().ok())
        .map(|desc| desc.name().to_string());
    let default_output_name = host
        .default_output_device()
        .and_then(|d| d.description().ok())
        .map(|desc| desc.name().to_string());

    let mut devices = Vec::new();

    if let Ok(inputs) = host.input_devices() {
        for device in inputs {
            let Ok(desc) = device.description() else {
                continue;
            };
            let name = desc.name().to_string();
            let Ok(config) = device.default_input_config() else {
                continue;
            };
            let is_default = default_input_name.as_deref() == Some(name.as_str());
            devices.push(DeviceInfo {
                name,
                kind: DeviceKind::Input,
                channels: config.channels(),
                sample_rate: config.sample_rate(),
                is_default,
            });
        }
    }

    if let Ok(outputs) = host.output_devices() {
        for device in outputs {
            let Ok(desc) = device.description() else {
                continue;
            };
            let name = desc.name().to_string();
            let Ok(config) = device.default_output_config() else {
                continue;
            };
            let is_default = default_output_name.as_deref() == Some(name.as_str());
            devices.push(DeviceInfo {
                name,
                kind: DeviceKind::Output,
                channels: config.channels(),
                sample_rate: config.sample_rate(),
                is_default,
            });
        }
    }

    devices
}

/// The default host's default input device, if any (M1.5 `capture::start`
/// needs the actual `cpal::Device` handle, not just its [`DeviceInfo`]).
pub fn default_input_device() -> Option<cpal::Device> {
    cpal::default_host().default_input_device()
}

/// The default host's default output device, if any.
pub fn default_output_device() -> Option<cpal::Device> {
    cpal::default_host().default_output_device()
}

/// Looks up a specific input or output device by its [`DeviceInfo::name`]
/// (Settings→Audio's device pickers, spec/05-desktop-ui.md §5.9) — unlike
/// `default_input_device`/`default_output_device`, which only ever return
/// the OS default. Uses the same by-name comparison `enumerate_devices`
/// already relies on to mark `is_default`; if two connected devices happen
/// to share a name, the first one this host enumerates wins.
pub fn device_by_name(kind: DeviceKind, name: &str) -> Option<cpal::Device> {
    let host = cpal::default_host();
    match kind {
        DeviceKind::Input => {
            let mut devices = host.input_devices().ok()?;
            devices.find(|d| device_name_matches(d, name))
        }
        DeviceKind::Output => {
            let mut devices = host.output_devices().ok()?;
            devices.find(|d| device_name_matches(d, name))
        }
    }
}

fn device_name_matches(device: &cpal::Device, name: &str) -> bool {
    device
        .description()
        .map(|desc| desc.name() == name)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerate_does_not_panic() {
        // CI runners may have zero audio devices; this must still return cleanly.
        let _ = enumerate_devices();
    }

    #[test]
    fn device_by_name_finds_an_enumerated_device_and_rejects_a_bogus_name() {
        // CI runners may have zero audio devices, so this can't assert a
        // hit — only that a real name (when one exists) round-trips, and a
        // name nothing reports never spuriously matches.
        let devices = enumerate_devices();
        if let Some(info) = devices.iter().find(|d| d.kind == DeviceKind::Input) {
            assert!(device_by_name(DeviceKind::Input, &info.name).is_some());
        }
        assert!(
            device_by_name(DeviceKind::Input, "definitely-not-a-real-device-name-xyz").is_none()
        );
    }
}
