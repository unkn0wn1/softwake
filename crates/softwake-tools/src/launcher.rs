//! Built-in cross-platform `open_app_or_url` tools (`open_url`, `launch_app`,
//! and `media_control`).
//!
//! Enforces strict URL scheme/character validation and an explicit `allowed_apps`
//! allowlist, spawning all OS commands directly without any shell wrapper.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::bin_resolve::{apply_linux_session_env, resolve_binary};
use crate::policy::{ToolError, ToolOutput, ToolSpec, ToolTier, sanitize_preview};
use crate::registry::{ExecutionContext, ToolHandler, ToolRegistry};

/// Maximum URL length accepted by [`validate_http_url`].
pub const MAX_URL_LENGTH: usize = 2048;

const fn default_media_tier() -> ToolTier {
    ToolTier::ReadOnly
}

/// One allowlisted desktop application that `launch_app` is permitted to start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedAppConfig {
    /// Human-friendly alias matched case-insensitively (e.g. `"firefox"` or `"terminal"`).
    pub alias: String,
    /// Literal executable binary path or name (never passed through a shell).
    pub binary: String,
    /// Optional fixed argv passed when launching the application.
    #[serde(default)]
    pub args: Vec<String>,
}

/// Configuration for `open_app_or_url` tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherConfig {
    /// Explicit allowlist of applications that `launch_app` may spawn.
    #[serde(default)]
    pub allowed_apps: Vec<AllowedAppConfig>,
    /// Safety tier for `media_control` (default: `read_only`).
    #[serde(default = "default_media_tier")]
    pub media_control_tier: ToolTier,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            allowed_apps: Vec::new(),
            media_control_tier: default_media_tier(),
        }
    }
}

/// Supported system media control actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaAction {
    /// Toggle play/pause on the active media player.
    PlayPause,
    /// Skip to the next track.
    Next,
    /// Go back to the previous track.
    Previous,
    /// Stop media playback.
    Stop,
    /// Increase system output volume.
    VolumeUp,
    /// Decrease system output volume.
    VolumeDown,
    /// Toggle system output mute.
    MuteToggle,
}

impl MediaAction {
    fn parse(raw: &str) -> Result<Self, ToolError> {
        match raw {
            "play_pause" => Ok(Self::PlayPause),
            "next" => Ok(Self::Next),
            "previous" => Ok(Self::Previous),
            "stop" => Ok(Self::Stop),
            "volume_up" => Ok(Self::VolumeUp),
            "volume_down" => Ok(Self::VolumeDown),
            "mute_toggle" => Ok(Self::MuteToggle),
            other => Err(ToolError::InvalidArguments(format!(
                "unsupported media_control action '{other}'"
            ))),
        }
    }

    /// Return the `snake_case` string name for this action.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PlayPause => "play_pause",
            Self::Next => "next",
            Self::Previous => "previous",
            Self::Stop => "stop",
            Self::VolumeUp => "volume_up",
            Self::VolumeDown => "volume_down",
            Self::MuteToggle => "mute_toggle",
        }
    }
}

