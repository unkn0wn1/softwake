//! Load and atomically persist HUD mode and optional window placement.
//!
//! File: `$XDG_CONFIG_HOME/softwake/hud-position.json` (or `~/.config/softwake/…`
//! on Unix, `%APPDATA%\softwake\hud-position.json` on Windows).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};
use softwake_soul::resolve_config_dir;

/// Presentation mode for the floating HUD window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HudMode {
    /// Compact frameless glass Mini-Bar pill.
    #[default]
    Mini,
    /// Full conversation HUD drawer.
    Full,
}

impl HudMode {
    /// Stable wire and persisted spelling (`"mini"` or `"full"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mini => "mini",
            Self::Full => "full",
        }
    }

    /// Parse `"mini"` or `"full"` (case-insensitive).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "mini" => Some(Self::Mini),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

/// Persisted HUD placement, mode, and optional custom Full HUD size.
///
/// Deserializes legacy `{"x": 100, "y": 200}` and `{"x": 100.0, "y": 200.0}`
/// payloads seamlessly, defaulting `mode` to [`HudMode::Mini`].
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct HudPosition {
    /// Logical X coordinate (optional; ignored on Linux Wayland).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_i32"
    )]
    pub x: Option<i32>,
    /// Logical Y coordinate (optional; ignored on Linux Wayland).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_i32"
    )]
    pub y: Option<i32>,
    /// Active HUD presentation mode (`mini` or `full`).
    #[serde(default)]
    pub mode: HudMode,
    /// Optional persisted logical width for `HudMode::Full`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_width: Option<f64>,
    /// Optional persisted logical height for `HudMode::Full`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_height: Option<f64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum IntOrFloat {
    Int(i64),
    Float(f64),
}

fn deserialize_opt_i32<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<IntOrFloat>::deserialize(deserializer)?;
    match raw {
        None => Ok(None),
        Some(IntOrFloat::Int(value)) => i32::try_from(value)
            .map(Some)
            .map_err(|_| serde::de::Error::custom("HUD coordinate out of i32 range")),
        Some(IntOrFloat::Float(value)) => {
            if !value.is_finite() {
                return Err(serde::de::Error::custom("HUD coordinate must be finite"));
            }
            let rounded = value.round();
            if rounded < f64::from(i32::MIN) || rounded > f64::from(i32::MAX) {
                return Err(serde::de::Error::custom("HUD coordinate out of i32 range"));
            }
            #[allow(
                clippy::cast_possible_truncation,
                reason = "rounded value is bounds-checked against i32::MIN..=i32::MAX"
            )]
            Ok(Some(rounded as i32))
        }
    }
}

const FILE_NAME: &str = "hud-position.json";

/// Detect whether the current Linux session runs under a Wayland compositor.
#[must_use]
pub fn is_wayland() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    std::env::var("WAYLAND_DISPLAY").is_ok_and(|value| !value.trim().is_empty())
        || std::env::var("XDG_SESSION_TYPE")
            .is_ok_and(|value| value.trim().eq_ignore_ascii_case("wayland"))
}

fn config_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .or_else(|| std::env::var_os("APPDATA"))
        .map(PathBuf::from);
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    resolve_config_dir(xdg.as_deref(), home.as_deref()).ok()
}

/// Load a saved HUD position and mode, if present and valid.
#[must_use]
pub fn load() -> Option<HudPosition> {
    let path = config_dir()?.join(FILE_NAME);
    load_from(&path)
}

/// Load a saved HUD position from an explicit path, if present and valid.
#[must_use]
pub fn load_from(path: &Path) -> Option<HudPosition> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Atomically save the HUD position and mode (`tmp` + `sync_all` + `rename`).
///
/// # Errors
///
/// Returns a descriptive error string when the config directory cannot be
/// resolved or the atomic file replacement fails.
pub fn save(pos: &HudPosition) -> Result<(), String> {
    let dir = config_dir().ok_or_else(|| "cannot resolve Softwake config directory".to_owned())?;
    save_to(&dir.join(FILE_NAME), pos)
}

/// Atomically save `pos` to `path` via a sibling `.tmp` file and rename.
///
/// # Errors
///
/// Returns a descriptive error string on serialization or filesystem failure.
pub fn save_to(path: &Path, pos: &HudPosition) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|err| format!("create config dir: {err}"))?;
    }

    let encoded = serde_json::to_vec_pretty(pos).map_err(|err| format!("encode HUD pos: {err}"))?;
    let mut tmp_name = path
        .file_name()
        .map_or_else(|| std::ffi::OsString::from(FILE_NAME), ToOwned::to_owned);
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(&encoded)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("write HUD pos temp file: {err}"));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("rename HUD pos file: {err}"));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{HudMode, HudPosition, load_from, save_to};

    #[test]
    fn deserializes_legacy_and_mode_position_json() {
        let legacy_float: HudPosition =
            serde_json::from_str(r#"{"x":100.0,"y":200.0}"#).expect("parse legacy floats");
        assert_eq!(legacy_float.x, Some(100));
        assert_eq!(legacy_float.y, Some(200));
        assert_eq!(legacy_float.mode, HudMode::Mini);

        let legacy_int: HudPosition =
            serde_json::from_str(r#"{"x":120,"y":340}"#).expect("parse legacy ints");
        assert_eq!(legacy_int.x, Some(120));
        assert_eq!(legacy_int.y, Some(340));
        assert_eq!(legacy_int.mode, HudMode::Mini);

        let wayland_mode_only: HudPosition =
            serde_json::from_str(r#"{"mode":"full"}"#).expect("parse mode only");
        assert_eq!(wayland_mode_only.x, None);
        assert_eq!(wayland_mode_only.y, None);
        assert_eq!(wayland_mode_only.mode, HudMode::Full);
    }

    #[test]
    fn atomic_save_and_load_round_trip() {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("softwake-ui-hud-pos-{}-{id}", std::process::id()));
        let path = dir.join("hud-position.json");

        let saved = HudPosition {
            x: Some(420),
            y: Some(880),
            mode: HudMode::Full,
            full_width: Some(520.0),
            full_height: Some(640.0),
        };
        save_to(&path, &saved).expect("save");
        assert!(!dir.join("hud-position.json.tmp").exists());
        assert_eq!(load_from(&path), Some(saved));

        let _ = fs::remove_dir_all(&dir);
    }
}
