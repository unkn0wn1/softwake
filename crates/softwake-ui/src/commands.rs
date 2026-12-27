//! Tauri commands wired to `softwake-ipc`, HUD mode management, and xAI OAuth.

use std::fs;
use std::path::PathBuf;
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::{Mutex, PoisonError};

use serde::Serialize;
use softwake_ipc::{
    BargeInSettings, Client, Command, SetupStatus, Status, ToolsSettings, VoiceBackend,
    WakePhrasesSettings, resolve_socket_path,
};
use softwake_soul::resolve_soul_dir;
use softwake_voice::{
    DevicePoll, UreqXaiTransport, XaiAuthStatus, current_xai_auth_status, delete_xai_tokens,
    now_unix_ms, poll_device_token, save_xai_tokens, start_device_auth,
    validate_xai_verification_url, xai_auth_path,
};
use tauri::Emitter;

use crate::HudMode;

#[derive(Debug, Clone)]
struct PendingXaiDevice {
    device_code: String,
    expires_at_ms: u64,
    interval_sec: u64,
}

static PENDING_XAI_DEVICE: Mutex<Option<PendingXaiDevice>> = Mutex::new(None);

fn clear_pending_xai_device() {
    let mut slot = PENDING_XAI_DEVICE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    *slot = None;
}

fn connect() -> Result<Client, String> {
    let path = resolve_socket_path(None).map_err(|error| error.to_string())?;
    Client::connect(&path).map_err(|error| error.to_string())
}

fn call(command: Command) -> Result<Status, String> {
    let mut client = connect()?;
    client.call(command).map_err(|error| error.to_string())
}

fn parse_backend_arg(raw: &str) -> Result<VoiceBackend, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "local" => Ok(VoiceBackend::Local),
        "cascaded" => Ok(VoiceBackend::Cascaded),
        "xai-s2s" | "xai_s2s" => Ok(VoiceBackend::XaiS2s),
        other => Err(format!(
            "unknown backend `{other}` (expected `local`, `cascaded`, or `xai-s2s`)"
        )),
    }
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

/// Update playback barge-in settings live and persist them to `config.json`.
///
/// # Errors
///
/// Returns the daemon validation or socket error as text.
#[tauri::command]
pub fn set_barge_in(barge_in: BargeInSettings) -> Result<Status, String> {
    let mut client = connect()?;
    client
        .set_barge_in(barge_in)
        .map_err(|error| error.to_string())
}

/// Validate, hot-reload KWS, and persist wake, sleep, and hibernate phrases.
///
/// # Errors
///
/// Returns the exact phrase validation, BPE encoding, or socket error as text.
#[tauri::command]
pub fn set_phrases(phrases: WakePhrasesSettings) -> Result<Status, String> {
    let mut client = connect()?;
    client
        .set_phrases(phrases)
        .map_err(|error| error.to_string())
}

/// Approve or deny a pending Tier 2 tool confirmation request, optionally
/// persisting an `"Always allow"` (`read_only`) override for standard tools.
///
/// # Errors
///
/// Returns the daemon rejection or socket error as text.
#[tauri::command]
pub fn respond_tool_confirm(
    call_id: String,
    approved: bool,
    always_allow: Option<bool>,
) -> Result<Status, String> {
    let mut client = connect()?;
    client
        .respond_tool_confirm_with_options(call_id, approved, always_allow.unwrap_or(false))
        .map_err(|error| error.to_string())
}

/// Merge, validate, apply live, and persist editable guarded tools settings.
///
/// # Errors
///
/// Returns the daemon validation or socket error as text.
#[tauri::command]
pub fn set_tools_settings(tools: ToolsSettings) -> Result<Status, String> {
    let mut client = connect()?;
    client
        .set_tools_settings(tools)
        .map_err(|error| error.to_string())
}

/// Temporarily expand or collapse the Mini-Bar HUD height for an inline Tier 2
/// confirmation banner without overwriting persisted `hud-position.json`.
///
/// When `tall` is `Some(true)` (for multi-line `run_shell` commands or tainted
/// confirmation notes), expands to the taller confirm height so commands are
/// never truncated.
///
/// # Errors
///
/// Returns an error if the HUD window is unavailable.
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri injects an owned AppHandle into window commands"
)]
pub fn set_hud_confirm_expanded(
    app: tauri::AppHandle,
    expanded: bool,
    tall: Option<bool>,
) -> Result<(), String> {
    crate::set_hud_confirm_expanded(&app, expanded, tall.unwrap_or(false))
}

