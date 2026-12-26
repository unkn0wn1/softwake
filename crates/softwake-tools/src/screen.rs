//! Phase 2b on-demand, single-frame `capture_screen` primitive.
//!
//! Hard privacy & safety invariants:
//! - Opt-in via [`ScreenCaptureConfig::screen_capture_enabled`] (default `false`).
//! - Strictly single-frame, on-demand only (zero background thread, zero recording).
//! - Defaults to Tier 2 (`ConfirmRequired`) and checks `ctx.is_awake()`.
//! - Fires the `on_screen_capture` hook immediately before OS capture so the UI
//!   can flash unmistakably.
//! - Uses [`TempFileGuard`] RAII cleanup so zero screenshot files ever remain on disk.
//! - Uses pure-Rust `image` 0.25 (zero Linux C display library dependencies).

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(target_os = "linux")]
use std::sync::mpsc::{self, RecvTimeoutError};
#[cfg(target_os = "linux")]
use std::thread;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::bin_resolve::apply_linux_session_env;
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
use crate::bin_resolve::resolve_binary;
#[cfg(target_os = "linux")]
use crate::bin_resolve::resolve_linux_wayland_display;
use crate::policy::{ToolError, ToolOutput, ToolSpec, ToolTier, sanitize_preview};
use crate::registry::{ExecutionContext, ToolHandler};

/// Default maximum width/height after aspect-preserving downscale.
pub const DEFAULT_MAX_DIMENSION: u32 = 1280;

/// Default JPEG quality (1..=100) for encoded screen captures.
pub const DEFAULT_JPEG_QUALITY: u8 = 80;

/// Default hard payload ceiling (`2 MiB`) for encoded JPEG bytes.
pub const DEFAULT_MAX_ENCODED_BYTES: usize = 2 * 1024 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[cfg(target_os = "linux")]
static PORTAL_TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);

#[cfg(target_os = "linux")]
const PORTAL_RESPONSE_TIMEOUT: Duration = Duration::from_secs(45);

#[cfg(target_os = "linux")]
const PORTAL_POLL_SLICE: Duration = Duration::from_millis(50);

const fn default_confirm_required() -> ToolTier {
    ToolTier::ConfirmRequired
}

const fn default_max_dimension() -> u32 {
    DEFAULT_MAX_DIMENSION
}

const fn default_jpeg_quality() -> u8 {
    DEFAULT_JPEG_QUALITY
}

const fn default_max_encoded_bytes() -> usize {
    DEFAULT_MAX_ENCODED_BYTES
}

/// Configuration for the on-demand `capture_screen` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenCaptureConfig {
    /// Explicit opt-in switch (default `false`). When `false`, `capture_screen`
    /// immediately returns [`ToolError::Disabled`] without touching OS capture.
    #[serde(default)]
    pub screen_capture_enabled: bool,
    /// Safety tier for `capture_screen` (default: `confirm_required`).
    #[serde(default = "default_confirm_required")]
    pub tier: ToolTier,
    /// Maximum output width/height in pixels (default: `1280`).
    #[serde(default = "default_max_dimension")]
    pub max_dimension: u32,
    /// Initial JPEG quality 1..=100 (default: `80`).
    #[serde(default = "default_jpeg_quality")]
    pub jpeg_quality: u8,
    /// Maximum encoded JPEG byte budget (default: `2 MiB`).
    #[serde(default = "default_max_encoded_bytes")]
    pub max_encoded_bytes: usize,
}

impl Default for ScreenCaptureConfig {
    fn default() -> Self {
        Self {
            screen_capture_enabled: false,
            tier: default_confirm_required(),
            max_dimension: default_max_dimension(),
            jpeg_quality: default_jpeg_quality(),
            max_encoded_bytes: default_max_encoded_bytes(),
        }
    }
}

/// RAII guard that removes a temporary screenshot file when dropped, even on error.
#[derive(Debug)]
pub struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    /// Allocate a unique temporary file path inside `std::env::temp_dir()`.
    #[must_use]
    pub fn new_in_temp(prefix: &str, ext: &str) -> Self {
        let pid = std::process::id();
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let file_name = format!("{prefix}-{pid}-{nanos}-{seq}.{ext}");
        Self {
            path: std::env::temp_dir().join(file_name),
        }
    }

    /// Wrap an existing file path so it is unconditionally deleted on drop.
    #[must_use]
    pub const fn from_path(path: PathBuf) -> Self {
        Self { path }
    }

    /// Return the guarded file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Mockable single-frame screen capture boundary returning raw PNG or JPEG bytes.
pub trait ScreenCapturer: Send + Sync {
    /// Capture one still frame of the current display as raw PNG or JPEG bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::ExecutionFailed`] if capture fails.
    fn capture_frame(&self) -> Result<Vec<u8>, ToolError>;

    /// Capture one still frame while honoring cancellation/sleep checks.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Cancelled`] if `is_cancelled()` becomes true, or
    /// [`ToolError::ExecutionFailed`] if capture fails.
    fn capture_frame_cancellable(
        &self,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>, ToolError> {
        if is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        self.capture_frame()
    }
}

/// Mockable multimodal vision analyzer boundary.
pub trait VisionAnalyzer: Send + Sync {
    /// Analyze a base64-encoded image (`mime`, e.g. `"image/jpeg"`) against `question`.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::ExecutionFailed`] if the vision model/service fails.
    fn analyze(&self, question: &str, jpeg_b64: &str, mime: &str) -> Result<String, ToolError>;
}

/// Ordered Linux screen-capture backend candidates selected from session desktop metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxCaptureBackend {
    /// `xdg-desktop-portal` Screenshot via native D-Bus (`zbus`).
    Portal,
    /// `grim` (`wlr-screencopy-unstable-v1`, Sway/Hyprland/wlroots).
    Grim,
    /// KDE `spectacle`.
    Spectacle,
    /// GNOME `gnome-screenshot`.
    GnomeScreenshot,
    /// X11 `scrot`.
    Scrot,
    /// X11 `maim`.
    Maim,
    /// X11 `ImageMagick` `import`.
    Import,
}

