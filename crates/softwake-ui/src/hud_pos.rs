//! Load optional saved HUD capsule position from the Softwake config root.
//!
//! File: `$XDG_CONFIG_HOME/softwake/hud-position.json` (or `~/.config/softwake/…`).

use std::fs;
use std::path::PathBuf;

use serde::Deserialize;
use softwake_soul::resolve_config_dir;

/// Logical top-left of a user-placed HUD.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct HudPosition {
    /// Logical X.
    pub x: f64,
    /// Logical Y.
    pub y: f64,
}

const FILE_NAME: &str = "hud-position.json";

fn config_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .or_else(|| std::env::var_os("APPDATA"))
        .map(PathBuf::from);
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    resolve_config_dir(xdg.as_deref(), home.as_deref()).ok()
}

/// Load a saved HUD position, if present and valid.
#[must_use]
pub fn load() -> Option<HudPosition> {
    let path = config_dir()?.join(FILE_NAME);
    let bytes = fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::HudPosition;

    #[test]
    fn deserializes_position_json() {
        let pos: HudPosition = serde_json::from_str(r#"{"x":100.0,"y":200.0}"#).expect("parse");
        assert!((pos.x - 100.0).abs() < f64::EPSILON);
        assert!((pos.y - 200.0).abs() < f64::EPSILON);
    }
}