fn resolve_soul_folder_path() -> Result<PathBuf, String> {
    if let Some(dir) = connect()
        .ok()
        .and_then(|mut client| client.get_setup_status().ok())
        .map(|setup| setup.soul_dir.trim().to_owned())
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
    {
        return Ok(dir);
    }
    resolve_soul_dir(None)
        .map(|dir| dir.path().to_path_buf())
        .map_err(|err| err.to_string())
}

/// Open Softwake's resolved soul directory in the OS file manager.
///
/// Takes no path argument from the webview; the directory is always resolved
/// in Rust via the daemon or [`softwake_soul::resolve_soul_dir`].
///
/// # Errors
///
/// Returns an error if the soul directory cannot be resolved, created,
/// canonicalized, or opened in the OS file manager.
#[tauri::command]
pub fn open_soul_folder() -> Result<String, String> {
    let dir = resolve_soul_folder_path()?;
    fs::create_dir_all(&dir)
        .map_err(|err| format!("failed to create soul directory {}: {err}", dir.display()))?;
    if !dir.is_dir() {
        return Err(format!("soul path {} is not a directory", dir.display()));
    }
    let canonical = fs::canonicalize(&dir).map_err(|err| {
        format!(
            "failed to canonicalize soul directory {}: {err}",
            dir.display()
        )
    })?;

    #[cfg(target_os = "macos")]
    let spawn = ProcessCommand::new("open")
        .arg(&canonical)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    #[cfg(target_os = "windows")]
    let spawn = {
        let raw = canonical.to_string_lossy();
        let target = if let Some(stripped) = raw.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{stripped}")
        } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            stripped.to_owned()
        } else {
            raw.into_owned()
        };
        ProcessCommand::new("explorer")
            .arg(&target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let spawn = ProcessCommand::new("xdg-open")
        .arg(&canonical)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    spawn
        .map(|_| ())
        .map_err(|err| format!("failed to open soul folder {}: {err}", canonical.display()))?;
    Ok(canonical.to_string_lossy().into_owned())
}

/// Show or focus the main control window, optionally focusing a specific section
/// (for example `"shell"` when clicking the `YOLO` / `TAINT-YOLO` HUD badge).
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri injects owned AppHandle and Option<String> command arguments"
)]
pub fn show_settings(app: tauri::AppHandle, section: Option<String>) {
    crate::tray::show_settings(&app);
    if let Some(target) = section
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let _ = app.emit("softwake://focus-section", target);
    }
}

/// Return the current persisted HUD mode (`"mini"` or `"full"`).
#[tauri::command]
#[must_use]
pub fn get_hud_mode() -> String {
    crate::current_hud_mode().as_str().to_owned()
}

/// Switch the `"hud"` window between `"mini"` and `"full"` modes and persist it.
///
/// # Errors
///
/// Returns an error if `mode` is invalid or the HUD window is unavailable.
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri injects owned AppHandle and String command arguments"
)]
pub fn set_hud_mode(app: tauri::AppHandle, mode: String) -> Result<String, String> {
    let parsed = HudMode::parse(&mode)
        .ok_or_else(|| format!("unknown HUD mode `{mode}` (expected `mini` or `full`)"))?;
    let applied = crate::apply_hud_mode(&app, parsed)?;
    Ok(applied.as_str().to_owned())
}

/// Hide the `"hud"` window completely to the system tray.
///
/// # Errors
///
/// Returns an error when the HUD window is unavailable or cannot be hidden.
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri injects an owned AppHandle into window commands"
)]
pub fn hide_hud(app: tauri::AppHandle) -> Result<(), String> {
    crate::hide_hud_window(&app)
}

/// Restore and show the `"hud"` window in the requested or last persisted mode.
///
/// # Errors
///
/// Returns an error if `mode` is invalid or the HUD window cannot be shown.
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri injects owned AppHandle and Option<String> command arguments"
)]
pub fn show_hud(app: tauri::AppHandle, mode: Option<String>) -> Result<(), String> {
    let parsed = match mode {
        Some(raw) => Some(
            HudMode::parse(&raw)
                .ok_or_else(|| format!("unknown HUD mode `{raw}` (expected `mini` or `full`)"))?,
        ),
        None => None,
    };
    crate::show_hud_window(&app, parsed)
}

