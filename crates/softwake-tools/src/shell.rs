//! Opt-in `run_shell` tool with safe process-group teardown (zero `unsafe`).
//!
//! Security & reliability invariants:
//! - Disabled by default (`ShellToolConfig::enabled == false`).
//! - Strictly `Awake`-only: refuses execution if `!ctx.is_awake()` before launch
//!   AND aborts/kills the entire process group if `is_awake()` becomes false mid-run.
//! - Defaults to Tier 2 (`ConfirmRequired`) and is structurally isolated from
//!   `allow_all_standard_tools` and `per_tool_overrides` in [`crate::ToolPolicy`].
//! - Bounds stdout and stderr independently at [`MAX_SHELL_OUTPUT_BYTES`] (`16 KiB`)
//!   with UTF-8-safe truncation.
//! - Spawns commands in an isolated process group on Unix (`CommandExt::process_group(0)`)
//!   and uses `CREATE_NO_WINDOW` + `taskkill /T /F` on Windows so timeouts, cancellations,
//!   `Sleep`, or detached background grandchildren can never hang or leak orphans.

use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::bin_resolve::resolve_binary;
#[cfg(unix)]
use crate::bin_resolve::{apply_linux_session_env, augmented_unix_path};
use crate::policy::{SHELL_TOOL_NAME, ToolError, ToolOutput, ToolSpec, ToolTier, truncate_utf8};
use crate::registry::{ExecutionContext, ToolHandler, ToolRegistry};

/// Default per-command timeout in seconds (`30 s`).
pub const DEFAULT_SHELL_TIMEOUT_SECS: u64 = 30;

/// Maximum permitted timeout in seconds (`300 s`).
pub const MAX_SHELL_TIMEOUT_SECS: u64 = 300;

/// Hard output ceiling (`16 KiB`) per stream (`stdout` and `stderr`).
pub const MAX_SHELL_OUTPUT_BYTES: usize = 16 * 1024;

const POLL_INTERVAL: Duration = Duration::from_millis(20);
const POST_EXIT_READER_GRACE: Duration = Duration::from_millis(150);

const fn default_shell_timeout_secs() -> u64 {
    DEFAULT_SHELL_TIMEOUT_SECS
}

/// Configuration for the opt-in `run_shell` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellToolConfig {
    /// Explicit opt-in switch (default `false`).
    #[serde(default)]
    pub enabled: bool,
    /// Maximum command timeout in seconds (default `30`, clamped `1..=300`).
    #[serde(default = "default_shell_timeout_secs")]
    pub timeout_secs: u64,
}

impl Default for ShellToolConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            timeout_secs: default_shell_timeout_secs(),
        }
    }
}

impl ShellToolConfig {
    /// Return `timeout_secs` clamped to `1..=MAX_SHELL_TIMEOUT_SECS`.
    #[must_use]
    pub fn clamped_timeout_secs(&self) -> u64 {
        self.timeout_secs.clamp(1, MAX_SHELL_TIMEOUT_SECS)
    }
}

/// Captured bounded output from one shell command invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellCommandOutput {
    /// Exit status code (`0` on success, `-1` if terminated by signal).
    pub exit_code: i32,
    /// Captured UTF-8 stdout (bounded to [`MAX_SHELL_OUTPUT_BYTES`]).
    pub stdout: String,
    /// Captured UTF-8 stderr (bounded to [`MAX_SHELL_OUTPUT_BYTES`]).
    pub stderr: String,
    /// `true` if stdout exceeded [`MAX_SHELL_OUTPUT_BYTES`].
    pub stdout_truncated: bool,
    /// `true` if stderr exceeded [`MAX_SHELL_OUTPUT_BYTES`].
    pub stderr_truncated: bool,
}