impl LinuxCaptureBackend {
    /// Executable binary or D-Bus backend identifier required by this backend.
    #[must_use]
    pub const fn binary_name(self) -> &'static str {
        match self {
            Self::Portal => "xdg-desktop-portal",
            Self::Grim => "grim",
            Self::Spectacle => "spectacle",
            Self::GnomeScreenshot => "gnome-screenshot",
            Self::Scrot => "scrot",
            Self::Maim => "maim",
            Self::Import => "import",
        }
    }

    /// Human-readable label shown in diagnostics.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Portal => "xdg-desktop-portal (native D-Bus)",
            Self::Grim => "grim",
            Self::Spectacle => "spectacle",
            Self::GnomeScreenshot => "gnome-screenshot",
            Self::Scrot => "scrot",
            Self::Maim => "maim",
            Self::Import => "import",
        }
    }
}

/// Select Linux capture backends in desktop-aware priority order.
///
/// - GNOME Wayland uses `xdg-desktop-portal` exclusively (never falling back to
///   broken wlroots `grim`, KDE `spectacle`, or legacy X11 `gnome-screenshot`).
/// - KDE Wayland tries `spectacle`, then `xdg-desktop-portal`.
/// - wlroots / other Wayland tries `grim`, then `xdg-desktop-portal`.
/// - Pure X11 uses `scrot` -> `maim` -> `import` -> `gnome-screenshot` -> `spectacle`.
#[must_use]
pub fn select_linux_capture_backends(
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
    xdg_current_desktop: Option<&str>,
) -> Vec<LinuxCaptureBackend> {
    let has_wayland = wayland_display.is_some_and(|s| !s.trim().is_empty());
    let has_x11 = x11_display.is_some_and(|s| !s.trim().is_empty());
    let desktop = xdg_current_desktop.unwrap_or("").to_ascii_lowercase();

    if has_wayland {
        if desktop.contains("kde") || desktop.contains("plasma") {
            vec![LinuxCaptureBackend::Spectacle, LinuxCaptureBackend::Portal]
        } else if desktop.contains("gnome") {
            vec![LinuxCaptureBackend::Portal]
        } else {
            vec![LinuxCaptureBackend::Grim, LinuxCaptureBackend::Portal]
        }
    } else if has_x11 {
        vec![
            LinuxCaptureBackend::Scrot,
            LinuxCaptureBackend::Maim,
            LinuxCaptureBackend::Import,
            LinuxCaptureBackend::GnomeScreenshot,
            LinuxCaptureBackend::Spectacle,
        ]
    } else {
        Vec::new()
    }
}

/// Parsed `org.freedesktop.portal.Request.Response` signal payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalResponse {
    /// Portal capture succeeded (`code == 0`) with a `file://` URI.
    Success {
        /// Raw `file://...` URI string reported by the portal.
        uri: String,
    },
    /// User cancelled the portal prompt (`code == 1`).
    Cancelled,
    /// Portal failed with non-zero response code (`code >= 2`).
    Failed(u32),
}

/// Build the predicted `xdg-desktop-portal` request D-Bus object path from
/// a D-Bus connection's `unique_name` (e.g. `":1.88"`) and `handle_token`.
///
/// Sanitizes `unique_name` by stripping any leading `':'` and replacing `'.'`
/// with `'_'`, yielding `/org/freedesktop/portal/desktop/request/<sanitized>/<handle_token>`.
///
/// # Errors
///
/// Returns [`ToolError::ExecutionFailed`] if `unique_name` or `handle_token` is
/// empty or contains invalid D-Bus object-path element characters.
pub fn build_portal_request_path(
    unique_name: &str,
    handle_token: &str,
) -> Result<String, ToolError> {
    let trimmed_sender = unique_name.trim();
    let stripped = trimmed_sender.strip_prefix(':').unwrap_or(trimmed_sender);
    let sanitized = stripped.replace('.', "_");
    if sanitized.is_empty()
        || !sanitized
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(ToolError::ExecutionFailed(format!(
            "invalid D-Bus unique name for portal request path: '{}'",
            sanitize_preview(unique_name, 64)
        )));
    }
    let token = handle_token.trim();
    if token.is_empty()
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(ToolError::ExecutionFailed(format!(
            "invalid handle_token for portal request path: '{}'",
            sanitize_preview(handle_token, 64)
        )));
    }
    Ok(format!(
        "/org/freedesktop/portal/desktop/request/{sanitized}/{token}"
    ))
}

/// Convert a decoded `org.freedesktop.portal.Request.Response` code and optional
/// `"uri"` result string into a [`PortalResponse`].
///
/// # Errors
///
/// Returns [`ToolError::ExecutionFailed`] if `response_code == 0` but `uri` is
/// missing or empty.
pub fn parse_portal_response(
    response_code: u32,
    uri: Option<&str>,
) -> Result<PortalResponse, ToolError> {
    match response_code {
        0 => {
            let raw_uri = uri
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ToolError::ExecutionFailed(
                        "xdg-desktop-portal screenshot succeeded without a 'uri' result".to_owned(),
                    )
                })?;
            Ok(PortalResponse::Success {
                uri: raw_uri.to_owned(),
            })
        }
        1 => Ok(PortalResponse::Cancelled),
        other => Ok(PortalResponse::Failed(other)),
    }
}