/// Strictly validate an external URL for `open_url`.
///
/// Accepts ONLY `https://` and `http://` URLs with a non-empty host and zero
/// control characters, whitespace, backslashes, or dangerous shell metacharacters.
///
/// # Errors
///
/// Returns [`ToolError::PolicyDenied`] or [`ToolError::InvalidArguments`] if
/// the URL fails validation.
pub fn validate_http_url(url: &str) -> Result<&str, ToolError> {
    if url.is_empty() {
        return Err(ToolError::InvalidArguments(
            "URL must not be empty".to_owned(),
        ));
    }
    if url.len() > MAX_URL_LENGTH {
        return Err(ToolError::InvalidArguments(format!(
            "URL exceeds maximum length of {MAX_URL_LENGTH} bytes"
        )));
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ToolError::PolicyDenied(
            "URL must not contain whitespace or control characters".to_owned(),
        ));
    }
    if url.contains('\\') {
        return Err(ToolError::PolicyDenied(
            "URL must not contain backslashes".to_owned(),
        ));
    }
    if url
        .chars()
        .any(|c| matches!(c, '`' | '$' | ';' | '|' | '<' | '>' | '"' | '\''))
    {
        return Err(ToolError::PolicyDenied(
            "URL contains forbidden metacharacters".to_owned(),
        ));
    }

    let rest = if let Some(r) = url.strip_prefix("https://") {
        r
    } else if let Some(r) = url.strip_prefix("http://") {
        r
    } else {
        return Err(ToolError::PolicyDenied(
            "only http:// and https:// URLs are permitted".to_owned(),
        ));
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.starts_with('@') || authority.starts_with(':') {
        return Err(ToolError::InvalidArguments(
            "URL must include a valid host".to_owned(),
        ));
    }

    Ok(url)
}

/// Mockable OS launcher backend boundary.
pub trait LauncherBackend: Send + Sync {
    /// Open a pre-validated `http://` or `https://` URL in the user's browser.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::ExecutionFailed`] if spawning the OS opener fails.
    fn open_url(&self, url: &str) -> Result<(), ToolError>;

    /// Spawn an allowlisted application detached (`Stdio::null()`).
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::ExecutionFailed`] if spawning fails.
    fn launch_app(&self, binary: &str, args: &[String]) -> Result<(), ToolError>;

    /// Execute a fixed media/volume control action.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::ExecutionFailed`] if the OS media utility fails.
    fn media_control(&self, action: MediaAction) -> Result<String, ToolError>;
}

/// Production cross-platform [`LauncherBackend`] (zero shell wrappers, zero user interpolation).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsLauncher;

/// Outcome of executing a media or launcher OS utility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MediaCmdOutcome {
    Success,
    NotFound,
    NonZero { code: i32, stderr: String },
    SpawnError(String),
}