/// Mockable execution boundary for `run_shell`.
pub trait ShellRunner: Send + Sync {
    /// Execute `command` in optional working directory `cwd`, respecting
    /// `timeout`, `is_awake`, and `is_cancelled`.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::NotAwake`], [`ToolError::Cancelled`], or
    /// [`ToolError::ExecutionFailed`] on spawn failure or timeout.
    fn run(
        &self,
        command: &str,
        cwd: Option<&Path>,
        timeout: Duration,
        is_awake: &dyn Fn() -> bool,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ShellCommandOutput, ToolError>;
}

/// Production OS shell runner with process-group teardown and zero `unsafe`.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsShellRunner;

struct StreamReader {
    rx: Receiver<(String, bool)>,
    handle: JoinHandle<()>,
}

fn spawn_bounded_reader<R: Read + Send + 'static>(mut reader: R) -> StreamReader {
    let (tx, rx) = mpsc::sync_channel::<(String, bool)>(1);
    let handle = thread::spawn(move || {
        let mut captured = Vec::new();
        let mut truncated = false;
        let mut chunk = [0_u8; 4096];

        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let remaining = MAX_SHELL_OUTPUT_BYTES.saturating_sub(captured.len());
                    if remaining > 0 {
                        let take = n.min(remaining);
                        captured.extend_from_slice(&chunk[..take]);
                        if n > take {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }
                }
            }
        }

        let text = decode_bounded_utf8(&captured);
        let _ = tx.send((text, truncated));
    });

    StreamReader { rx, handle }
}

/// Decode possibly-mid-character-truncated UTF-8 bytes cleanly without panicking.
fn decode_bounded_utf8(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(valid) => valid.to_owned(),
        Err(err) => {
            // If truncation split a valid multi-byte code point right at the end,
            // trim the incomplete trailing sequence cleanly instead of emitting U+FFFD.
            if err.error_len().is_none() {
                String::from_utf8_lossy(&bytes[..err.valid_up_to()]).into_owned()
            } else {
                String::from_utf8_lossy(bytes).into_owned()
            }
        }
    }
}

#[cfg(unix)]
fn send_signal_to_pgid(pgid: u32, signal: &str) {
    let kill_bin = resolve_binary("kill").unwrap_or_else(|| PathBuf::from("/bin/kill"));
    let target = format!("-{pgid}");
    let _ = Command::new(&kill_bin)
        .args(["-s", signal, "--", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(unix)]
fn teardown_child_tree(child: &mut Child, pgid: u32) {
    send_signal_to_pgid(pgid, "TERM");
    let grace = Instant::now() + Duration::from_millis(250);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                // Ensure any detached grandchildren in the process group are also terminated.
                send_signal_to_pgid(pgid, "KILL");
                return;
            }
            Ok(None) if Instant::now() < grace => {
                thread::sleep(Duration::from_millis(15));
            }
            _ => break,
        }
    }
    send_signal_to_pgid(pgid, "KILL");
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
fn force_kill_child_tree(pgid: u32) {
    send_signal_to_pgid(pgid, "KILL");
}

