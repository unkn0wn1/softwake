//! Portable model directory paths for local turn, STT, LLM, and TTS assets.
//!
//! Matches the wake KWS layout: prefer `XDG_DATA_HOME`, else
//! `$HOME/.local/share` (or `%LOCALAPPDATA%` on Windows). Softwake does not
//! create these directories or download weights automatically.

use std::path::PathBuf;

fn data_home() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg);
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.is_empty() {
            return PathBuf::from(local);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    PathBuf::from(home).join(".local").join("share")
}

/// Root Softwake local data directory (`$XDG_DATA_HOME/softwake` or platform default).
#[must_use]
pub fn softwake_data_dir() -> PathBuf {
    data_home().join("softwake")
}

/// Directory for local end-of-turn detection weights (Smart Turn v3.2).
#[must_use]
pub fn turn_model_dir() -> PathBuf {
    softwake_data_dir().join("turn")
}

/// Directory for local STT checkpoints (Moonshine / Parakeet).
#[must_use]
pub fn asr_model_dir() -> PathBuf {
    softwake_data_dir().join("asr")
}

/// Directory for local LLM GGUF models (`llama-server`).
#[must_use]
pub fn llm_model_dir() -> PathBuf {
    softwake_data_dir().join("llm")
}

/// Directory for local TTS assets (Kokoro-82M).
#[must_use]
pub fn tts_model_dir() -> PathBuf {
    softwake_data_dir().join("tts")
}
