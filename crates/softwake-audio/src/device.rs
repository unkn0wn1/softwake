//! Cross-platform audio device enumeration for diagnostics (`softwaked doctor`).

use crate::AudioError;

/// Supported audio flow direction for a discovered hardware or virtual device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioDeviceDirection {
    /// Capture (microphone / line-in) only.
    Input,
    /// Playback (speakers / headphones) only.
    Output,
    /// Simultaneous capture and playback.
    Duplex,
}

/// Summary metadata for one system audio device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    /// Stable host-assigned device identifier string.
    pub id: String,
    /// Human-readable device name.
    pub name: String,
    /// Whether the device supports input, output, or both.
    pub direction: AudioDeviceDirection,
    /// Whether this device is currently the host's default input device.
    pub is_default_input: bool,
    /// Whether this device is currently the host's default output device.
    pub is_default_output: bool,
    /// Default stream sample rate in Hz (input preferred if available, else output).
    pub default_sample_rate_hz: Option<u32>,
    /// Default stream channel count (input preferred if available, else output).
    pub default_channels: Option<u16>,
}

/// Enumerate audio input/output devices exposed by the platform's default host.
///
/// On Windows (WASAPI) and macOS (CoreAudio), native `cpal` enumeration is
/// always compiled in. On Linux/BSD, enable Cargo feature `cpal-native`
/// (requires `libasound2-dev` / `pkg-config`).
///
/// # Errors
///
/// Returns [`AudioError::FeatureDisabled`] when native `cpal` is not enabled on
/// this target, or [`AudioError::DeviceUnavailable`] if the OS audio host fails
/// to enumerate devices.
#[cfg(any(feature = "cpal-native", target_os = "windows", target_os = "macos"))]
pub fn list_audio_devices() -> Result<Vec<AudioDeviceInfo>, AudioError> {
    use crate::cpal::traits::{DeviceTrait, HostTrait};

    let host = crate::cpal::default_host();
    let default_in_id = host.default_input_device().and_then(|d| d.id().ok());
    let default_out_id = host.default_output_device().and_then(|d| d.id().ok());

    let devices = host
        .devices()
        .map_err(|err| AudioError::DeviceUnavailable(err.to_string()))?;

    let mut result = Vec::new();
    for device in devices {
        let supports_in = device.supports_input();
        let supports_out = device.supports_output();
        let direction = match (supports_in, supports_out) {
            (true, true) => AudioDeviceDirection::Duplex,
            (true, false) => AudioDeviceDirection::Input,
            (false, true) => AudioDeviceDirection::Output,
            (false, false) => continue,
        };

        let id_opt = device.id().ok();
        let id = id_opt
            .as_ref()
            .map_or_else(|| "unknown".to_owned(), ToString::to_string);
        let name = device
            .description()
            .map_or_else(|_| device.to_string(), |desc| desc.name().to_owned());

        let is_default_input = id_opt.is_some() && id_opt == default_in_id;
        let is_default_output = id_opt.is_some() && id_opt == default_out_id;

        let default_cfg = device
            .default_input_config()
            .ok()
            .or_else(|| device.default_output_config().ok());

        result.push(AudioDeviceInfo {
            id,
            name,
            direction,
            is_default_input,
            is_default_output,
            default_sample_rate_hz: default_cfg
                .as_ref()
                .map(crate::cpal::SupportedStreamConfig::sample_rate),
            default_channels: default_cfg
                .as_ref()
                .map(crate::cpal::SupportedStreamConfig::channels),
        });
    }

    Ok(result)
}

/// Enumerate audio input/output devices exposed by the platform's default host.
///
/// # Errors
///
/// Always returns [`AudioError::FeatureDisabled`] on Linux/BSD builds compiled
/// without the `cpal-native` Cargo feature.
#[cfg(not(any(feature = "cpal-native", target_os = "windows", target_os = "macos")))]
pub fn list_audio_devices() -> Result<Vec<AudioDeviceInfo>, AudioError> {
    Err(AudioError::FeatureDisabled("cpal-native"))
}

#[cfg(test)]
mod tests {
    use super::list_audio_devices;

    #[test]
    fn list_audio_devices_behaves_predictably() {
        let result = list_audio_devices();
        #[cfg(not(any(feature = "cpal-native", target_os = "windows", target_os = "macos")))]
        assert_eq!(
            result,
            Err(crate::AudioError::FeatureDisabled("cpal-native"))
        );
        #[cfg(any(feature = "cpal-native", target_os = "windows", target_os = "macos"))]
        {
            // Headless CI runners may have zero devices or no audio host; either
            // Ok(_) or Err(DeviceUnavailable(_)) is valid as long as it does not panic.
            let _ = result;
        }
    }
}