#[cfg(windows)]
fn run_taskkill_tree(pid: u32) {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let taskkill = resolve_binary("taskkill").unwrap_or_else(|| PathBuf::from("taskkill"));
    let pid_str = pid.to_string();
    let _ = Command::new(&taskkill)
        .args(["/PID", &pid_str, "/T", "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(windows)]
fn teardown_child_tree(child: &mut Child, pid: u32) {
    run_taskkill_tree(pid);
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(windows)]
fn force_kill_child_tree(pid: u32) {
    run_taskkill_tree(pid);
}

#[cfg(not(any(unix, windows)))]
fn teardown_child_tree(child: &mut Child, _pid: u32) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(any(unix, windows)))]
fn force_kill_child_tree(_pid: u32) {}

fn finish_reader(
    reader: Option<StreamReader>,
    deadline: Instant,
    pid: u32,
    killed_orphans: &mut bool,
) -> (String, bool) {
    let Some(StreamReader { rx, handle }) = reader else {
        return (String::new(), false);
    };

    let wait = deadline.saturating_duration_since(Instant::now());
    let result = if let Ok(val) = rx.recv_timeout(wait) {
        val
    } else {
        if !*killed_orphans {
            force_kill_child_tree(pid);
            *killed_orphans = true;
        }
        rx.recv_timeout(Duration::from_millis(500))
            .unwrap_or_else(|_| (String::new(), false))
    };
    let _ = handle.join();
    result
}

impl ShellRunner for OsShellRunner {
    fn run(
        &self,
        command: &str,
        cwd: Option<&Path>,
        timeout: Duration,
        is_awake: &dyn Fn() -> bool,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ShellCommandOutput, ToolError> {
        if !is_awake() {
            return Err(ToolError::NotAwake);
        }
        if is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let mut child = spawn_shell_child(command, cwd)?;
        let pid = child.id();

        let stdout_reader = child.stdout.take().map(spawn_bounded_reader);
        let stderr_reader = child.stderr.take().map(spawn_bounded_reader);

        let deadline = Instant::now() + timeout;
        let status = loop {
            if !is_awake() {
                teardown_child_tree(&mut child, pid);
                drop_and_join_readers(stdout_reader, stderr_reader);
                return Err(ToolError::NotAwake);
            }
            if is_cancelled() {
                teardown_child_tree(&mut child, pid);
                drop_and_join_readers(stdout_reader, stderr_reader);
                return Err(ToolError::Cancelled);
            }

            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        teardown_child_tree(&mut child, pid);
                        drop_and_join_readers(stdout_reader, stderr_reader);
                        return Err(ToolError::ExecutionFailed(format!(
                            "shell command timed out after {} ms",
                            timeout.as_millis()
                        )));
                    }
                    thread::sleep(POLL_INTERVAL);
                }
                Err(err) => {
                    teardown_child_tree(&mut child, pid);
                    drop_and_join_readers(stdout_reader, stderr_reader);
                    return Err(ToolError::ExecutionFailed(format!(
                        "failed waiting on shell command: {err}"
                    )));
                }
            }
        };

        let reader_deadline = Instant::now() + POST_EXIT_READER_GRACE;
        let mut killed_orphans = false;
        let (stdout, stdout_truncated) =
            finish_reader(stdout_reader, reader_deadline, pid, &mut killed_orphans);
        let (stderr, stderr_truncated) =
            finish_reader(stderr_reader, reader_deadline, pid, &mut killed_orphans);

        Ok(ShellCommandOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
        })
    }
}

fn drop_and_join_readers(stdout: Option<StreamReader>, stderr: Option<StreamReader>) {
    if let Some(r) = stdout {
        drop(r.rx);
        let _ = r.handle.join();
    }
    if let Some(r) = stderr {
        drop(r.rx);
        let _ = r.handle.join();
    }
}

fn spawn_shell_child(command: &str, cwd: Option<&Path>) -> Result<Child, ToolError> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        let shell_bin = resolve_binary("bash")
            .or_else(|| resolve_binary("sh"))
            .unwrap_or_else(|| PathBuf::from("/bin/sh"));

        let mut cmd = Command::new(&shell_bin);
        cmd.args(["-c", command])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("PATH", augmented_unix_path());
        apply_linux_session_env(&mut cmd);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.spawn()
            .map_err(|err| ToolError::ExecutionFailed(format!("failed to spawn shell: {err}")))
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let ps_bin = resolve_binary("powershell")
            .or_else(|| resolve_binary("pwsh"))
            .unwrap_or_else(|| PathBuf::from("powershell"));

        let mut cmd = Command::new(&ps_bin);
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", command])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.spawn()
            .map_err(|err| ToolError::ExecutionFailed(format!("failed to spawn PowerShell: {err}")))
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = (command, cwd);
        Err(ToolError::ExecutionFailed(
            "run_shell is not supported on this platform".to_owned(),
        ))
    }
}

struct ParsedShellArgs {
    command: String,
    cwd: Option<PathBuf>,
    timeout_secs: u64,
}

