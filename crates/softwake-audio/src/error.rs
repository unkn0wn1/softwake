//! Error types for audio capture, playback, resampling, and device enumeration.

use thiserror::Error;

/// Failure returned by audio backends and DSP utilities.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AudioError {
    /// Requested input or output audio device was not found or disconnected.
    #[error("audio device unavailable: {0}")]
    DeviceUnavailable(String),

    /// Failed to construct an OS audio input or output stream.
    #[error("failed to build audio stream: {0}")]
    StreamBuild(String),

    /// Failed to start, pause, or stop an OS audio stream.
    #[error("audio stream control failed: {0}")]
    StreamControl(String),

    /// Device reported a sample format or channel layout that is not supported.
    #[error("unsupported audio format: {0}")]
    UnsupportedFormat(String),

    /// Sample rate was zero or outside the supported DSP range.
    #[error("invalid sample rate: {0} Hz")]
    InvalidSampleRate(u32),

    /// Native audio backend feature is not enabled in this build.
    #[error("native audio backend requires Cargo feature `{0}`")]
    FeatureDisabled(&'static str),
}
