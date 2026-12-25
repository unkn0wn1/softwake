//! Tauri commands wired to the Phase-1 `softwake-ipc` schema.

use serde::Serialize;
use softwake_ipc::{Client, Command, SetupStatus, Status, resolve_socket_path};

fn connect() -> Result<Client, String> {
    let path = resolve_socket_path(None).map_err(|error| error.to_string())?;
    Client::connect(&path).map_err(|error| error.to_string())
}

fn call(command: Command) -> Result<Status, String> {
    let mut client = connect()?;
    client.call(command).map_err(|error| error.to_string())
}

/// Current daemon status snapshot.
///
/// # Errors
///
/// Returns the daemon or socket error as text.
#[tauri::command]
pub fn status() -> Result<Status, String> {
    call(Command::GetStatus)
}

/// Inspect local Phase-1 model and soul-pack setup status.
///
/// # Errors
///
/// Returns the daemon or socket error as text.
#[tauri::command]
pub fn setup_status() -> Result<SetupStatus, String> {
    let mut client = connect()?;
    client.get_setup_status().map_err(|error| error.to_string())
}

/// Enter awake from sleep when the soul pack is valid.
///
/// # Errors
///
/// Returns the daemon or socket error as text.
#[tauri::command]
pub fn wake() -> Result<Status, String> {
    call(Command::WakeFromUi)
}

/// Return to sleep from awake.
///
/// # Errors
///
/// Returns the daemon or socket error as text.
#[tauri::command]
pub fn sleep() -> Result<Status, String> {
    call(Command::Sleep)
}

/// Enter hibernate from sleep or awake (stops capture).
///
/// # Errors
///
/// Returns the daemon or socket error as text.
#[tauri::command]
pub fn hibernate() -> Result<Status, String> {
    call(Command::Hibernate)
}

/// Leave hibernate and land in sleep.
///
/// # Errors
///
/// Returns the daemon or socket error as text.
#[tauri::command]
pub fn resume() -> Result<Status, String> {
    call(Command::UiResume)
}

/// Mute or unmute microphone listening on the daemon.
///
/// # Errors
///
/// Returns the daemon or socket error as text.
#[tauri::command]
pub fn set_mic_mute(muted: bool) -> Result<Status, String> {
    let mut client = connect()?;
    client
        .set_mic_mute(muted)
        .map_err(|error| error.to_string())
}

/// Submit a typed text conversation turn while awake.
///
/// # Errors
///
/// Returns the daemon or socket error as text.
#[tauri::command]
pub fn send_text_turn(text: String) -> Result<Status, String> {
    let mut client = connect()?;
    client
        .send_text_turn(text)
        .map_err(|error| error.to_string())
}

/// Ask the daemon to re-read the four-file soul pack from disk.
///
/// # Errors
///
/// Returns the daemon or socket error as text.
#[tauri::command]
pub fn reload_soul() -> Result<Status, String> {
    call(Command::ReloadSoul)
}

/// Show or focus the main control window.
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri injects an owned AppHandle into window commands"
)]
pub fn show_settings(app: tauri::AppHandle) {
    crate::tray::show_settings(&app);
}

/// Build metadata for the desktop shell.
#[derive(Debug, Clone, Serialize)]
pub struct AppBuildInfo {
    /// Crate version (`CARGO_PKG_VERSION`).
    pub version: String,
    /// Short git SHA captured at build time.
    pub git_sha: String,
    /// Local build timestamp string.
    pub built_at: String,
    /// One-line label: `0.1.0 · abc1234 · stamp`.
    pub label: String,
}

/// Return UI compile-time build info (does not require a running daemon).
#[tauri::command]
#[must_use]
pub fn app_build_info() -> AppBuildInfo {
    let version = env!("SOFTWAKE_UI_VERSION").to_owned();
    let git_sha = env!("SOFTWAKE_UI_GIT_SHA").to_owned();
    let built_at = env!("SOFTWAKE_UI_BUILT_AT").to_owned();
    let label = format!("{version} · {git_sha} · {built_at}");
    AppBuildInfo {
        version,
        git_sha,
        built_at,
        label,
    }
}