/// Format an actionable error message for a failed media control command.
///
/// Clearly distinguishes a truly absent binary (`NotFound`) from `playerctl`'s
/// `"No players found"` runtime exit and generic non-zero exits.
#[must_use]
pub(crate) fn format_media_cmd_error(program: &str, outcome: &MediaCmdOutcome) -> String {
    match outcome {
        MediaCmdOutcome::Success => String::new(),
        MediaCmdOutcome::NotFound => {
            if program == "playerctl" {
                "playerctl: not found (install playerctl)".to_owned()
            } else {
                format!("{program}: not found")
            }
        }
        MediaCmdOutcome::NonZero { code, stderr } => {
            if program == "playerctl" && stderr.to_ascii_lowercase().contains("no players found") {
                "no active MPRIS media player found (start a music/video player or browser media tab with MPRIS enabled)".to_owned()
            } else {
                let detail = sanitize_preview(stderr, 160);
                if detail.is_empty() {
                    format!("'{program}' exited with {code}")
                } else {
                    format!("'{program}' exited with {code}: {detail}")
                }
            }
        }
        MediaCmdOutcome::SpawnError(err) => format!("failed to run '{program}': {err}"),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn spawn_detached(binary: &str, args: &[&str]) -> Result<(), ToolError> {
    let resolved = resolve_binary(binary).unwrap_or_else(|| PathBuf::from(binary));
    let mut cmd = Command::new(&resolved);
    apply_linux_session_env(&mut cmd);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|err| ToolError::ExecutionFailed(format!("failed to spawn '{binary}': {err}")))
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn run_status_cmd(binary: &str, args: &[&str]) -> MediaCmdOutcome {
    let Some(resolved) = resolve_binary(binary) else {
        return MediaCmdOutcome::NotFound;
    };
    let mut cmd = Command::new(&resolved);
    apply_linux_session_env(&mut cmd);
    match cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(out) if out.status.success() => MediaCmdOutcome::Success,
        Ok(out) => MediaCmdOutcome::NonZero {
            code: out.status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => MediaCmdOutcome::NotFound,
        Err(err) => MediaCmdOutcome::SpawnError(err.to_string()),
    }
}

impl LauncherBackend for OsLauncher {
    fn open_url(&self, url: &str) -> Result<(), ToolError> {
        let valid = validate_http_url(url)?;

        #[cfg(target_os = "linux")]
        {
            spawn_detached("xdg-open", &[valid])
        }

        #[cfg(target_os = "macos")]
        {
            spawn_detached("open", &[valid])
        }

        #[cfg(target_os = "windows")]
        {
            spawn_detached("rundll32", &["url.dll,FileProtocolHandler", valid])
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = valid;
            Err(ToolError::ExecutionFailed(
                "open_url is not supported on this platform".to_owned(),
            ))
        }
    }

    fn launch_app(&self, binary: &str, args: &[String]) -> Result<(), ToolError> {
        if binary.trim().is_empty() {
            return Err(ToolError::ExecutionFailed(
                "configured application binary is empty".to_owned(),
            ));
        }
        let resolved = resolve_binary(binary).unwrap_or_else(|| PathBuf::from(binary));
        let mut cmd = Command::new(&resolved);
        apply_linux_session_env(&mut cmd);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|err| {
                ToolError::ExecutionFailed(format!("failed to launch '{binary}': {err}"))
            })
    }

    fn media_control(&self, action: MediaAction) -> Result<String, ToolError> {
        #[cfg(target_os = "linux")]
        {
            media_control_linux(action)
        }

        #[cfg(target_os = "macos")]
        {
            media_control_macos(action)
        }

        #[cfg(target_os = "windows")]
        {
            media_control_windows(action)
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = action;
            Err(ToolError::ExecutionFailed(
                "media_control is not supported on this platform".to_owned(),
            ))
        }
    }
}

#[cfg(target_os = "linux")]
fn media_control_linux(action: MediaAction) -> Result<String, ToolError> {
    let candidates: &[(&str, &[&str])] = match action {
        MediaAction::PlayPause => &[("playerctl", &["play-pause"])],
        MediaAction::Next => &[("playerctl", &["next"])],
        MediaAction::Previous => &[("playerctl", &["previous"])],
        MediaAction::Stop => &[("playerctl", &["stop"])],
        MediaAction::VolumeUp => &[
            ("wpctl", &["set-volume", "@DEFAULT_AUDIO_SINK@", "5%+"]),
            ("pactl", &["set-sink-volume", "@DEFAULT_SINK@", "+5%"]),
        ],
        MediaAction::VolumeDown => &[
            ("wpctl", &["set-volume", "@DEFAULT_AUDIO_SINK@", "5%-"]),
            ("pactl", &["set-sink-volume", "@DEFAULT_SINK@", "-5%"]),
        ],
        MediaAction::MuteToggle => &[
            ("wpctl", &["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"]),
            ("pactl", &["set-sink-mute", "@DEFAULT_SINK@", "toggle"]),
        ],
    };
    let mut errors = Vec::new();
    for (prog, args) in candidates {
        match run_status_cmd(prog, args) {
            MediaCmdOutcome::Success => {
                return Ok(format!("Executed media action {}", action.as_str()));
            }
            other => errors.push(format_media_cmd_error(prog, &other)),
        }
    }
    Err(ToolError::ExecutionFailed(format!(
        "media_control '{}' failed: {}",
        action.as_str(),
        errors.join("; ")
    )))
}

#[cfg(target_os = "macos")]
fn media_control_macos(action: MediaAction) -> Result<String, ToolError> {
    let script: &str = match action {
        MediaAction::PlayPause => "tell application \"Music\" to playpause",
        MediaAction::Next => "tell application \"Music\" to next track",
        MediaAction::Previous => "tell application \"Music\" to previous track",
        MediaAction::Stop => "tell application \"Music\" to stop",
        MediaAction::VolumeUp => {
            "set volume output volume ((output volume of (get volume settings)) + 5)"
        }
        MediaAction::VolumeDown => {
            "set volume output volume ((output volume of (get volume settings)) - 5)"
        }
        MediaAction::MuteToggle => {
            "set volume output muted (not (output muted of (get volume settings)))"
        }
    };
    match run_status_cmd("osascript", &["-e", script]) {
        MediaCmdOutcome::Success => Ok(format!("Executed media action {}", action.as_str())),
        MediaCmdOutcome::NotFound => Err(ToolError::ExecutionFailed(
            "osascript not found on macOS".to_owned(),
        )),
        other => Err(ToolError::ExecutionFailed(format_media_cmd_error(
            "osascript",
            &other,
        ))),
    }
}

#[cfg(target_os = "windows")]
fn media_control_windows(action: MediaAction) -> Result<String, ToolError> {
    let script: &str = match action {
        MediaAction::PlayPause => "(New-Object -ComObject WScript.Shell).SendKeys([char]179)",
        MediaAction::Next => "(New-Object -ComObject WScript.Shell).SendKeys([char]176)",
        MediaAction::Previous => "(New-Object -ComObject WScript.Shell).SendKeys([char]177)",
        MediaAction::Stop => "(New-Object -ComObject WScript.Shell).SendKeys([char]178)",
        MediaAction::VolumeUp => "(New-Object -ComObject WScript.Shell).SendKeys([char]175)",
        MediaAction::VolumeDown => "(New-Object -ComObject WScript.Shell).SendKeys([char]174)",
        MediaAction::MuteToggle => "(New-Object -ComObject WScript.Shell).SendKeys([char]173)",
    };
    match run_status_cmd(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", script],
    ) {
        MediaCmdOutcome::Success => Ok(format!("Executed media action {}", action.as_str())),
        MediaCmdOutcome::NotFound => Err(ToolError::ExecutionFailed(
            "powershell not found on Windows".to_owned(),
        )),
        other => Err(ToolError::ExecutionFailed(format_media_cmd_error(
            "powershell",
            &other,
        ))),
    }
}

/// Tier 2 (`ConfirmRequired`) tool opening a validated `http://` or `https://` URL.
pub struct OpenUrlTool {
    backend: Arc<dyn LauncherBackend>,
}

impl OpenUrlTool {
    /// Construct [`OpenUrlTool`] backed by `backend`.
    #[must_use]
    pub fn new(backend: Arc<dyn LauncherBackend>) -> Self {
        Self { backend }
    }
}

impl ToolHandler for OpenUrlTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "open_url".to_owned(),
            description:
                "Open an http:// or https:// URL in the default browser (requires confirmation)."
                    .to_owned(),
            parameters: json!({
                "type": "object",
                "required": ["url"],
                "properties": {
                    "url": { "type": "string", "description": "Valid http:// or https:// URL" }
                }
            }),
            tier: ToolTier::ConfirmRequired,
        }
    }

    fn validate_and_summarize(&self, args: &Value) -> Result<String, ToolError> {
        let raw = args.get("url").and_then(Value::as_str).ok_or_else(|| {
            ToolError::InvalidArguments("missing required 'url' string".to_owned())
        })?;
        let url = validate_http_url(raw)?;
        Ok(format!("Open URL {}", sanitize_preview(url, 80)))
    }

    fn execute(&self, args: &Value, ctx: &ExecutionContext<'_>) -> Result<ToolOutput, ToolError> {
        if !ctx.is_awake() {
            return Err(ToolError::NotAwake);
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let raw = args.get("url").and_then(Value::as_str).ok_or_else(|| {
            ToolError::InvalidArguments("missing required 'url' string".to_owned())
        })?;
        let url = validate_http_url(raw)?;
        self.backend.open_url(url)?;
        Ok(ToolOutput::success(
            format!("Opened {url}"),
            format!("Opened URL {}", sanitize_preview(url, 80)),
        ))
    }
}

