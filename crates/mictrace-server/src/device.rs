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
///
/// Works around an upstream cpal bug (issue #21): on a machine with no input
/// devices at all, `Host::default_input_device()` still returns
/// `Some(Device)` — CoreAudio's default-device query succeeds but yields the
/// `kAudioObjectUnknown` sentinel (`AudioObjectID(0)`), and cpal wraps it
/// without checking. The first property query against that device (`name()`,
/// `default_input_config()`, `build_input_stream()`) then fails with a raw,
/// user-hostile `OSStatus`. `input_devices()` non-empty is the reliable
/// emptiness test; requiring `default_input_config()` to succeed also catches
/// the sentinel device if it somehow shows up alongside real ones.
pub fn default_input_device() -> Option<cpal::Device> {
    let host = cpal::default_host();
    host.input_devices().ok()?.next()?;
    let device = host.default_input_device()?;
    device.default_input_config().ok()?;
    Some(device)
}

/// The default host's default output device, if any. See
/// `default_input_device`'s doc comment: same upstream cpal sentinel-device
/// bug applies to output.
pub fn default_output_device() -> Option<cpal::Device> {
    let host = cpal::default_host();
    host.output_devices().ok()?.next()?;
    let device = host.default_output_device()?;
    device.default_output_config().ok()?;
    Some(device)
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
    fn default_device_some_iff_enumerate_finds_a_default() {
        // Issue #21: on a host with zero real input/output devices, cpal can
        // still hand back `Some(Device)` wrapping CoreAudio's
        // `kAudioObjectUnknown` sentinel. `default_input_device`/
        // `default_output_device` must agree with `enumerate_devices` about
        // whether an OS-designated default device exists, rather than
        // surfacing that sentinel as a live device.
        //
        // This deliberately checks `is_default`, not just "some input/output
        // device is enumerable" — cpal can enumerate real devices on a host
        // that has no OS-designated default at all (e.g. a sandboxed/headless
        // runner), which is a different condition from the sentinel-device
        // bug this guards against.
        let devices = enumerate_devices();
        let has_default_input = devices
            .iter()
            .any(|d| d.kind == DeviceKind::Input && d.is_default);
        let has_default_output = devices
            .iter()
            .any(|d| d.kind == DeviceKind::Output && d.is_default);
        assert_eq!(default_input_device().is_some(), has_default_input);
        assert_eq!(default_output_device().is_some(), has_default_output);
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
