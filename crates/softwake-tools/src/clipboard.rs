//! Built-in cross-platform `clipboard_helper` tools (`clipboard_read` Tier 1
//! and `clipboard_write` Tier 2).
//!
//! Uses direct OS utilities (`wl-paste`/`wl-copy`, `xclip`/`xsel`, `pbpaste`/`pbcopy`,
//! or fixed-constant PowerShell stdin/stdout pipelines on Windows) with zero extra
//! crates and zero shell interpolation.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[cfg(target_os = "linux")]
use crate::bin_resolve::resolve_linux_wayland_display;
use crate::bin_resolve::{apply_linux_session_env, resolve_binary};
use crate::policy::{ToolError, ToolOutput, ToolSpec, ToolTier, sanitize_preview, truncate_utf8};
use crate::registry::{ExecutionContext, ToolHandler, ToolRegistry};

/// Hard payload cap (`64 KiB`) for clipboard reads and writes.
pub const MAX_CLIPBOARD_BYTES: usize = 64 * 1024;

/// Maximum time to wait for an OS clipboard utility before aborting.
const CLIPBOARD_CMD_TIMEOUT: Duration = Duration::from_secs(5);

/// Mockable clipboard backend boundary.
pub trait ClipboardBackend: Send + Sync {
    /// Read current clipboard text.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::ExecutionFailed`] if the OS clipboard cannot be read.
    fn read(&self) -> Result<String, ToolError>;

    /// Write `text` to the OS clipboard.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::ExecutionFailed`] if the OS clipboard cannot be updated.
    fn write(&self, text: &str) -> Result<(), ToolError>;
}

/// Production cross-platform OS clipboard backend (zero extra crates, zero `sh -c`).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsClipboard;

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
enum ExecAttempt {
    Success(String),
    NotFound,
    Failed(String),
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn run_clipboard_cmd(program: &str, args: &[&str], stdin_text: Option<&str>) -> ExecAttempt {
    let Some(resolved) = resolve_binary(program) else {
        return ExecAttempt::NotFound;
    };

    // On Linux writers (wl-copy / xclip), forked clipboard daemons inherit open pipes;
    // keep both stdout and stderr null so joining reader threads can never hang.
    let suppress_stderr = stdin_text.is_some() && cfg!(target_os = "linux");

    let mut cmd = Command::new(&resolved);
    apply_linux_session_env(&mut cmd);
    cmd.args(args)
        .stdin(if stdin_text.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(if stdin_text.is_some() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stderr(if suppress_stderr {
            Stdio::null()
        } else {
            Stdio::piped()
        });

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return ExecAttempt::NotFound,
        Err(err) => return ExecAttempt::Failed(format!("failed to spawn '{program}': {err}")),
    };

    let stdin_handle = child.stdin.take().map(|mut stdin| {
        let payload = stdin_text.unwrap_or_default().as_bytes().to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&payload);
            drop(stdin);
        })
    });

    let stdout_handle = child.stdout.take().map(|mut stdout| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout
                .by_ref()
                .take((MAX_CLIPBOARD_BYTES + 1) as u64)
                .read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    });

    let stderr_handle = if suppress_stderr {
        None
    } else {
        child.stderr.take().map(|mut stderr| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stderr.by_ref().take(4096).read_to_end(&mut buf);
                String::from_utf8_lossy(&buf).into_owned()
            })
        })
    };

    let deadline = Instant::now() + CLIPBOARD_CMD_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return ExecAttempt::Failed(format!("'{program}' timed out"));
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return ExecAttempt::Failed(format!("failed waiting on '{program}': {err}"));
            }
        }
    };

    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if status.success() {
        ExecAttempt::Success(stdout)
    } else {
        ExecAttempt::Failed(format!(
            "'{program}' exited with {}: {}",
            status.code().unwrap_or(-1),
            sanitize_preview(&stderr, 160)
        ))
    }
}