/// Switch the daemon's active awake voice backend (`"local"`, `"cascaded"`, or `"xai-s2s"`) and optional xAI voice.
///
/// # Errors
///
/// Returns an error when `backend` is invalid or the daemon rejects the change.
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri injects owned String command arguments"
)]
pub fn set_backend(backend: String, voice: Option<String>) -> Result<Status, String> {
    let parsed = parse_backend_arg(&backend)?;
    let cleaned_voice = voice.and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    });
    let mut client = connect()?;
    client
        .set_backend(parsed, cleaned_voice)
        .map_err(|error| error.to_string())
}

/// Local-only xAI authentication status returned to the UI (never includes tokens).
#[derive(Debug, Clone, Serialize)]
pub struct XaiAuthUiStatus {
    /// Whether any xAI credential (`oauth` or `api_key`) is configured locally.
    pub signed_in: bool,
    /// Credential source (`"oauth"`, `"api_key"`, or `"none"`).
    pub source: &'static str,
    /// Optional OAuth access-token expiry timestamp in Unix milliseconds.
    pub expires_at_ms: Option<u64>,
}

fn build_xai_auth_ui_status() -> XaiAuthUiStatus {
    match current_xai_auth_status() {
        XaiAuthStatus::SignedInOAuth { expires_at_ms, .. } => XaiAuthUiStatus {
            signed_in: true,
            source: "oauth",
            expires_at_ms: (expires_at_ms > 0).then_some(expires_at_ms),
        },
        XaiAuthStatus::ApiKeyEnv => XaiAuthUiStatus {
            signed_in: true,
            source: "api_key",
            expires_at_ms: None,
        },
        XaiAuthStatus::NotSignedIn => XaiAuthUiStatus {
            signed_in: false,
            source: "none",
            expires_at_ms: None,
        },
    }
}

/// Read local xAI credential status with zero network I/O (never exposes tokens).
///
/// # Errors
///
/// Currently infallible; returns `Result` for uniform Tauri command handling.
#[tauri::command]
#[allow(
    clippy::unnecessary_wraps,
    reason = "uniform Result signature for Tauri frontend invoke error handling"
)]
pub fn xai_auth_status() -> Result<XaiAuthUiStatus, String> {
    Ok(build_xai_auth_ui_status())
}

/// Public device-code sign-in details returned to the UI (`device_code` stays in Rust).
#[derive(Debug, Clone, Serialize)]
pub struct XaiDeviceStartUi {
    /// Short human-readable verification code displayed to the user.
    pub user_code: String,
    /// Validated `https://auth.x.ai` or `https://accounts.x.ai` verification URL.
    pub verification_url: String,
    /// Server-requested poll interval in seconds.
    pub interval_sec: u64,
    /// Remaining lifetime of the device code in seconds.
    pub expires_in_sec: u64,
}

