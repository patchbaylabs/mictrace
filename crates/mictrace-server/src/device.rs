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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerate_does_not_panic() {
        // CI runners may have zero audio devices; this must still return cleanly.
        let _ = enumerate_devices();
    }
}