#[cfg(target_os = "linux")]
fn linux_candidates(is_write: bool) -> Vec<(&'static str, &'static [&'static str])> {
    let wayland = resolve_linux_wayland_display().is_some();
    let mut list: Vec<(&'static str, &'static [&'static str])> = Vec::new();
    if is_write {
        if wayland {
            list.push(("wl-copy", &[]));
        }
        list.push(("xclip", &["-selection", "clipboard", "-i"]));
        list.push(("xsel", &["--clipboard", "--input"]));
    } else {
        if wayland {
            list.push(("wl-paste", &["--no-newline"]));
        }
        list.push(("xclip", &["-selection", "clipboard", "-o"]));
        list.push(("xsel", &["--clipboard", "--output"]));
    }
    list
}

#[cfg(target_os = "windows")]
const WINDOWS_CLIPBOARD_READ_PS: &str =
    "[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false); Get-Clipboard -Raw";

#[cfg(target_os = "windows")]
const WINDOWS_CLIPBOARD_WRITE_PS: &str = "[Console]::InputEncoding = [Text.UTF8Encoding]::new($false); [Console]::In.ReadToEnd() | Set-Clipboard";

impl ClipboardBackend for OsClipboard {
    fn read(&self) -> Result<String, ToolError> {
        #[cfg(target_os = "linux")]
        {
            let mut errors = Vec::new();
            for (prog, args) in linux_candidates(false) {
                match run_clipboard_cmd(prog, args, None) {
                    ExecAttempt::Success(out) => return Ok(out),
                    ExecAttempt::NotFound => errors.push(format!("{prog}: not found")),
                    ExecAttempt::Failed(msg) => errors.push(msg),
                }
            }
            Err(ToolError::ExecutionFailed(format!(
                "clipboard read failed (tried Linux Wayland/X11 tools): {}",
                errors.join("; ")
            )))
        }

        #[cfg(target_os = "macos")]
        {
            match run_clipboard_cmd("pbpaste", &[], None) {
                ExecAttempt::Success(out) => Ok(out),
                ExecAttempt::NotFound => Err(ToolError::ExecutionFailed(
                    "pbpaste not found on macOS".to_owned(),
                )),
                ExecAttempt::Failed(msg) => Err(ToolError::ExecutionFailed(msg)),
            }
        }

        #[cfg(target_os = "windows")]
        {
            match run_clipboard_cmd(
                "powershell",
                &[
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    WINDOWS_CLIPBOARD_READ_PS,
                ],
                None,
            ) {
                ExecAttempt::Success(out) => Ok(out),
                ExecAttempt::NotFound => Err(ToolError::ExecutionFailed(
                    "powershell not found on Windows".to_owned(),
                )),
                ExecAttempt::Failed(msg) => Err(ToolError::ExecutionFailed(msg)),
            }
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            Err(ToolError::ExecutionFailed(
                "clipboard read is not supported on this platform".to_owned(),
            ))
        }
    }

    fn write(&self, text: &str) -> Result<(), ToolError> {
        #[cfg(target_os = "linux")]
        {
            let mut errors = Vec::new();
            for (prog, args) in linux_candidates(true) {
                match run_clipboard_cmd(prog, args, Some(text)) {
                    ExecAttempt::Success(_) => return Ok(()),
                    ExecAttempt::NotFound => errors.push(format!("{prog}: not found")),
                    ExecAttempt::Failed(msg) => errors.push(msg),
                }
            }
            Err(ToolError::ExecutionFailed(format!(
                "clipboard write failed (tried Linux Wayland/X11 tools): {}",
                errors.join("; ")
            )))
        }

        #[cfg(target_os = "macos")]
        {
            match run_clipboard_cmd("pbcopy", &[], Some(text)) {
                ExecAttempt::Success(_) => Ok(()),
                ExecAttempt::NotFound => Err(ToolError::ExecutionFailed(
                    "pbcopy not found on macOS".to_owned(),
                )),
                ExecAttempt::Failed(msg) => Err(ToolError::ExecutionFailed(msg)),
            }
        }

        #[cfg(target_os = "windows")]
        {
            match run_clipboard_cmd(
                "powershell",
                &[
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    WINDOWS_CLIPBOARD_WRITE_PS,
                ],
                Some(text),
            ) {
                ExecAttempt::Success(_) => Ok(()),
                ExecAttempt::NotFound => Err(ToolError::ExecutionFailed(
                    "powershell not found on Windows".to_owned(),
                )),
                ExecAttempt::Failed(msg) => Err(ToolError::ExecutionFailed(msg)),
            }
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = text;
            Err(ToolError::ExecutionFailed(
                "clipboard write is not supported on this platform".to_owned(),
            ))
        }
    }
}

/// Tier 1 (`ReadOnly`) tool reading the system clipboard (capped at `64 KiB`).
pub struct ClipboardReadTool {
    backend: Arc<dyn ClipboardBackend>,
}

impl ClipboardReadTool {
    /// Construct [`ClipboardReadTool`] backed by `backend`.
    #[must_use]
    pub fn new(backend: Arc<dyn ClipboardBackend>) -> Self {
        Self { backend }
    }
}

impl ToolHandler for ClipboardReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "clipboard_read".to_owned(),
            description:
                "Read the current plain-text contents of the system clipboard (up to 64 KiB)."
                    .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {}
            }),
            tier: ToolTier::ReadOnly,
        }
    }

    fn validate_and_summarize(&self, _args: &Value) -> Result<String, ToolError> {
        Ok("Read system clipboard".to_owned())
    }

    fn execute(&self, _args: &Value, ctx: &ExecutionContext<'_>) -> Result<ToolOutput, ToolError> {
        if !ctx.is_awake() {
            return Err(ToolError::NotAwake);
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let raw = self.backend.read()?;
        let bounded = truncate_utf8(&raw, MAX_CLIPBOARD_BYTES);
        let char_count = bounded.chars().count();
        Ok(ToolOutput::success(
            bounded,
            format!("Read {char_count} characters from clipboard"),
        ))
    }
}