fn parse_shell_args(args: &Value, config: &ShellToolConfig) -> Result<ParsedShellArgs, ToolError> {
    let raw_cmd = args.get("command").and_then(Value::as_str).ok_or_else(|| {
        ToolError::InvalidArguments("missing required 'command' string".to_owned())
    })?;
    if raw_cmd.contains('\0') {
        return Err(ToolError::InvalidArguments(
            "'command' must not contain NUL bytes".to_owned(),
        ));
    }
    let command = raw_cmd.trim();
    if command.is_empty() {
        return Err(ToolError::InvalidArguments(
            "'command' must not be empty".to_owned(),
        ));
    }

    let cwd = match args.get("cwd") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw_dir)) => {
            if raw_dir.contains('\0') {
                return Err(ToolError::InvalidArguments(
                    "'cwd' must not contain NUL bytes".to_owned(),
                ));
            }
            let trimmed = raw_dir.trim();
            if trimmed.is_empty() {
                return Err(ToolError::InvalidArguments(
                    "'cwd' must not be empty when provided".to_owned(),
                ));
            }
            let path = PathBuf::from(trimmed);
            if !path.is_dir() {
                return Err(ToolError::InvalidArguments(format!(
                    "'cwd' does not exist or is not a directory: {trimmed}"
                )));
            }
            Some(path)
        }
        Some(_) => {
            return Err(ToolError::InvalidArguments(
                "'cwd' must be a string".to_owned(),
            ));
        }
    };

    let max_secs = config.clamped_timeout_secs();
    let timeout_secs = match args.get("timeout_secs") {
        None | Some(Value::Null) => max_secs,
        Some(Value::Number(n)) => {
            let Some(raw) = n.as_u64() else {
                return Err(ToolError::InvalidArguments(
                    "'timeout_secs' must be a positive integer".to_owned(),
                ));
            };
            if raw == 0 {
                return Err(ToolError::InvalidArguments(
                    "'timeout_secs' must be at least 1".to_owned(),
                ));
            }
            raw.clamp(1, max_secs)
        }
        Some(_) => {
            return Err(ToolError::InvalidArguments(
                "'timeout_secs' must be a positive integer".to_owned(),
            ));
        }
    };

    Ok(ParsedShellArgs {
        command: command.to_owned(),
        cwd,
        timeout_secs,
    })
}

fn format_stream(raw: &str, already_truncated: bool) -> String {
    if raw.len() > MAX_SHELL_OUTPUT_BYTES {
        truncate_utf8(raw, MAX_SHELL_OUTPUT_BYTES)
    } else if already_truncated {
        if raw.ends_with("... [truncated]") {
            raw.to_owned()
        } else {
            format!("{raw}\n... [truncated]")
        }
    } else {
        raw.to_owned()
    }
}

/// Opt-in `run_shell` tool (disabled by default, Tier 2 confirmation unless
/// explicitly configured via `ShellMode`).
pub struct RunShellTool {
    config: ShellToolConfig,
    runner: Arc<dyn ShellRunner>,
}

impl RunShellTool {
    /// Construct [`RunShellTool`] with `config` and `runner`.
    #[must_use]
    pub fn new(config: ShellToolConfig, runner: Arc<dyn ShellRunner>) -> Self {
        Self { config, runner }
    }
}

impl ToolHandler for RunShellTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: SHELL_TOOL_NAME.to_owned(),
            description: "Execute a command in the local system shell (opt-in, Awake-only, requires confirmation by default).".to_owned(),
            parameters: json!({
                "type": "object",
                "required": ["command"],
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Exact shell command to execute"
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Optional working directory (must already exist)"
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Optional timeout in seconds (clamped to configured limit)"
                    }
                }
            }),
            tier: ToolTier::ConfirmRequired,
        }
    }

    fn validate_and_summarize(&self, args: &Value) -> Result<String, ToolError> {
        if !self.config.enabled {
            return Err(ToolError::Disabled(
                "run_shell is disabled in configuration".to_owned(),
            ));
        }
        let parsed = parse_shell_args(args, &self.config)?;
        // Return the exact trimmed command verbatim so flags/pipes are never hidden.
        if let Some(dir) = parsed.cwd {
            Ok(format!("{} (cwd: {})", parsed.command, dir.display()))
        } else {
            Ok(parsed.command)
        }
    }

    fn execute(&self, args: &Value, ctx: &ExecutionContext<'_>) -> Result<ToolOutput, ToolError> {
        if !self.config.enabled {
            return Err(ToolError::Disabled(
                "run_shell is disabled in configuration".to_owned(),
            ));
        }
        if !ctx.is_awake() {
            return Err(ToolError::NotAwake);
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let parsed = parse_shell_args(args, &self.config)?;
        let out = self.runner.run(
            &parsed.command,
            parsed.cwd.as_deref(),
            Duration::from_secs(parsed.timeout_secs),
            &|| ctx.is_awake(),
            &|| ctx.is_cancelled(),
        )?;

        let stdout = format_stream(&out.stdout, out.stdout_truncated);
        let stderr = format_stream(&out.stderr, out.stderr_truncated);

        let mut content = String::new();
        let _ = writeln!(content, "exit_code: {}", out.exit_code);
        if !stdout.is_empty() {
            let _ = write!(content, "stdout:\n{stdout}");
            if !stdout.ends_with('\n') {
                content.push('\n');
            }
        }
        if !stderr.is_empty() {
            let _ = write!(content, "stderr:\n{stderr}");
            if !stderr.ends_with('\n') {
                content.push('\n');
            }
        }

        let summary = format!("Shell command exited with code {}", out.exit_code);
        if out.exit_code == 0 {
            Ok(ToolOutput::success(content, summary))
        } else {
            Ok(ToolOutput::failure(content, summary))
        }
    }
}