fn extract_file_uri_str(text: &str) -> Option<String> {
    let start = text.find("file://")?;
    let quote = if start > 0 {
        text[..start]
            .chars()
            .next_back()
            .filter(|&c| c == '\'' || c == '"')
    } else {
        None
    };
    let rest = &text[start..];
    let end = if let Some(q) = quote {
        rest.find([q, '\n', '\r']).unwrap_or(rest.len())
    } else {
        rest.find(['\'', '"', ')', '>', '}', ',', ' ', '\n', '\r'])
            .unwrap_or(rest.len())
    };
    let uri = &rest[..end];
    if uri.len() > "file://".len() {
        Some(uri.to_owned())
    } else {
        None
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

/// Extract and UTF-8 percent-decode a `file://` URI path from `output`.
#[must_use]
pub fn extract_file_uri_path(output: &str) -> Option<PathBuf> {
    let uri = extract_file_uri_str(output)?;
    let after_scheme = uri.strip_prefix("file://")?;
    let raw_path = after_scheme
        .strip_prefix("localhost")
        .filter(|rest| rest.starts_with('/'))
        .unwrap_or(after_scheme);
    if raw_path.is_empty() {
        return None;
    }
    let decoded = percent_decode_utf8(raw_path);
    if decoded.is_empty() {
        None
    } else {
        Some(PathBuf::from(decoded))
    }
}

/// Production cross-platform single-frame screen capturer (zero C display libs, zero `sh -c`).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsScreenCapturer;

#[cfg(any(target_os = "linux", target_os = "macos"))]
enum CaptureAttempt {
    Ok(Vec<u8>),
    NotFound,
    #[cfg(target_os = "linux")]
    Cancelled,
    #[cfg(target_os = "linux")]
    PortalCancelled,
    Failed(String),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_capture_to_file(
    program: &str,
    args: &[&std::ffi::OsStr],
    out_path: &Path,
) -> CaptureAttempt {
    let Some(resolved) = resolve_binary(program) else {
        return CaptureAttempt::NotFound;
    };
    let mut cmd = Command::new(&resolved);
    apply_linux_session_env(&mut cmd);
    let output = match cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(o) => o,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return CaptureAttempt::NotFound,
        Err(err) => return CaptureAttempt::Failed(format!("failed to spawn '{program}': {err}")),
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = sanitize_preview(&stderr, 160);
        return CaptureAttempt::Failed(if detail.is_empty() {
            format!(
                "'{program}' exited with {}",
                output.status.code().unwrap_or(-1)
            )
        } else {
            format!(
                "'{program}' exited with {}: {detail}",
                output.status.code().unwrap_or(-1)
            )
        });
    }

    match fs::read(out_path) {
        Ok(bytes) if !bytes.is_empty() => CaptureAttempt::Ok(bytes),
        Ok(_) => CaptureAttempt::Failed(format!("'{program}' produced an empty screenshot file")),
        Err(err) => CaptureAttempt::Failed(format!(
            "'{program}' succeeded but screenshot file could not be read: {err}"
        )),
    }
}

#[cfg(target_os = "linux")]
fn open_linux_session_dbus() -> Result<zbus::blocking::Connection, String> {
    if let Some(addr) = crate::bin_resolve::resolve_linux_dbus_address() {
        match zbus::blocking::connection::Builder::address(addr.as_str())
            .and_then(zbus::blocking::connection::Builder::build)
        {
            Ok(conn) => return Ok(conn),
            Err(addr_err) => {
                tracing::debug!(
                    error = %addr_err,
                    "zbus Builder::address failed; falling back to Connection::session()"
                );
            }
        }
    }
    zbus::blocking::Connection::session()
        .map_err(|err| format!("failed to connect to Linux session D-Bus: {err}"))
}

#[cfg(target_os = "linux")]
fn decode_portal_response_signal(msg: &zbus::Message) -> Result<PortalResponse, String> {
    use std::collections::HashMap;
    use zbus::zvariant::OwnedValue;

    let (code, results): (u32, HashMap<String, OwnedValue>) = msg
        .body()
        .deserialize()
        .map_err(|err| format!("failed to decode xdg-desktop-portal Response signal: {err}"))?;
    let uri = results
        .get("uri")
        .and_then(|val| <&str>::try_from(val).ok());
    parse_portal_response(code, uri).map_err(|err| err.to_string())
}

#[cfg(target_os = "linux")]
fn close_portal_request_and_connection(
    conn: zbus::blocking::Connection,
    req_path: &str,
    signal_thread: thread::JoinHandle<()>,
) {
    if let Ok(req_proxy) = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        req_path,
        "org.freedesktop.portal.Request",
    ) {
        let _: Result<(), _> = req_proxy.call("Close", &());
    }
    let _ = conn.close();
    let _ = signal_thread.join();
}

#[cfg(target_os = "linux")]
fn subscribe_portal_response(
    conn: &zbus::blocking::Connection,
    req_path: String,
) -> Result<zbus::blocking::proxy::SignalIterator<'static>, String> {
    let req_proxy = zbus::blocking::Proxy::new(
        conn,
        "org.freedesktop.portal.Desktop",
        req_path,
        "org.freedesktop.portal.Request",
    )
    .map_err(|err| format!("failed to create portal Request proxy: {err}"))?;
    req_proxy
        .receive_signal("Response")
        .map_err(|err| format!("failed to subscribe to xdg-desktop-portal Response signal: {err}"))
}