/// Start RFC 8628 xAI device-code sign-in and store `device_code` privately in Rust.
///
/// # Errors
///
/// Returns an error if the OAuth endpoint fails or returns an invalid verification URL.
#[tauri::command]
pub async fn xai_oauth_start() -> Result<XaiDeviceStartUi, String> {
    let start = tauri::async_runtime::spawn_blocking(|| {
        let transport = UreqXaiTransport::new();
        start_device_auth(&transport, now_unix_ms()).map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| err.to_string())??;

    validate_xai_verification_url(&start.verification_url).map_err(|err| err.to_string())?;
    let interval_sec = start.interval_sec.max(1);
    let expires_in_sec = start.expires_at_ms.saturating_sub(now_unix_ms()) / 1000;

    {
        let mut slot = PENDING_XAI_DEVICE
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = Some(PendingXaiDevice {
            device_code: start.device_code,
            expires_at_ms: start.expires_at_ms,
            interval_sec,
        });
    }

    Ok(XaiDeviceStartUi {
        user_code: start.user_code,
        verification_url: start.verification_url,
        interval_sec,
        expires_in_sec,
    })
}

/// Result of one xAI device-code token poll returned to the UI.
#[derive(Debug, Clone, Serialize)]
pub struct XaiDevicePollUi {
    /// `"pending"`, `"slow_down"`, `"complete"`, `"expired"`, or `"denied"`.
    pub status: &'static str,
    /// Recommended poll interval in seconds when pending or slowed down.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval_sec: Option<u64>,
    /// Safe display message on denial or expiry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Poll the active xAI device-code authorization once and persist tokens atomically on completion.
///
/// # Errors
///
/// Returns an error when no device flow is active, polling fails, or saving tokens fails.
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri injects an owned AppHandle into window commands"
)]
pub async fn xai_oauth_poll(app: tauri::AppHandle) -> Result<XaiDevicePollUi, String> {
    let pending = {
        let mut slot = PENDING_XAI_DEVICE
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(current) = slot.clone() else {
            return Err("no xAI sign-in flow in progress".to_owned());
        };
        if now_unix_ms() >= current.expires_at_ms {
            *slot = None;
            return Ok(XaiDevicePollUi {
                status: "expired",
                interval_sec: None,
                message: Some("xAI device code expired".to_owned()),
            });
        }
        current
    };

    let poll_result = tauri::async_runtime::spawn_blocking(move || {
        let transport = UreqXaiTransport::new();
        poll_device_token(
            &transport,
            &pending.device_code,
            pending.interval_sec,
            now_unix_ms(),
        )
        .map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| err.to_string())??;

    match poll_result {
        DevicePoll::Pending { interval_sec } => Ok(XaiDevicePollUi {
            status: "pending",
            interval_sec: Some(interval_sec.max(1)),
            message: None,
        }),
        DevicePoll::SlowDown { interval_sec } => {
            let next = interval_sec.max(1);
            let mut slot = PENDING_XAI_DEVICE
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(active) = slot.as_mut() {
                active.interval_sec = next;
            }
            Ok(XaiDevicePollUi {
                status: "slow_down",
                interval_sec: Some(next),
                message: None,
            })
        }
        DevicePoll::Tokens(tokens) => {
            save_xai_tokens(&xai_auth_path(), &tokens).map_err(|err| err.to_string())?;
            clear_pending_xai_device();
            let _ = app.emit("softwake://xai-auth", build_xai_auth_ui_status());
            Ok(XaiDevicePollUi {
                status: "complete",
                interval_sec: None,
                message: None,
            })
        }
        DevicePoll::Expired { message } => {
            clear_pending_xai_device();
            Ok(XaiDevicePollUi {
                status: "expired",
                interval_sec: None,
                message: Some(message),
            })
        }
        DevicePoll::Denied { message } => {
            clear_pending_xai_device();
            Ok(XaiDevicePollUi {
                status: "denied",
                interval_sec: None,
                message: Some(message),
            })
        }
    }
}

/// Cancel any pending xAI sign-in flow and delete persisted `xai-auth.json` credentials.
///
/// # Errors
///
/// Returns an error if deleting `xai-auth.json` fails.
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri injects an owned AppHandle into window commands"
)]
pub fn xai_oauth_sign_out(app: tauri::AppHandle) -> Result<(), String> {
    clear_pending_xai_device();
    delete_xai_tokens(&xai_auth_path()).map_err(|err| err.to_string())?;
    let _ = app.emit("softwake://xai-auth", build_xai_auth_ui_status());
    Ok(())
}

/// Open a validated `https://auth.x.ai` or `https://accounts.x.ai` verification URL in the user's system browser.
///
/// # Errors
///
/// Returns an error if `url` fails the strict `https://auth.x.ai` / `https://accounts.x.ai`
/// allowlist or launching the OS browser fails.
#[tauri::command]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Tauri injects owned String command arguments"
)]
pub fn open_xai_verification_url(url: String) -> Result<(), String> {
    let valid = validate_xai_verification_url(&url).map_err(|err| err.to_string())?;
    #[cfg(target_os = "macos")]
    let spawn = ProcessCommand::new("open")
        .arg(valid)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    #[cfg(target_os = "windows")]
    let spawn = ProcessCommand::new("rundll32")
        .args(["url.dll,FileProtocolHandler", valid])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let spawn = ProcessCommand::new("xdg-open")
        .arg(valid)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    spawn
        .map(|_| ())
        .map_err(|err| format!("failed to launch browser: {err}"))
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