/// Tier 2 (`ConfirmRequired`) tool launching an explicitly allowlisted application.
pub struct LaunchAppTool {
    allowed_apps: Vec<AllowedAppConfig>,
    backend: Arc<dyn LauncherBackend>,
}

impl LaunchAppTool {
    /// Construct [`LaunchAppTool`] with an explicit `allowed_apps` list and `backend`.
    #[must_use]
    pub fn new(allowed_apps: Vec<AllowedAppConfig>, backend: Arc<dyn LauncherBackend>) -> Self {
        Self {
            allowed_apps,
            backend,
        }
    }

    fn resolve_app(&self, args: &Value) -> Result<&AllowedAppConfig, ToolError> {
        let requested = args
            .get("app")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing required non-empty 'app' string".to_owned())
            })?;

        if requested.chars().any(char::is_control) {
            return Err(ToolError::PolicyDenied(
                "application name contains control characters".to_owned(),
            ));
        }

        self.allowed_apps
            .iter()
            .find(|entry| entry.alias.eq_ignore_ascii_case(requested))
            .ok_or_else(|| {
                ToolError::PolicyDenied(format!(
                    "application '{}' is not in allowed_apps",
                    sanitize_preview(requested, 40)
                ))
            })
    }
}

impl ToolHandler for LaunchAppTool {
    fn spec(&self) -> ToolSpec {
        let aliases: Vec<&str> = self.allowed_apps.iter().map(|a| a.alias.as_str()).collect();
        let app_schema = if aliases.is_empty() {
            json!({
                "type": "string",
                "description": "Allowlisted application alias (none currently configured)"
            })
        } else {
            json!({
                "type": "string",
                "description": "Allowlisted application alias",
                "enum": aliases
            })
        };
        ToolSpec {
            name: "launch_app".to_owned(),
            description:
                "Launch an explicitly allowlisted desktop application (requires confirmation)."
                    .to_owned(),
            parameters: json!({
                "type": "object",
                "required": ["app"],
                "properties": {
                    "app": app_schema
                }
            }),
            tier: ToolTier::ConfirmRequired,
        }
    }