#[cfg(target_os = "linux")]
fn try_wayland_portal_capture(is_cancelled: &dyn Fn() -> bool) -> CaptureAttempt {
    use std::collections::HashMap;
    use zbus::zvariant::{OwnedObjectPath, Value as ZValue};

    if is_cancelled() {
        return CaptureAttempt::Cancelled;
    }

    let conn = match open_linux_session_dbus() {
        Ok(c) => c,
        Err(err) => return CaptureAttempt::Failed(err),
    };

    let Some(unique_name) = conn.unique_name() else {
        let _ = conn.close();
        return CaptureAttempt::Failed(
            "Linux session D-Bus connection has no unique bus name".to_owned(),
        );
    };

    let token = format!(
        "softwake_{}_{}",
        std::process::id(),
        PORTAL_TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let predicted_path = match build_portal_request_path(unique_name.as_str(), &token) {
        Ok(p) => p,
        Err(err) => {
            let _ = conn.close();
            return CaptureAttempt::Failed(err.to_string());
        }
    };

    // 1. Subscribe to `org.freedesktop.portal.Request.Response` on the predicted
    //    object path on THIS SAME persistent connection BEFORE calling Screenshot.
    let mut signals = match subscribe_portal_response(&conn, predicted_path.clone()) {
        Ok(s) => s,
        Err(err) => {
            let _ = conn.close();
            return CaptureAttempt::Failed(err);
        }
    };

    if is_cancelled() {
        drop(signals);
        let _ = conn.close();
        return CaptureAttempt::Cancelled;
    }

    // 2. Call `org.freedesktop.portal.Screenshot.Screenshot` on the same connection
    //    so xdg-desktop-portal keeps the request alive for the full lifetime of `conn`.
    let screenshot_proxy = match zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Screenshot",
    ) {
        Ok(p) => p,
        Err(err) => {
            drop(signals);
            let _ = conn.close();
            return CaptureAttempt::Failed(format!(
                "failed to create portal Screenshot proxy: {err}"
            ));
        }
    };

    let mut options: HashMap<&str, ZValue<'_>> = HashMap::new();
    options.insert("handle_token", ZValue::from(token.as_str()));
    options.insert("interactive", ZValue::from(false));

    let returned_path: OwnedObjectPath = match screenshot_proxy.call("Screenshot", &("", options)) {
        Ok(path) => path,
        Err(err) => {
            drop(signals);
            let _ = conn.close();
            return CaptureAttempt::Failed(format!(
                "xdg-desktop-portal Screenshot call failed: {err}"
            ));
        }
    };

    let active_req_path = if returned_path.as_str() == predicted_path.as_str() {
        predicted_path
    } else {
        // Portal unexpectedly returned a different request path; subscribe on the
        // same connection without dropping it.
        drop(signals);
        let fallback_path = returned_path.as_str().to_owned();
        signals = match subscribe_portal_response(&conn, fallback_path.clone()) {
            Ok(s) => s,
            Err(err) => {
                let _ = conn.close();
                return CaptureAttempt::Failed(err);
            }
        };
        fallback_path
    };

    // 3. Await `Response(u32, a{sv})` on a helper thread while polling cancellation
    //    every 50 ms up to PORTAL_RESPONSE_TIMEOUT (45 seconds).
    let (resp_tx, resp_rx) = mpsc::sync_channel::<Result<PortalResponse, String>>(1);
    let signal_thread = thread::spawn(move || {
        if let Some(msg) = signals.next() {
            let _ = resp_tx.send(decode_portal_response_signal(&msg));
        }
    });

    await_portal_response(
        conn,
        &active_req_path,
        &resp_rx,
        signal_thread,
        is_cancelled,
    )
}