/// Tier 2 (`ConfirmRequired`) tool writing text to the system clipboard (capped at `64 KiB`).
pub struct ClipboardWriteTool {
    backend: Arc<dyn ClipboardBackend>,
}

impl ClipboardWriteTool {
    /// Construct [`ClipboardWriteTool`] backed by `backend`.
    #[must_use]
    pub fn new(backend: Arc<dyn ClipboardBackend>) -> Self {
        Self { backend }
    }
}

fn parse_write_text(args: &Value) -> Result<&str, ToolError> {
    let text = args
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidArguments("missing required 'text' string".to_owned()))?;
    if text.len() > MAX_CLIPBOARD_BYTES {
        return Err(ToolError::InvalidArguments(format!(
            "clipboard text exceeds maximum size of {MAX_CLIPBOARD_BYTES} bytes"
        )));
    }
    Ok(text)
}

impl ToolHandler for ClipboardWriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "clipboard_write".to_owned(),
            description:
                "Write plain text to the system clipboard (up to 64 KiB, requires confirmation)."
                    .to_owned(),
            parameters: json!({
                "type": "object",
                "required": ["text"],
                "properties": {
                    "text": { "type": "string", "description": "UTF-8 text to copy to the clipboard" }
                }
            }),
            tier: ToolTier::ConfirmRequired,
        }
    }

    fn validate_and_summarize(&self, args: &Value) -> Result<String, ToolError> {
        let text = parse_write_text(args)?;
        let char_count = text.chars().count();
        let preview = sanitize_preview(text, 60);
        Ok(format!(
            "Copy {char_count} characters to clipboard: \"{preview}\""
        ))
    }

    fn execute(&self, args: &Value, ctx: &ExecutionContext<'_>) -> Result<ToolOutput, ToolError> {
        if !ctx.is_awake() {
            return Err(ToolError::NotAwake);
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let text = parse_write_text(args)?;
        self.backend.write(text)?;
        let char_count = text.chars().count();
        Ok(ToolOutput::success(
            format!("Copied {char_count} characters to clipboard."),
            format!("Copied {char_count} characters to clipboard"),
        ))
    }
}