    fn validate_and_summarize(&self, args: &Value) -> Result<String, ToolError> {
        let entry = self.resolve_app(args)?;
        Ok(format!("Launch application '{}'", entry.alias))
    }

    fn execute(&self, args: &Value, ctx: &ExecutionContext<'_>) -> Result<ToolOutput, ToolError> {
        if !ctx.is_awake() {
            return Err(ToolError::NotAwake);
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let entry = self.resolve_app(args)?;
        self.backend.launch_app(&entry.binary, &entry.args)?;
        Ok(ToolOutput::success(
            format!("Launched {}", entry.alias),
            format!("Launched application '{}'", entry.alias),
        ))
    }
}

/// Configurable (default Tier 1 `ReadOnly`) tool for playback and volume control.
pub struct MediaControlTool {
    tier: ToolTier,
    backend: Arc<dyn LauncherBackend>,
}

impl MediaControlTool {
    /// Construct [`MediaControlTool`] with configurable safety `tier` and `backend`.
    #[must_use]
    pub fn new(tier: ToolTier, backend: Arc<dyn LauncherBackend>) -> Self {
        Self { tier, backend }
    }
}

impl ToolHandler for MediaControlTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "media_control".to_owned(),
            description: "Control local media playback or system output volume.".to_owned(),
            parameters: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "play_pause",
                            "next",
                            "previous",
                            "stop",
                            "volume_up",
                            "volume_down",
                            "mute_toggle"
                        ]
                    }
                }
            }),
            tier: self.tier,
        }
    }

    fn validate_and_summarize(&self, args: &Value) -> Result<String, ToolError> {
        let raw = args.get("action").and_then(Value::as_str).ok_or_else(|| {
            ToolError::InvalidArguments("missing required 'action' string".to_owned())
        })?;
        let action = MediaAction::parse(raw)?;
        Ok(format!("Media control: {}", action.as_str()))
    }

    fn execute(&self, args: &Value, ctx: &ExecutionContext<'_>) -> Result<ToolOutput, ToolError> {
        if !ctx.is_awake() {
            return Err(ToolError::NotAwake);
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let raw = args.get("action").and_then(Value::as_str).ok_or_else(|| {
            ToolError::InvalidArguments("missing required 'action' string".to_owned())
        })?;
        let action = MediaAction::parse(raw)?;
        let msg = self.backend.media_control(action)?;
        Ok(ToolOutput::success(
            msg,
            format!("Media action '{}' completed", action.as_str()),
        ))
    }
}