#[cfg(target_os = "linux")]
fn await_portal_response(
    conn: zbus::blocking::Connection,
    req_path: &str,
    resp_rx: &mpsc::Receiver<Result<PortalResponse, String>>,
    signal_thread: thread::JoinHandle<()>,
    is_cancelled: &dyn Fn() -> bool,
) -> CaptureAttempt {
    let deadline = Instant::now() + PORTAL_RESPONSE_TIMEOUT;
    loop {
        if is_cancelled() {
            close_portal_request_and_connection(conn, req_path, signal_thread);
            return CaptureAttempt::Cancelled;
        }
        let now = Instant::now();
        if now >= deadline {
            close_portal_request_and_connection(conn, req_path, signal_thread);
            return CaptureAttempt::Failed(
                "xdg-desktop-portal screenshot timed out waiting for portal response".to_owned(),
            );
        }
        let slice = PORTAL_POLL_SLICE.min(deadline.saturating_duration_since(now));
        match resp_rx.recv_timeout(slice) {
            Ok(Ok(PortalResponse::Success { uri })) => {
                let _ = conn.close();
                let _ = signal_thread.join();
                let Some(file_path) = extract_file_uri_path(&uri) else {
                    return CaptureAttempt::Failed(format!(
                        "xdg-desktop-portal returned an invalid screenshot URI: {}",
                        sanitize_preview(&uri, 120)
                    ));
                };
                return read_portal_screenshot_file(file_path);
            }
            Ok(Ok(PortalResponse::Cancelled)) => {
                let _ = conn.close();
                let _ = signal_thread.join();
                return CaptureAttempt::PortalCancelled;
            }
            Ok(Ok(PortalResponse::Failed(code))) => {
                let _ = conn.close();
                let _ = signal_thread.join();
                return CaptureAttempt::Failed(format!(
                    "xdg-desktop-portal screenshot failed with response code {code}"
                ));
            }
            Ok(Err(err)) => {
                let _ = conn.close();
                let _ = signal_thread.join();
                return CaptureAttempt::Failed(err);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                close_portal_request_and_connection(conn, req_path, signal_thread);
                return CaptureAttempt::Failed(
                    "xdg-desktop-portal signal stream closed before delivering a response"
                        .to_owned(),
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn read_portal_screenshot_file(file_path: PathBuf) -> CaptureAttempt {
    let guard = TempFileGuard::from_path(file_path);
    match fs::read(guard.path()) {
        Ok(bytes) if !bytes.is_empty() => CaptureAttempt::Ok(bytes),
        Ok(_) => {
            CaptureAttempt::Failed("xdg-desktop-portal produced an empty screenshot".to_owned())
        }
        Err(err) => CaptureAttempt::Failed(format!("failed reading portal screenshot file: {err}")),
    }
}

#[cfg(target_os = "linux")]
fn capture_linux(path: &Path, is_cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>, ToolError> {
    use std::ffi::OsStr;

    let path_os = path.as_os_str();
    let wayland = resolve_linux_wayland_display();
    let x11 = std::env::var("DISPLAY")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .ok()
        .filter(|v| !v.trim().is_empty());

    let backends =
        select_linux_capture_backends(wayland.as_deref(), x11.as_deref(), desktop.as_deref());
    if backends.is_empty() {
        return Err(ToolError::ExecutionFailed(
            "no Linux display detected (neither WAYLAND_DISPLAY nor DISPLAY is set)".to_owned(),
        ));
    }

    let mut errors = Vec::new();
    for backend in backends {
        if is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let attempt = match backend {
            LinuxCaptureBackend::Portal => try_wayland_portal_capture(is_cancelled),
            LinuxCaptureBackend::Grim => run_capture_to_file("grim", &[path_os], path),
            LinuxCaptureBackend::Spectacle => run_capture_to_file(
                "spectacle",
                &[
                    OsStr::new("-b"),
                    OsStr::new("-n"),
                    OsStr::new("-f"),
                    OsStr::new("-o"),
                    path_os,
                ],
                path,
            ),
            LinuxCaptureBackend::GnomeScreenshot => {
                run_capture_to_file("gnome-screenshot", &[OsStr::new("-f"), path_os], path)
            }
            LinuxCaptureBackend::Scrot => {
                run_capture_to_file("scrot", &[OsStr::new("-o"), path_os], path)
            }
            LinuxCaptureBackend::Maim => run_capture_to_file("maim", &[path_os], path),
            LinuxCaptureBackend::Import => run_capture_to_file(
                "import",
                &[OsStr::new("-window"), OsStr::new("root"), path_os],
                path,
            ),
        };
        match attempt {
            CaptureAttempt::Ok(bytes) => return Ok(bytes),
            CaptureAttempt::Cancelled => return Err(ToolError::Cancelled),
            CaptureAttempt::PortalCancelled => {
                return Err(ToolError::ExecutionFailed(
                    "screen capture was cancelled by the desktop portal".to_owned(),
                ));
            }
            CaptureAttempt::NotFound => {
                errors.push(format!("{}: not found", backend.binary_name()));
            }
            CaptureAttempt::Failed(msg) => errors.push(msg),
        }
    }

    Err(ToolError::ExecutionFailed(format!(
        "screen capture failed on Linux: {}",
        errors.join("; ")
    )))
}

#[cfg(target_os = "macos")]
fn capture_macos(path: &Path) -> Result<Vec<u8>, ToolError> {
    use std::ffi::OsStr;

    let args = [
        OsStr::new("-x"),
        OsStr::new("-t"),
        OsStr::new("png"),
        path.as_os_str(),
    ];
    match run_capture_to_file("screencapture", &args, path) {
        CaptureAttempt::Ok(bytes) => Ok(bytes),
        CaptureAttempt::NotFound => Err(ToolError::ExecutionFailed(
            "screencapture utility not found on macOS".to_owned(),
        )),
        CaptureAttempt::Failed(msg) => Err(ToolError::ExecutionFailed(msg)),
    }
}

#[cfg(target_os = "windows")]
const WINDOWS_SCREEN_CAPTURE_PS: &str = "Add-Type -AssemblyName System.Windows.Forms; Add-Type -AssemblyName System.Drawing; $b = [System.Windows.Forms.SystemInformation]::VirtualScreen; $bmp = New-Object System.Drawing.Bitmap($b.Width, $b.Height); $g = [System.Drawing.Graphics]::FromImage($bmp); $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size); $bmp.Save($env:SOFTWAKE_CAPTURE_OUT, [System.Drawing.Imaging.ImageFormat]::Png); $g.Dispose(); $bmp.Dispose()";

#[cfg(target_os = "windows")]
fn capture_windows(path: &Path) -> Result<Vec<u8>, ToolError> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let ps_bin = resolve_binary("powershell")
        .or_else(|| resolve_binary("pwsh"))
        .unwrap_or_else(|| PathBuf::from("powershell"));

    let output = Command::new(&ps_bin)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            WINDOWS_SCREEN_CAPTURE_PS,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .env("SOFTWAKE_CAPTURE_OUT", path.as_os_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| ToolError::ExecutionFailed(format!("failed to spawn powershell: {err}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ToolError::ExecutionFailed(format!(
            "Windows screen capture failed: {}",
            sanitize_preview(&stderr, 200)
        )));
    }

    let bytes = fs::read(path).map_err(|err| {
        ToolError::ExecutionFailed(format!("failed reading Windows capture file: {err}"))
    })?;
    if bytes.is_empty() {
        return Err(ToolError::ExecutionFailed(
            "Windows screen capture produced an empty image".to_owned(),
        ));
    }
    Ok(bytes)
}

impl ScreenCapturer for OsScreenCapturer {
    fn capture_frame(&self) -> Result<Vec<u8>, ToolError> {
        self.capture_frame_cancellable(&|| false)
    }

    fn capture_frame_cancellable(
        &self,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>, ToolError> {
        if is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let guard = TempFileGuard::new_in_temp("softwake-screen", "png");

        #[cfg(target_os = "linux")]
        {
            capture_linux(guard.path(), is_cancelled)
        }

        #[cfg(target_os = "macos")]
        {
            let _ = is_cancelled;
            capture_macos(guard.path())
        }

        #[cfg(target_os = "windows")]
        {
            let _ = is_cancelled;
            capture_windows(guard.path())
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = (guard.path(), is_cancelled);
            Err(ToolError::ExecutionFailed(
                "screen capture is not supported on this platform".to_owned(),
            ))
        }
    }
}

/// Pure-Rust decode, aspect-preserving downscale (`FilterType::Triangle`), and
/// size-bounded JPEG encode (`<= max_encoded_bytes`) using `image` 0.25.
///
/// Returns `(jpeg_bytes, final_width, final_height)`.
///
/// # Errors
///
/// Returns [`ToolError::ExecutionFailed`] if decoding or JPEG encoding fails,
/// or if the image cannot be reduced within `max_encoded_bytes`.
pub fn encode_capture_jpeg(
    raw_bytes: &[u8],
    max_dimension: u32,
    initial_quality: u8,
    max_encoded_bytes: usize,
) -> Result<(Vec<u8>, u32, u32), ToolError> {
    let max_dim = max_dimension.max(1);
    let mut img = image::load_from_memory(raw_bytes)
        .map_err(|err| ToolError::ExecutionFailed(format!("failed to decode screenshot: {err}")))?;

    if img.width().max(img.height()) > max_dim {
        img = img.resize(max_dim, max_dim, FilterType::Triangle);
    }

    let mut quality = initial_quality.clamp(10, 100);
    let mut current_img = img;

    for _scale_step in 0..4 {
        let rgb = current_img.to_rgb8();
        let (w, h) = (rgb.width(), rgb.height());
        let mut q = quality;
        loop {
            let mut buf = Vec::new();
            let mut encoder = JpegEncoder::new_with_quality(&mut buf, q);
            encoder.encode_image(&rgb).map_err(|err| {
                ToolError::ExecutionFailed(format!("failed to encode JPEG screenshot: {err}"))
            })?;

            if buf.len() <= max_encoded_bytes {
                return Ok((buf, w, h));
            }
            if q <= 20 {
                break;
            }
            q = q.saturating_sub(15).max(20);
        }

        // If still over the byte ceiling at quality 20, scale down by 75% and retry.
        let next_w = (current_img.width() * 3 / 4).max(1);
        let next_h = (current_img.height() * 3 / 4).max(1);
        current_img = current_img.resize(next_w, next_h, FilterType::Triangle);
        quality = 50;
    }

    Err(ToolError::ExecutionFailed(format!(
        "encoded screenshot could not be reduced below {max_encoded_bytes} bytes"
    )))
}

/// On-demand, single-frame `capture_screen` tool.
pub struct CaptureScreenTool {
    config: ScreenCaptureConfig,
    capturer: Arc<dyn ScreenCapturer>,
    analyzer: Arc<dyn VisionAnalyzer>,
    on_screen_capture: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl CaptureScreenTool {
    /// Construct [`CaptureScreenTool`] with configuration, capturer, and vision analyzer.
    #[must_use]
    pub fn new(
        config: ScreenCaptureConfig,
        capturer: Arc<dyn ScreenCapturer>,
        analyzer: Arc<dyn VisionAnalyzer>,
    ) -> Self {
        Self {
            config,
            capturer,
            analyzer,
            on_screen_capture: None,
        }
    }

    /// Attach a callback invoked right before OS capture so the UI can flash an indicator.
    #[must_use]
    pub fn with_on_screen_capture(mut self, hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.on_screen_capture = Some(hook);
        self
    }

    fn parse_question(args: &Value) -> Result<String, ToolError> {
        let q = args
            .get("question")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments(
                    "missing required non-empty 'question' string".to_owned(),
                )
            })?;
        Ok(q.to_owned())
    }
}

impl ToolHandler for CaptureScreenTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "capture_screen".to_owned(),
            description: "Capture a single on-demand screenshot and answer a question about what is on screen.".to_owned(),
            parameters: json!({
                "type": "object",
                "required": ["question"],
                "properties": {
                    "question": {
                        "type": "string",
                        "description": "What to inspect or answer about the current screen"
                    }
                }
            }),
            tier: self.config.tier,
        }
    }

    fn validate_and_summarize(&self, args: &Value) -> Result<String, ToolError> {
        if !self.config.screen_capture_enabled {
            return Err(ToolError::Disabled(
                "screen capture is disabled in configuration".to_owned(),
            ));
        }
        let question = Self::parse_question(args)?;
        Ok(format!(
            "Capture screen (single frame) to answer: \"{}\"",
            sanitize_preview(&question, 60)
        ))
    }

    fn execute(&self, args: &Value, ctx: &ExecutionContext<'_>) -> Result<ToolOutput, ToolError> {
        if !self.config.screen_capture_enabled {
            return Err(ToolError::Disabled(
                "screen capture is disabled in configuration".to_owned(),
            ));
        }
        if !ctx.is_awake() {
            return Err(ToolError::NotAwake);
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let question = Self::parse_question(args)?;

        // Notify UI unmistakably BEFORE capturing the frame.
        ctx.notify_screen_capture();
        if let Some(hook) = &self.on_screen_capture {
            hook();
        }

        let raw_bytes = self
            .capturer
            .capture_frame_cancellable(&|| !ctx.is_awake() || ctx.is_cancelled())?;
        let (jpeg_bytes, width, height) = encode_capture_jpeg(
            &raw_bytes,
            self.config.max_dimension,
            self.config.jpeg_quality,
            self.config.max_encoded_bytes,
        )?;

        if !ctx.is_awake() {
            return Err(ToolError::NotAwake);
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let jpeg_b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes);
        let answer = self.analyzer.analyze(&question, &jpeg_b64, "image/jpeg")?;
        Ok(ToolOutput::success(
            answer,
            format!("Captured screen ({width}x{height}) and analyzed"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::thread;
    use std::time::Duration;

    use image::{ImageFormat, Rgb, RgbImage};

    use crate::confirm::ConfirmationHub;
    use crate::registry::ToolRegistry;

    use super::*;

    fn synthetic_png(width: u32, height: u32) -> Vec<u8> {
        let mut img = RgbImage::new(width, height);
        for (x, y, pixel) in img.enumerate_pixels_mut() {
            let r = u8::try_from(x % 256).unwrap_or(0);
            let g = u8::try_from(y % 256).unwrap_or(0);
            let b = u8::try_from((x ^ y) % 256).unwrap_or(0);
            *pixel = Rgb([r, g, b]);
        }
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .expect("encode synthetic PNG");
        bytes
    }

    struct MockCapturer {
        png: Vec<u8>,
        calls: AtomicUsize,
    }

    impl MockCapturer {
        fn new(png: Vec<u8>) -> Self {
            Self {
                png,
                calls: AtomicUsize::new(0),
            }
        }
    }

    impl ScreenCapturer for MockCapturer {
        fn capture_frame(&self) -> Result<Vec<u8>, ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.png.clone())
        }
    }

    struct MockAnalyzer {
        received: Mutex<Vec<(String, String, String)>>,
    }

    impl MockAnalyzer {
        fn new() -> Self {
            Self {
                received: Mutex::new(Vec::new()),
            }
        }
    }

    impl VisionAnalyzer for MockAnalyzer {
        fn analyze(&self, question: &str, jpeg_b64: &str, mime: &str) -> Result<String, ToolError> {
            self.received.lock().expect("lock").push((
                question.to_owned(),
                jpeg_b64.to_owned(),
                mime.to_owned(),
            ));
            Ok("Detected a compiler error on line 42.".to_owned())
        }
    }

    #[test]
    fn capture_screen_refused_when_disabled_without_touching_capturer() {
        let capturer = Arc::new(MockCapturer::new(Vec::new()));
        let analyzer = Arc::new(MockAnalyzer::new());
        let flash_count = Arc::new(AtomicUsize::new(0));
        let flash_clone = Arc::clone(&flash_count);

        let tool = CaptureScreenTool::new(
            ScreenCaptureConfig::default(), // screen_capture_enabled == false
            capturer.clone(),
            analyzer.clone(),
        )
        .with_on_screen_capture(Arc::new(move || {
            flash_clone.fetch_add(1, Ordering::SeqCst);
        }));

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(tool));

        let hub = ConfirmationHub::new();
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub);

        let err = registry
            .execute(
                "cap-disabled",
                "capture_screen",
                r#"{"question":"What is on my screen?"}"#,
                &ctx,
            )
            .expect_err("disabled capture_screen must fail");
        assert!(matches!(err, ToolError::Disabled(_)));
        assert_eq!(capturer.calls.load(Ordering::SeqCst), 0);
        assert_eq!(flash_count.load(Ordering::SeqCst), 0);
        assert!(analyzer.received.lock().expect("lock").is_empty());
        assert!(!hub.has_pending());
    }

    #[test]
    fn capture_screen_downscales_2560x1440_png_flashes_and_analyzes() {
        let png_2560 = synthetic_png(2560, 1440);
        let capturer = Arc::new(MockCapturer::new(png_2560));
        let analyzer = Arc::new(MockAnalyzer::new());
        let tool_flash = Arc::new(AtomicUsize::new(0));
        let ctx_flash = Arc::new(AtomicUsize::new(0));

        let tool_flash_clone = Arc::clone(&tool_flash);
        let config = ScreenCaptureConfig {
            screen_capture_enabled: true,
            ..ScreenCaptureConfig::default()
        };
        let tool = CaptureScreenTool::new(config, capturer.clone(), analyzer.clone())
            .with_on_screen_capture(Arc::new(move || {
                tool_flash_clone.fetch_add(1, Ordering::SeqCst);
            }));

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(tool));

        let hub = Arc::new(ConfirmationHub::new());
        let hub_bg = Arc::clone(&hub);
        let approve_t = thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(hub_bg.resolve("cap-ok", true));
        });

        let ctx_flash_clone = Arc::clone(&ctx_flash);
        let hook = move || {
            ctx_flash_clone.fetch_add(1, Ordering::SeqCst);
        };
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub)
            .with_confirm_timeout(Duration::from_secs(2))
            .with_screen_capture_hook(&hook);

        let out = registry
            .execute(
                "cap-ok",
                "capture_screen",
                r#"{"question":"What is this error on my screen?"}"#,
                &ctx,
            )
            .expect("approved screen capture succeeds");
        approve_t.join().expect("join");

        assert!(out.ok);
        assert_eq!(out.content, "Detected a compiler error on line 42.");
        assert_eq!(capturer.calls.load(Ordering::SeqCst), 1);
        assert_eq!(tool_flash.load(Ordering::SeqCst), 1);
        assert_eq!(ctx_flash.load(Ordering::SeqCst), 1);

        let calls = analyzer.received.lock().expect("lock");
        assert_eq!(calls.len(), 1);
        let (question, jpeg_b64, mime) = &calls[0];
        assert_eq!(question, "What is this error on my screen?");
        assert_eq!(mime, "image/jpeg");

        let jpeg_bytes = base64::engine::general_purpose::STANDARD
            .decode(jpeg_b64)
            .expect("valid base64");
        assert!(jpeg_bytes.len() <= DEFAULT_MAX_ENCODED_BYTES);
        assert_eq!(&jpeg_bytes[..2], &[0xFF, 0xD8]); // JPEG SOI marker

        let decoded = image::load_from_memory(&jpeg_bytes).expect("decode JPEG");
        assert_eq!(decoded.width(), 1280);
        assert_eq!(decoded.height(), 720);
    }

    #[test]
    fn temp_file_guard_cleans_up_on_success_and_error() {
        // Success scope
        let path_ok = {
            let guard = TempFileGuard::new_in_temp("softwake-test-ok", "png");
            fs::write(guard.path(), b"fake-png").expect("write temp file");
            assert!(guard.path().exists());
            guard.path().to_path_buf()
        };
        assert!(!path_ok.exists());

        // Error scope (early return via Result)
        let captured_path;
        let res: Result<(), &'static str> = {
            let guard = TempFileGuard::new_in_temp("softwake-test-err", "png");
            fs::write(guard.path(), b"fake-png").expect("write temp file");
            captured_path = guard.path().to_path_buf();
            assert!(captured_path.exists());
            Err("simulated capture error")
        };
        assert!(res.is_err());
        assert!(!captured_path.exists());
    }

    #[test]
    fn select_linux_capture_backends_respects_desktop_and_avoids_xwayland_scrot() {
        // KDE Wayland -> spectacle then portal, no X11 or grim fallthrough
        let kde = select_linux_capture_backends(Some("wayland-0"), Some(":0"), Some("KDE"));
        assert_eq!(
            kde,
            vec![LinuxCaptureBackend::Spectacle, LinuxCaptureBackend::Portal]
        );
        assert!(!kde.contains(&LinuxCaptureBackend::Scrot));
        assert!(!kde.contains(&LinuxCaptureBackend::Grim));

        let plasma =
            select_linux_capture_backends(Some("wayland-1"), Some(":0"), Some("ubuntu:PLASMA"));
        assert_eq!(
            plasma,
            vec![LinuxCaptureBackend::Spectacle, LinuxCaptureBackend::Portal]
        );

        // GNOME Wayland -> Portal ONLY (never fall back to grim, spectacle, gnome-screenshot, or X11)
        let gnome =
            select_linux_capture_backends(Some("wayland-0"), Some(":0"), Some("ubuntu:GNOME"));
        assert_eq!(gnome, vec![LinuxCaptureBackend::Portal]);

        // wlroots / Hyprland / Sway / unknown Wayland -> grim then portal
        let hypr = select_linux_capture_backends(Some("wayland-1"), Some(":0"), Some("Hyprland"));
        assert_eq!(
            hypr,
            vec![LinuxCaptureBackend::Grim, LinuxCaptureBackend::Portal]
        );

        // Pure X11 -> scrot -> maim -> import -> gnome-screenshot -> spectacle
        let x11 = select_linux_capture_backends(None, Some(":0"), Some("XFCE"));
        assert_eq!(
            x11,
            vec![
                LinuxCaptureBackend::Scrot,
                LinuxCaptureBackend::Maim,
                LinuxCaptureBackend::Import,
                LinuxCaptureBackend::GnomeScreenshot,
                LinuxCaptureBackend::Spectacle,
            ]
        );

        // Headless -> empty
        assert_eq!(select_linux_capture_backends(None, None, None), Vec::new());
    }

    #[test]
    fn build_portal_request_path_sanitizes_unique_name_and_validates_inputs() {
        assert_eq!(
            build_portal_request_path(":1.88", "softwake_1234_1").expect("valid path"),
            "/org/freedesktop/portal/desktop/request/1_88/softwake_1234_1"
        );
        assert_eq!(
            build_portal_request_path(":1.42.9", "tok_99").expect("multi-dot unique name"),
            "/org/freedesktop/portal/desktop/request/1_42_9/tok_99"
        );
        assert_eq!(
            build_portal_request_path("1.7", "tok").expect("without leading colon"),
            "/org/freedesktop/portal/desktop/request/1_7/tok"
        );

        assert!(build_portal_request_path("", "tok").is_err());
        assert!(build_portal_request_path(":", "tok").is_err());
        assert!(build_portal_request_path(":1.88", "").is_err());
        assert!(build_portal_request_path(":1/88", "tok").is_err());
        assert!(build_portal_request_path(":1.88", "bad/token").is_err());
        assert!(build_portal_request_path(":1.88", "bad-token").is_err());
    }

    #[test]
    fn parse_portal_response_handles_success_cancelled_failed_and_missing_uri() {
        let ok = parse_portal_response(
            0,
            Some("file:///home/spence/Pictures/Screenshot%20from%20Caf%C3%A9.png"),
        )
        .expect("code 0 success");
        assert_eq!(
            ok,
            PortalResponse::Success {
                uri: "file:///home/spence/Pictures/Screenshot%20from%20Caf%C3%A9.png".to_owned(),
            }
        );
        if let PortalResponse::Success { uri } = ok {
            assert_eq!(
                extract_file_uri_path(&uri),
                Some(PathBuf::from(
                    "/home/spence/Pictures/Screenshot from Café.png"
                ))
            );
        }

        // Code 0 without URI fails cleanly
        assert!(parse_portal_response(0, None).is_err());
        assert!(parse_portal_response(0, Some("   ")).is_err());

        // Code 1 -> Cancelled
        assert_eq!(
            parse_portal_response(1, None).expect("code 1 cancelled"),
            PortalResponse::Cancelled
        );

        // Code >= 2 -> Failed
        assert_eq!(
            parse_portal_response(2, None).expect("code 2 failed"),
            PortalResponse::Failed(2)
        );
        assert_eq!(
            parse_portal_response(42, None).expect("code 42 failed"),
            PortalResponse::Failed(42)
        );
    }

    #[test]
    fn extract_file_uri_path_decodes_percent_escapes_and_utf8() {
        assert_eq!(
            extract_file_uri_path("{'uri': <'file:///tmp/my%20screen%20shot.png'>}"),
            Some(PathBuf::from("/tmp/my screen shot.png"))
        );
        assert_eq!(
            extract_file_uri_path("file://localhost/tmp/caf%C3%A9%20pic.png"),
            Some(PathBuf::from("/tmp/café pic.png"))
        );
        assert_eq!(extract_file_uri_path("no uri here"), None);
    }
}