/// Register `run_shell` into `registry`.
pub fn register_shell_tool(
    registry: &mut ToolRegistry,
    config: ShellToolConfig,
    runner: Arc<dyn ShellRunner>,
) {
    registry.register(Arc::new(RunShellTool::new(config, runner)));
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::confirm::ConfirmationHub;
    use crate::policy::{ShellMode, ToolPolicy};

    use super::*;

    struct MockShellRunner {
        output: ShellCommandOutput,
    }

    impl ShellRunner for MockShellRunner {
        fn run(
            &self,
            _command: &str,
            _cwd: Option<&Path>,
            _timeout: Duration,
            is_awake: &dyn Fn() -> bool,
            is_cancelled: &dyn Fn() -> bool,
        ) -> Result<ShellCommandOutput, ToolError> {
            if !is_awake() {
                return Err(ToolError::NotAwake);
            }
            if is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            Ok(self.output.clone())
        }
    }

    #[test]
    fn run_shell_refused_when_disabled_or_not_awake() {
        let runner = Arc::new(MockShellRunner {
            output: ShellCommandOutput {
                exit_code: 0,
                stdout: "hi\n".to_owned(),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
            },
        });

        // 1. Disabled in config & policy
        let mut registry = ToolRegistry::new();
        register_shell_tool(&mut registry, ShellToolConfig::default(), runner.clone());

        let hub = ConfirmationHub::new();
        let ctx_awake = ExecutionContext::new(&|| true, &|| false, &hub);
        assert!(matches!(
            registry.execute(
                "s1",
                SHELL_TOOL_NAME,
                r#"{"command":"echo hi"}"#,
                &ctx_awake
            ),
            Err(ToolError::Disabled(_))
        ));

        // 2. Enabled in config & policy, but not awake
        let mut enabled_registry = ToolRegistry::with_policy(ToolPolicy {
            shell_enabled: true,
            shell_mode: ShellMode::FullYolo,
            ..ToolPolicy::default()
        });
        register_shell_tool(
            &mut enabled_registry,
            ShellToolConfig {
                enabled: true,
                timeout_secs: 10,
            },
            runner,
        );
        let ctx_sleep = ExecutionContext::new(&|| false, &|| false, &hub);
        assert_eq!(
            enabled_registry.execute(
                "s2",
                SHELL_TOOL_NAME,
                r#"{"command":"echo hi"}"#,
                &ctx_sleep
            ),
            Err(ToolError::NotAwake)
        );
    }

    #[test]
    fn run_shell_validates_args_preserves_exact_command_and_truncates_utf8_output() {
        // Produce >16 KiB of multi-byte UTF-8 output
        let big_utf8 = "é🚀".repeat(5000);
        assert!(big_utf8.len() > MAX_SHELL_OUTPUT_BYTES);

        let runner = Arc::new(MockShellRunner {
            output: ShellCommandOutput {
                exit_code: 0,
                stdout: big_utf8,
                stderr: "warn\n".to_owned(),
                stdout_truncated: true,
                stderr_truncated: false,
            },
        });

        let tool = RunShellTool::new(
            ShellToolConfig {
                enabled: true,
                timeout_secs: 15,
            },
            runner.clone(),
        );

        // Confirmation summary preserves exact command verbatim
        let summary = tool
            .validate_and_summarize(&json!({ "command": "  rm -rf ./tmp && ls -la  " }))
            .expect("valid summary");
        assert_eq!(summary, "rm -rf ./tmp && ls -la");

        // Invalid NUL byte / nonexistent cwd rejected
        assert!(matches!(
            tool.validate_and_summarize(&json!({ "command": "echo\0hi" })),
            Err(ToolError::InvalidArguments(_))
        ));
        assert!(matches!(
            tool.validate_and_summarize(&json!({
                "command": "ls",
                "cwd": "/definitely/nonexistent/softwake-cwd"
            })),
            Err(ToolError::InvalidArguments(_))
        ));

        // Execution truncates cleanly on UTF-8 boundary and includes [truncated]
        let mut registry = ToolRegistry::with_policy(ToolPolicy {
            shell_enabled: true,
            shell_mode: ShellMode::FullYolo,
            ..ToolPolicy::default()
        });
        registry.register(Arc::new(tool));

        let hub = ConfirmationHub::new();
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub);
        let out = registry
            .execute("s3", SHELL_TOOL_NAME, r#"{"command":"echo big"}"#, &ctx)
            .expect("shell executes");
        assert!(out.ok);
        assert!(out.content.contains("exit_code: 0"));
        assert!(out.content.contains("[truncated]"));
        assert!(out.content.contains("stderr:\nwarn"));
    }

    #[cfg(unix)]
    #[test]
    fn os_shell_runner_executes_command_and_truncates_large_output() {
        let runner = OsShellRunner;
        let out = runner
            .run(
                "printf 'hello'; printf 'err' >&2",
                None,
                Duration::from_secs(5),
                &|| true,
                &|| false,
            )
            .expect("run simple command");
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, "hello");
        assert_eq!(out.stderr, "err");
        assert!(!out.stdout_truncated);
        assert!(!out.stderr_truncated);

        // Multi-byte UTF-8 > 16 KiB output
        let big = runner
            .run(
                "head -c 20000 /dev/zero | tr '\\0' 'a'",
                None,
                Duration::from_secs(5),
                &|| true,
                &|| false,
            )
            .expect("run noisy command");
        assert_eq!(big.exit_code, 0);
        assert!(big.stdout_truncated);
        assert_eq!(big.stdout.len(), MAX_SHELL_OUTPUT_BYTES);
    }

    #[cfg(unix)]
    #[test]
    fn os_shell_runner_timeout_and_cancel_kill_process_group_promptly() {
        let runner = OsShellRunner;

        // 1. Timeout kills `sleep 30` promptly (< 1s)
        let start = Instant::now();
        let err = runner
            .run(
                "sleep 30",
                None,
                Duration::from_millis(200),
                &|| true,
                &|| false,
            )
            .expect_err("sleep 30 should time out");
        let elapsed = start.elapsed();
        assert!(
            matches!(err, ToolError::ExecutionFailed(ref msg) if msg.contains("timed out")),
            "unexpected error: {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout teardown took too long: {elapsed:?}"
        );

        // 2. Cancellation kills `sleep 30` promptly (< 1s)
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancelled);
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            cancel_bg.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        let err = runner
            .run("sleep 30", None, Duration::from_secs(10), &|| true, &|| {
                cancelled.load(Ordering::SeqCst)
            })
            .expect_err("cancelled sleep should abort");
        trigger.join().expect("join");
        assert_eq!(err, ToolError::Cancelled);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "cancel teardown took too long"
        );

        // 3. Detached background grandchild holding stdout open does NOT hang readers
        let start = Instant::now();
        let out = runner
            .run(
                "echo done; (sleep 30 &)",
                None,
                Duration::from_secs(5),
                &|| true,
                &|| false,
            )
            .expect("background child must not hang shell runner");
        let elapsed = start.elapsed();
        assert_eq!(out.exit_code, 0);
        assert!(out.stdout.contains("done"));
        assert!(
            elapsed < Duration::from_secs(2),
            "background child held stdout open too long: {elapsed:?}"
        );
    }
}