/// Register `open_url`, `launch_app`, and `media_control` into `registry`.
pub fn register_launcher_tools(
    registry: &mut ToolRegistry,
    config: LauncherConfig,
    backend: Arc<dyn LauncherBackend>,
) {
    registry.register(Arc::new(OpenUrlTool::new(Arc::clone(&backend))));
    registry.register(Arc::new(LaunchAppTool::new(
        config.allowed_apps,
        Arc::clone(&backend),
    )));
    registry.register(Arc::new(MediaControlTool::new(
        config.media_control_tier,
        backend,
    )));
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::thread;
    use std::time::Duration;

    use crate::confirm::ConfirmationHub;

    use super::*;

    struct MockLauncher {
        urls: Mutex<Vec<String>>,
        apps: Mutex<Vec<(String, Vec<String>)>>,
        media: Mutex<Vec<MediaAction>>,
    }

    impl MockLauncher {
        fn new() -> Self {
            Self {
                urls: Mutex::new(Vec::new()),
                apps: Mutex::new(Vec::new()),
                media: Mutex::new(Vec::new()),
            }
        }
    }

    impl LauncherBackend for MockLauncher {
        fn open_url(&self, url: &str) -> Result<(), ToolError> {
            self.urls.lock().expect("lock").push(url.to_owned());
            Ok(())
        }

        fn launch_app(&self, binary: &str, args: &[String]) -> Result<(), ToolError> {
            self.apps
                .lock()
                .expect("lock")
                .push((binary.to_owned(), args.to_vec()));
            Ok(())
        }

        fn media_control(&self, action: MediaAction) -> Result<String, ToolError> {
            self.media.lock().expect("lock").push(action);
            Ok(format!("ok:{}", action.as_str()))
        }
    }

    #[test]
    fn open_url_strict_allowlist_accepts_https_and_rejects_dangerous_inputs() {
        assert!(validate_http_url("https://example.com").is_ok());
        assert!(validate_http_url("https://example.com/docs?q=softwake&v=2#top").is_ok());
        assert!(validate_http_url("http://localhost:3000/status").is_ok());

        for bad in [
            "",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "cmd:calc.exe",
            "https://example.com/has space",
            "https://example.com/has\nnewline",
            "https://example.com\\evil",
            "https://example.com/$(whoami)",
            "https://example.com/`id`",
            "https://example.com/;rm",
            "https://example.com/|cat",
            "https://",
        ] {
            assert!(
                validate_http_url(bad).is_err(),
                "expected URL rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn launch_app_spec_omits_empty_enum_and_includes_non_empty_enum() {
        let backend = Arc::new(MockLauncher::new());

        let empty_spec = LaunchAppTool::new(vec![], backend.clone()).spec();
        let empty_app_prop = &empty_spec.parameters["properties"]["app"];
        assert!(empty_app_prop.get("enum").is_none());
        assert_eq!(
            empty_app_prop["description"],
            "Allowlisted application alias (none currently configured)"
        );

        let configured_spec = LaunchAppTool::new(
            vec![AllowedAppConfig {
                alias: "Firefox".to_owned(),
                binary: "/usr/bin/firefox".to_owned(),
                args: vec![],
            }],
            backend,
        )
        .spec();
        let configured_app_prop = &configured_spec.parameters["properties"]["app"];
        assert_eq!(configured_app_prop["enum"], json!(["Firefox"]));
        assert_eq!(
            configured_app_prop["description"],
            "Allowlisted application alias"
        );
    }

    #[test]
    fn launch_app_enforces_case_insensitive_allowlist_only() {
        let backend = Arc::new(MockLauncher::new());
        let config = LauncherConfig {
            allowed_apps: vec![AllowedAppConfig {
                alias: "Firefox".to_owned(),
                binary: "/usr/bin/firefox".to_owned(),
                args: vec!["--new-window".to_owned()],
            }],
            media_control_tier: ToolTier::ReadOnly,
        };

        let mut registry = ToolRegistry::new();
        register_launcher_tools(&mut registry, config, backend.clone());

        let hub = Arc::new(ConfirmationHub::new());
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub)
            .with_confirm_timeout(Duration::from_secs(2));

        // Unallowlisted binaries / injection strings fail closed BEFORE confirmation.
        for bad_app in ["/bin/sh", "sh -c id", "firefox; rm -rf /", "calculator"] {
            let payload = json!({ "app": bad_app }).to_string();
            let err = registry
                .execute("bad-app", "launch_app", &payload, &ctx)
                .expect_err("unallowlisted app must be denied");
            assert!(matches!(err, ToolError::PolicyDenied(_)));
            assert!(!hub.has_pending());
        }

        // Case-insensitive match succeeds after approval.
        let hub_bg = Arc::clone(&hub);
        let t = thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(hub_bg.resolve("app-ok", true));
        });
        let out = registry
            .execute("app-ok", "launch_app", r#"{"app":"firefox"}"#, &ctx)
            .expect("approved allowlisted app launches");
        t.join().expect("join");
        assert!(out.ok);
        assert_eq!(
            *backend.apps.lock().expect("lock"),
            vec![(
                "/usr/bin/firefox".to_owned(),
                vec!["--new-window".to_owned()]
            )]
        );
    }

    #[test]
    fn media_control_validates_actions_and_runs_tier1() {
        let backend = Arc::new(MockLauncher::new());
        let mut registry = ToolRegistry::new();
        register_launcher_tools(&mut registry, LauncherConfig::default(), backend.clone());

        let hub = ConfirmationHub::new();
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub);

        let out = registry
            .execute("m1", "media_control", r#"{"action":"play_pause"}"#, &ctx)
            .expect("play_pause succeeds");
        assert!(out.ok);
        assert_eq!(out.content, "ok:play_pause");
        assert_eq!(
            *backend.media.lock().expect("lock"),
            vec![MediaAction::PlayPause]
        );

        let err = registry
            .execute("m2", "media_control", r#"{"action":"reboot"}"#, &ctx)
            .expect_err("unknown media action fails");
        assert!(matches!(err, ToolError::InvalidArguments(_)));
    }

    #[test]
    fn media_control_distinguishes_not_found_no_players_and_generic_stderr() {
        let missing = format_media_cmd_error("playerctl", &MediaCmdOutcome::NotFound);
        assert_eq!(missing, "playerctl: not found (install playerctl)");

        let other_missing = format_media_cmd_error("wpctl", &MediaCmdOutcome::NotFound);
        assert_eq!(other_missing, "wpctl: not found");

        let no_players = format_media_cmd_error(
            "playerctl",
            &MediaCmdOutcome::NonZero {
                code: 1,
                stderr: "No players found\n".to_owned(),
            },
        );
        assert_eq!(
            no_players,
            "no active MPRIS media player found (start a music/video player or browser media tab with MPRIS enabled)"
        );

        let generic = format_media_cmd_error(
            "playerctl",
            &MediaCmdOutcome::NonZero {
                code: 1,
                stderr: "Connection to D-Bus refused\n".to_owned(),
            },
        );
        assert_eq!(
            generic,
            "'playerctl' exited with 1: Connection to D-Bus refused"
        );
    }
}