/// Register `clipboard_read` and `clipboard_write` into `registry`.
pub fn register_clipboard_tools(registry: &mut ToolRegistry, backend: Arc<dyn ClipboardBackend>) {
    registry.register(Arc::new(ClipboardReadTool::new(Arc::clone(&backend))));
    registry.register(Arc::new(ClipboardWriteTool::new(backend)));
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::thread;

    use crate::confirm::ConfirmationHub;

    use super::*;

    struct MemoryClipboard {
        value: Mutex<String>,
    }

    impl MemoryClipboard {
        fn new(initial: &str) -> Self {
            Self {
                value: Mutex::new(initial.to_owned()),
            }
        }
    }

    impl ClipboardBackend for MemoryClipboard {
        fn read(&self) -> Result<String, ToolError> {
            Ok(self.value.lock().expect("lock").clone())
        }

        fn write(&self, text: &str) -> Result<(), ToolError> {
            *self.value.lock().expect("lock") = text.to_owned();
            Ok(())
        }
    }

    #[test]
    fn clipboard_read_tier1_and_caps_at_64kib() {
        let oversized = "a".repeat(MAX_CLIPBOARD_BYTES + 1024);
        let backend = Arc::new(MemoryClipboard::new(&oversized));
        let mut registry = ToolRegistry::new();
        register_clipboard_tools(&mut registry, backend);

        let hub = ConfirmationHub::new();
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub);

        let out = registry
            .execute("r1", "clipboard_read", "{}", &ctx)
            .expect("tier 1 read succeeds without confirmation");
        assert!(out.ok);
        assert!(out.content.len() <= MAX_CLIPBOARD_BYTES);
        assert!(out.content.ends_with("... [truncated]"));
    }

    #[test]
    fn clipboard_write_requires_confirmation_and_enforces_64kib_cap() {
        let backend = Arc::new(MemoryClipboard::new("initial"));
        let mut registry = ToolRegistry::new();
        register_clipboard_tools(&mut registry, backend.clone());

        let hub = Arc::new(ConfirmationHub::new());
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub)
            .with_confirm_timeout(Duration::from_secs(2));

        // Oversized write fails validation before requesting confirmation.
        let too_big = json!({ "text": "x".repeat(MAX_CLIPBOARD_BYTES + 1) }).to_string();
        let err = registry
            .execute("w-big", "clipboard_write", &too_big, &ctx)
            .expect_err("oversized write rejected");
        assert!(matches!(err, ToolError::InvalidArguments(_)));
        assert!(!hub.has_pending());
        assert_eq!(backend.read().expect("read"), "initial");

        // Denied write does not mutate clipboard.
        let hub_bg = Arc::clone(&hub);
        let deny_t = thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(5));
            }
            let snap = hub_bg.pending_snapshot().expect("snapshot");
            assert!(snap.summary.contains("11 characters"));
            assert!(snap.summary.contains("hello world"));
            assert!(hub_bg.resolve("w-deny", false));
        });
        assert_eq!(
            registry.execute(
                "w-deny",
                "clipboard_write",
                r#"{"text":"hello world"}"#,
                &ctx
            ),
            Err(ToolError::ConfirmationDenied)
        );
        deny_t.join().expect("join");
        assert_eq!(backend.read().expect("read"), "initial");

        // Approved write updates clipboard.
        let hub_bg = Arc::clone(&hub);
        let approve_t = thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(hub_bg.resolve("w-ok", true));
        });
        let out = registry
            .execute("w-ok", "clipboard_write", r#"{"text":"hello world"}"#, &ctx)
            .expect("approved write succeeds");
        approve_t.join().expect("join");
        assert!(out.ok);
        assert_eq!(backend.read().expect("read"), "hello world");
    }
}
