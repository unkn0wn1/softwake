//! Built-in `orca_bridge` tools (`orca_status` Tier 1 and `orca_send_message` Tier 2).
//!
//! All `orca` CLI invocations run via `std::process::Command::new(bin).args(...)`
//! with message bodies piped via `--body-file -` on stdin — zero shell execution.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::bin_resolve::{apply_linux_session_env, resolve_binary};
use crate::policy::{ToolError, ToolOutput, ToolSpec, ToolTier, sanitize_preview, truncate_utf8};
use crate::registry::{ExecutionContext, ToolHandler, ToolRegistry};

/// Maximum `limit` allowed on `orca_status` list actions.
pub const MAX_ORCA_LIST_LIMIT: u64 = 25;

/// Default timeout for a single `orca` CLI invocation.
pub const DEFAULT_ORCA_CMD_TIMEOUT: Duration = Duration::from_secs(20);

/// Default `wait_for_reply` timeout in seconds.
pub const DEFAULT_REPLY_WAIT_SECS: u64 = 30;

/// Maximum `wait_for_reply` timeout in seconds.
pub const MAX_REPLY_WAIT_SECS: u64 = 90;

/// Default polling interval when waiting for a bot reply in the Orca inbox.
pub const DEFAULT_REPLY_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Maximum stdout bytes captured from an `orca` CLI command.
pub const MAX_ORCA_OUTPUT_BYTES: usize = 32 * 1024;

/// Configuration for the built-in Orca CLI bridge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrcaBridgeConfig {
    /// Whether Orca bridge tools are enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Explicit path or binary name for the `orca` CLI (falls back to `ORCA_CLI_COMMAND`, then `"orca"`).
    #[serde(default)]
    pub binary: Option<String>,
    /// Optional saved Orca environment selector passed as `--environment <env>`
    /// (never passed on `environment list` and never when `--on <server>` is set).
    #[serde(default)]
    pub environment: Option<String>,
}

impl OrcaBridgeConfig {
    /// Resolve the `orca` CLI executable name (`binary` -> `ORCA_CLI_COMMAND` -> `"orca"`).
    #[must_use]
    pub fn resolve_binary(&self) -> String {
        if let Some(bin) = &self.binary {
            let trimmed = bin.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        if let Ok(env_bin) = std::env::var("ORCA_CLI_COMMAND") {
            let trimmed = env_bin.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        "orca".to_owned()
    }

    fn resolved_environment(&self) -> Option<&str> {
        self.environment
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

/// Captured output from one `orca` subprocess invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrcaCommandOutput {
    /// Process exit code (`0` on success).
    pub exit_code: i32,
    /// Captured UTF-8 stdout.
    pub stdout: String,
    /// Captured UTF-8 stderr.
    pub stderr: String,
}

/// Mockable subprocess execution boundary for `orca_bridge`.
pub trait OrcaCommandRunner: Send + Sync {
    /// Run `binary` with literal `args` and optional `stdin_data`, bounded by `timeout`.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::ExecutionFailed`] if spawning fails or the command times out.
    fn run(
        &self,
        binary: &str,
        args: &[String],
        stdin_data: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<OrcaCommandOutput, ToolError>;
}

/// Production [`OrcaCommandRunner`] backed by `std::process::Command` with piped stdio
/// and bounded timeout (zero shell execution).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsOrcaRunner;

impl OrcaCommandRunner for OsOrcaRunner {
    fn run(
        &self,
        binary: &str,
        args: &[String],
        stdin_data: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<OrcaCommandOutput, ToolError> {
        let resolved = resolve_binary(binary).unwrap_or_else(|| PathBuf::from(binary));
        let mut cmd = Command::new(&resolved);
        apply_linux_session_env(&mut cmd);
        let mut child = cmd
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| {
                ToolError::ExecutionFailed(format!("failed to spawn '{binary}': {err}"))
            })?;

        let stdin_writer = child.stdin.take().map(|mut stdin| {
            let bytes = stdin_data.map(<[u8]>::to_vec);
            thread::spawn(move || {
                if let Some(payload) = bytes {
                    let _ = stdin.write_all(&payload);
                }
                drop(stdin);
            })
        });

        let stdout_reader = child.stdout.take().map(|mut stdout| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stdout
                    .by_ref()
                    .take((MAX_ORCA_OUTPUT_BYTES + 1) as u64)
                    .read_to_end(&mut buf);
                String::from_utf8_lossy(&buf).into_owned()
            })
        });

        let stderr_reader = child.stderr.take().map(|mut stderr| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stderr
                    .by_ref()
                    .take((MAX_ORCA_OUTPUT_BYTES + 1) as u64)
                    .read_to_end(&mut buf);
                String::from_utf8_lossy(&buf).into_owned()
            })
        });

        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(ToolError::ExecutionFailed(format!(
                            "orca command timed out after {} ms",
                            timeout.as_millis()
                        )));
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ToolError::ExecutionFailed(format!(
                        "failed waiting on '{binary}': {err}"
                    )));
                }
            }
        };

        if let Some(h) = stdin_writer {
            let _ = h.join();
        }
        let stdout = stdout_reader
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let stderr = stderr_reader
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        Ok(OrcaCommandOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout,
            stderr,
        })
    }
}

fn validate_single_token(field: &str, value: &str) -> Result<String, ToolError> {
    if value.is_empty() {
        return Err(ToolError::InvalidArguments(format!(
            "'{field}' must not be empty"
        )));
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ToolError::InvalidArguments(format!(
            "'{field}' must not contain whitespace or control characters"
        )));
    }
    if value.starts_with('-') {
        return Err(ToolError::InvalidArguments(format!(
            "'{field}' must not start with '-'"
        )));
    }
    Ok(value.to_owned())
}

fn validate_single_line_text(field: &str, value: &str) -> Result<String, ToolError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ToolError::InvalidArguments(format!(
            "'{field}' must not be empty"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ToolError::InvalidArguments(format!(
            "'{field}' must not contain control characters"
        )));
    }
    Ok(trimmed.to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrcaStatusAction {
    Status,
    ListBots,
    ListItems,
    ShowItem,
    ListInbox,
    ListEnvironments,
}

impl OrcaStatusAction {
    fn parse(raw: &str) -> Result<Self, ToolError> {
        match raw {
            "status" => Ok(Self::Status),
            "list_bots" => Ok(Self::ListBots),
            "list_items" => Ok(Self::ListItems),
            "show_item" => Ok(Self::ShowItem),
            "list_inbox" => Ok(Self::ListInbox),
            "list_environments" => Ok(Self::ListEnvironments),
            other => Err(ToolError::InvalidArguments(format!(
                "unsupported orca_status action '{other}'"
            ))),
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::ListBots => "list_bots",
            Self::ListItems => "list_items",
            Self::ShowItem => "show_item",
            Self::ListInbox => "list_inbox",
            Self::ListEnvironments => "list_environments",
        }
    }
}

struct ParsedStatusArgs {
    action: OrcaStatusAction,
    bot: Option<String>,
    item_id: Option<String>,
    limit: Option<u64>,
}

fn parse_status_args(args: &Value) -> Result<ParsedStatusArgs, ToolError> {
    let action_str = args.get("action").and_then(Value::as_str).ok_or_else(|| {
        ToolError::InvalidArguments("missing required 'action' string".to_owned())
    })?;
    let action = OrcaStatusAction::parse(action_str)?;

    let bot = match args.get("bot") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(validate_single_token("bot", s)?),
        Some(_) => {
            return Err(ToolError::InvalidArguments(
                "'bot' must be a string".to_owned(),
            ));
        }
    };

    let item_id = match args.get("item_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(validate_single_token("item_id", s)?),
        Some(Value::Number(n)) => Some(validate_single_token("item_id", &n.to_string())?),
        Some(_) => {
            return Err(ToolError::InvalidArguments(
                "'item_id' must be a string or integer".to_owned(),
            ));
        }
    };

    if action == OrcaStatusAction::ShowItem && item_id.is_none() {
        return Err(ToolError::InvalidArguments(
            "'item_id' is required for action 'show_item'".to_owned(),
        ));
    }

    let limit = match args.get("limit") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => {
            let val = n.as_u64().ok_or_else(|| {
                ToolError::InvalidArguments("'limit' must be a positive integer".to_owned())
            })?;
            if val == 0 {
                return Err(ToolError::InvalidArguments(
                    "'limit' must be at least 1".to_owned(),
                ));
            }
            Some(val.min(MAX_ORCA_LIST_LIMIT))
        }
        Some(_) => {
            return Err(ToolError::InvalidArguments(
                "'limit' must be a positive integer".to_owned(),
            ));
        }
    };

    Ok(ParsedStatusArgs {
        action,
        bot,
        item_id,
        limit,
    })
}

/// Tier 1 (`ReadOnly`) tool exposing read-only Orca runtime, bot, item, inbox,
/// and environment inspection.
pub struct OrcaStatusTool {
    config: OrcaBridgeConfig,
    runner: Arc<dyn OrcaCommandRunner>,
    cmd_timeout: Duration,
}

impl OrcaStatusTool {
    /// Construct [`OrcaStatusTool`] with the given configuration and runner.
    #[must_use]
    pub fn new(config: OrcaBridgeConfig, runner: Arc<dyn OrcaCommandRunner>) -> Self {
        Self {
            config,
            runner,
            cmd_timeout: DEFAULT_ORCA_CMD_TIMEOUT,
        }
    }

    /// Override the per-command timeout.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.cmd_timeout = timeout;
        self
    }

    fn build_argv(&self, parsed: &ParsedStatusArgs) -> Vec<String> {
        let mut argv: Vec<String> = match parsed.action {
            OrcaStatusAction::Status => vec!["status".to_owned()],
            OrcaStatusAction::ListBots => vec!["bot".to_owned(), "list".to_owned()],
            OrcaStatusAction::ListItems => {
                let mut v = vec!["bot".to_owned(), "item".to_owned(), "list".to_owned()];
                if let Some(bot) = &parsed.bot {
                    v.push("--bot".to_owned());
                    v.push(bot.clone());
                }
                if let Some(limit) = parsed.limit {
                    v.push("--limit".to_owned());
                    v.push(limit.to_string());
                }
                v
            }
            OrcaStatusAction::ShowItem => {
                let mut v = vec!["bot".to_owned(), "item".to_owned(), "show".to_owned()];
                if let Some(id) = &parsed.item_id {
                    v.push(id.clone());
                }
                v
            }
            OrcaStatusAction::ListInbox => {
                let mut v = vec!["orchestration".to_owned(), "inbox".to_owned()];
                if let Some(limit) = parsed.limit {
                    v.push("--limit".to_owned());
                    v.push(limit.to_string());
                }
                v
            }
            OrcaStatusAction::ListEnvironments => {
                vec!["environment".to_owned(), "list".to_owned()]
            }
        };

        // Pass --environment EXCEPT never on `environment list`.
        if parsed.action != OrcaStatusAction::ListEnvironments
            && let Some(env) = self.config.resolved_environment()
        {
            argv.push("--environment".to_owned());
            argv.push(env.to_owned());
        }

        argv.push("--json".to_owned());
        argv
    }
}

impl ToolHandler for OrcaStatusTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "orca_status".to_owned(),
            description: "Inspect Orca status, bots, items, orchestration inbox, or environments (read-only).".to_owned(),
            parameters: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "status",
                            "list_bots",
                            "list_items",
                            "show_item",
                            "list_inbox",
                            "list_environments"
                        ]
                    },
                    "bot": { "type": "string" },
                    "item_id": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 25 }
                }
            }),
            tier: ToolTier::ReadOnly,
        }
    }

    fn validate_and_summarize(&self, args: &Value) -> Result<String, ToolError> {
        if !self.config.enabled {
            return Err(ToolError::Disabled(
                "orca_bridge is disabled in configuration".to_owned(),
            ));
        }
        let parsed = parse_status_args(args)?;
        Ok(format!("Query Orca ({})", parsed.action.as_str()))
    }

    fn execute(&self, args: &Value, ctx: &ExecutionContext<'_>) -> Result<ToolOutput, ToolError> {
        if !self.config.enabled {
            return Err(ToolError::Disabled(
                "orca_bridge is disabled in configuration".to_owned(),
            ));
        }
        if !ctx.is_awake() {
            return Err(ToolError::NotAwake);
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let parsed = parse_status_args(args)?;
        let cmd_args = self.build_argv(&parsed);
        let binary = self.config.resolve_binary();
        let output = self
            .runner
            .run(&binary, &cmd_args, None, self.cmd_timeout)?;
        if output.exit_code != 0 {
            let detail = if output.stderr.trim().is_empty() {
                output.stdout.trim()
            } else {
                output.stderr.trim()
            };
            return Err(ToolError::ExecutionFailed(format!(
                "orca {} exited with status {}: {}",
                parsed.action.as_str(),
                output.exit_code,
                sanitize_preview(detail, 240)
            )));
        }

        let bounded = truncate_utf8(output.stdout.trim(), MAX_ORCA_OUTPUT_BYTES);
        Ok(ToolOutput::success(
            bounded,
            format!("Orca {} succeeded", parsed.action.as_str()),
        ))
    }
}

struct ParsedSendArgs {
    to: String,
    subject: String,
    body: String,
    kind: String,
    on_server: Option<String>,
    wait_for_reply: bool,
    wait_timeout_secs: u64,
}

fn parse_send_args(args: &Value) -> Result<ParsedSendArgs, ToolError> {
    let to_raw = args
        .get("to")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidArguments("missing required 'to' string".to_owned()))?;
    let to = validate_single_token("to", to_raw)?;

    let subject_raw = args.get("subject").and_then(Value::as_str).ok_or_else(|| {
        ToolError::InvalidArguments("missing required 'subject' string".to_owned())
    })?;
    let subject = validate_single_line_text("subject", subject_raw)?;

    let body = args
        .get("body")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidArguments("missing required 'body' string".to_owned()))?;
    if body.trim().is_empty() {
        return Err(ToolError::InvalidArguments(
            "'body' must not be empty".to_owned(),
        ));
    }

    let kind = match args.get("kind") {
        None | Some(Value::Null) => "question".to_owned(),
        Some(Value::String(s)) if s == "question" || s == "handoff" => s.clone(),
        Some(_) => {
            return Err(ToolError::InvalidArguments(
                "'kind' must be \"question\" or \"handoff\"".to_owned(),
            ));
        }
    };

    let on_server = match args.get("on_server") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(validate_single_token("on_server", s)?),
        Some(_) => {
            return Err(ToolError::InvalidArguments(
                "'on_server' must be a string".to_owned(),
            ));
        }
    };

    let wait_for_reply = match args.get("wait_for_reply") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(ToolError::InvalidArguments(
                "'wait_for_reply' must be a boolean".to_owned(),
            ));
        }
    };

    let wait_timeout_secs = match args.get("wait_timeout_secs") {
        None | Some(Value::Null) => DEFAULT_REPLY_WAIT_SECS,
        Some(Value::Number(n)) => {
            let secs = n.as_u64().ok_or_else(|| {
                ToolError::InvalidArguments(
                    "'wait_timeout_secs' must be a positive integer".to_owned(),
                )
            })?;
            if secs == 0 {
                return Err(ToolError::InvalidArguments(
                    "'wait_timeout_secs' must be at least 1".to_owned(),
                ));
            }
            secs.min(MAX_REPLY_WAIT_SECS)
        }
        Some(_) => {
            return Err(ToolError::InvalidArguments(
                "'wait_timeout_secs' must be a positive integer".to_owned(),
            ));
        }
    };

    Ok(ParsedSendArgs {
        to,
        subject,
        body: body.to_owned(),
        kind,
        on_server,
        wait_for_reply,
        wait_timeout_secs,
    })
}

/// Tier 2 (`ConfirmRequired`) tool that sends an inter-agent Orca message via
/// stdin (`--body-file -`) and optionally polls the inbox for a reply.
pub struct OrcaSendMessageTool {
    config: OrcaBridgeConfig,
    runner: Arc<dyn OrcaCommandRunner>,
    cmd_timeout: Duration,
    poll_interval: Duration,
}

impl OrcaSendMessageTool {
    /// Construct [`OrcaSendMessageTool`] with the given configuration and runner.
    #[must_use]
    pub fn new(config: OrcaBridgeConfig, runner: Arc<dyn OrcaCommandRunner>) -> Self {
        Self {
            config,
            runner,
            cmd_timeout: DEFAULT_ORCA_CMD_TIMEOUT,
            poll_interval: DEFAULT_REPLY_POLL_INTERVAL,
        }
    }

    /// Override the polling interval used when `wait_for_reply` is `true`.
    #[must_use]
    pub const fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    fn build_send_argv(&self, parsed: &ParsedSendArgs) -> Vec<String> {
        let mut argv = vec![
            "orchestration".to_owned(),
            "send".to_owned(),
            "--to".to_owned(),
            parsed.to.clone(),
            "--subject".to_owned(),
            parsed.subject.clone(),
            "--type".to_owned(),
            parsed.kind.clone(),
            "--body-file".to_owned(),
            "-".to_owned(),
        ];

        if let Some(server) = &parsed.on_server {
            // Never pass --environment when --on <server> is specified.
            argv.push("--on".to_owned());
            argv.push(server.clone());
        } else if let Some(env) = self.config.resolved_environment() {
            argv.push("--environment".to_owned());
            argv.push(env.to_owned());
        }

        argv.push("--json".to_owned());
        argv
    }

    fn build_inbox_poll_argv(&self, parsed: &ParsedSendArgs) -> Vec<String> {
        let mut argv = vec![
            "orchestration".to_owned(),
            "inbox".to_owned(),
            "--limit".to_owned(),
            "10".to_owned(),
            "--full".to_owned(),
        ];
        if parsed.on_server.is_none()
            && let Some(env) = self.config.resolved_environment()
        {
            argv.push("--environment".to_owned());
            argv.push(env.to_owned());
        }
        argv.push("--json".to_owned());
        argv
    }

    fn poll_for_reply(
        &self,
        binary: &str,
        parsed: &ParsedSendArgs,
        request_id: &str,
        ctx: &ExecutionContext<'_>,
    ) -> Result<Option<String>, ToolError> {
        let inbox_argv = self.build_inbox_poll_argv(parsed);
        let deadline = Instant::now() + Duration::from_secs(parsed.wait_timeout_secs);

        loop {
            if !ctx.is_awake() {
                return Err(ToolError::NotAwake);
            }
            if ctx.is_cancelled() {
                return Err(ToolError::Cancelled);
            }

            let out = self
                .runner
                .run(binary, &inbox_argv, None, self.cmd_timeout)?;
            if out.exit_code == 0
                && let Some(reply_text) = extract_reply_for_message(&out.stdout, request_id)
            {
                return Ok(Some(reply_text));
            }

            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let remaining = deadline.saturating_duration_since(now);
            let step = self.poll_interval.min(remaining);
            // Sleep in small slices so cancellation responds promptly.
            let slice_deadline = Instant::now() + step;
            while Instant::now() < slice_deadline {
                if !ctx.is_awake() {
                    return Err(ToolError::NotAwake);
                }
                if ctx.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                let left = slice_deadline.saturating_duration_since(Instant::now());
                thread::sleep(left.min(Duration::from_millis(50)));
            }
        }
    }
}

impl ToolHandler for OrcaSendMessageTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "orca_send_message".to_owned(),
            description: "Send an Orca orchestration message to a bot or agent and optionally wait for its reply.".to_owned(),
            parameters: json!({
                "type": "object",
                "required": ["to", "subject", "body"],
                "properties": {
                    "to": { "type": "string", "description": "Recipient address, e.g. bot:Architect" },
                    "subject": { "type": "string" },
                    "body": { "type": "string" },
                    "kind": { "type": "string", "enum": ["question", "handoff"], "default": "question" },
                    "on_server": { "type": "string" },
                    "wait_for_reply": { "type": "boolean", "default": false },
                    "wait_timeout_secs": { "type": "integer", "minimum": 1, "maximum": 90, "default": 30 }
                }
            }),
            tier: ToolTier::ConfirmRequired,
        }
    }

    fn validate_and_summarize(&self, args: &Value) -> Result<String, ToolError> {
        if !self.config.enabled {
            return Err(ToolError::Disabled(
                "orca_bridge is disabled in configuration".to_owned(),
            ));
        }
        let parsed = parse_send_args(args)?;
        let server_note = parsed
            .on_server
            .as_deref()
            .map(|s| format!(" on {s}"))
            .unwrap_or_default();
        Ok(format!(
            "Send Orca {} to {}{server_note}: \"{}\"",
            parsed.kind,
            parsed.to,
            sanitize_preview(&parsed.subject, 60)
        ))
    }

    fn execute(&self, args: &Value, ctx: &ExecutionContext<'_>) -> Result<ToolOutput, ToolError> {
        if !self.config.enabled {
            return Err(ToolError::Disabled(
                "orca_bridge is disabled in configuration".to_owned(),
            ));
        }
        if !ctx.is_awake() {
            return Err(ToolError::NotAwake);
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let parsed = parse_send_args(args)?;
        let cmd_args = self.build_send_argv(&parsed);
        let binary = self.config.resolve_binary();
        let output = self.runner.run(
            &binary,
            &cmd_args,
            Some(parsed.body.as_bytes()),
            self.cmd_timeout,
        )?;
        if output.exit_code != 0 {
            let detail = if output.stderr.trim().is_empty() {
                output.stdout.trim()
            } else {
                output.stderr.trim()
            };
            return Err(ToolError::ExecutionFailed(format!(
                "orca orchestration send exited with status {}: {}",
                output.exit_code,
                sanitize_preview(detail, 240)
            )));
        }

        let message_id = extract_message_id(&output.stdout);
        if parsed.wait_for_reply
            && let Some(req_id) = message_id.as_deref()
        {
            if let Some(reply) = self.poll_for_reply(&binary, &parsed, req_id, ctx)? {
                let bounded = truncate_utf8(&reply, MAX_ORCA_OUTPUT_BYTES);
                return Ok(ToolOutput::success(
                    bounded,
                    format!("Received Orca reply from {}", parsed.to),
                ));
            }
            return Ok(ToolOutput::success(
                format!(
                    "Message {req_id} sent to {}, but no reply arrived within {}s.",
                    parsed.to, parsed.wait_timeout_secs
                ),
                format!("Sent Orca message to {} (reply timed out)", parsed.to),
            ));
        }

        let bounded = truncate_utf8(output.stdout.trim(), MAX_ORCA_OUTPUT_BYTES);
        let summary = match message_id {
            Some(id) => format!("Sent Orca {} ({id}) to {}", parsed.kind, parsed.to),
            None => format!("Sent Orca {} to {}", parsed.kind, parsed.to),
        };
        Ok(ToolOutput::success(bounded, summary))
    }
}

fn extract_message_id(stdout: &str) -> Option<String> {
    let val: Value = serde_json::from_str(stdout.trim()).ok()?;
    for pointer in [
        "/messageId",
        "/message_id",
        "/id",
        "/result/messageId",
        "/result/message_id",
        "/result/id",
        "/result/message/id",
        "/message/id",
    ] {
        if let Some(id) = val.pointer(pointer).and_then(Value::as_str)
            && !id.is_empty()
        {
            return Some(id.to_owned());
        }
    }
    None
}

fn extract_reply_for_message(inbox_stdout: &str, request_id: &str) -> Option<String> {
    let val: Value = serde_json::from_str(inbox_stdout.trim()).ok()?;
    let messages = val
        .pointer("/result/messages")
        .or_else(|| val.get("messages"))
        .and_then(Value::as_array)?;

    for msg in messages {
        // Ignore the original request itself if present in the inbox listing.
        if msg.get("id").and_then(Value::as_str) == Some(request_id)
            || msg.get("messageId").and_then(Value::as_str) == Some(request_id)
        {
            continue;
        }
        let matches_ref = [
            "/replyTo",
            "/reply_to",
            "/inReplyTo",
            "/in_reply_to",
            "/requestId",
            "/request_id",
            "/threadId",
            "/thread_id",
            "/payload/replyTo",
            "/payload/reply_to",
            "/payload/forMessageId",
        ]
        .iter()
        .any(|ptr| msg.pointer(ptr).and_then(Value::as_str) == Some(request_id));

        if matches_ref {
            for body_key in ["body", "text", "content", "message"] {
                if let Some(text) = msg.get(body_key).and_then(Value::as_str)
                    && !text.trim().is_empty()
                {
                    return Some(text.to_owned());
                }
            }
        }
    }
    None
}

/// Register both `orca_status` and `orca_send_message` into `registry`.
pub fn register_orca_tools(
    registry: &mut ToolRegistry,
    config: OrcaBridgeConfig,
    runner: Arc<dyn OrcaCommandRunner>,
) {
    registry.register(Arc::new(OrcaStatusTool::new(
        config.clone(),
        Arc::clone(&runner),
    )));
    registry.register(Arc::new(OrcaSendMessageTool::new(config, runner)));
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::thread;

    use crate::confirm::ConfirmationHub;

    use super::*;

    #[derive(Debug, Clone)]
    struct RecordedCall {
        binary: String,
        args: Vec<String>,
        stdin: Option<String>,
    }

    struct MockOrcaRunner {
        calls: Mutex<Vec<RecordedCall>>,
        responses: Mutex<VecDeque<OrcaCommandOutput>>,
    }

    impl MockOrcaRunner {
        fn new(responses: Vec<OrcaCommandOutput>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
            }
        }

        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().expect("lock").clone()
        }
    }

    impl OrcaCommandRunner for MockOrcaRunner {
        fn run(
            &self,
            binary: &str,
            args: &[String],
            stdin_data: Option<&[u8]>,
            _timeout: Duration,
        ) -> Result<OrcaCommandOutput, ToolError> {
            self.calls.lock().expect("lock").push(RecordedCall {
                binary: binary.to_owned(),
                args: args.to_vec(),
                stdin: stdin_data.map(|b| String::from_utf8_lossy(b).into_owned()),
            });
            self.responses
                .lock()
                .expect("lock")
                .pop_front()
                .ok_or_else(|| ToolError::ExecutionFailed("no mock response".to_owned()))
        }
    }

    fn ok_json(stdout: &str) -> OrcaCommandOutput {
        OrcaCommandOutput {
            exit_code: 0,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }
    }

    #[test]
    fn orca_status_environment_rules_and_limit_cap() {
        let runner = Arc::new(MockOrcaRunner::new(vec![
            ok_json(r#"{"ok":true}"#),
            ok_json(r#"{"environments":[]}"#),
            ok_json(r#"{"items":[]}"#),
        ]));
        let config = OrcaBridgeConfig {
            enabled: true,
            binary: Some("/usr/local/bin/orca".to_owned()),
            environment: Some("prod-env".to_owned()),
        };

        let mut registry = ToolRegistry::new();
        register_orca_tools(&mut registry, config, runner.clone());

        let hub = ConfirmationHub::new();
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub);

        // Regular status includes --environment and --json.
        registry
            .execute("c1", "orca_status", r#"{"action":"status"}"#, &ctx)
            .expect("status");

        // environment list MUST omit --environment.
        registry
            .execute(
                "c2",
                "orca_status",
                r#"{"action":"list_environments"}"#,
                &ctx,
            )
            .expect("list_environments");

        // list_items caps limit at 25 and passes --bot + --environment + --json.
        registry
            .execute(
                "c3",
                "orca_status",
                r#"{"action":"list_items","bot":"Architect","limit":99}"#,
                &ctx,
            )
            .expect("list_items");

        let calls = runner.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].binary, "/usr/local/bin/orca");
        assert_eq!(
            calls[0].args,
            vec!["status", "--environment", "prod-env", "--json"]
        );
        assert_eq!(calls[1].args, vec!["environment", "list", "--json"]);
        assert_eq!(
            calls[2].args,
            vec![
                "bot",
                "item",
                "list",
                "--bot",
                "Architect",
                "--limit",
                "25",
                "--environment",
                "prod-env",
                "--json"
            ]
        );
    }

    fn spawn_approver(hub: &Arc<ConfirmationHub>, call_id: &'static str) -> thread::JoinHandle<()> {
        let hub_bg = Arc::clone(hub);
        thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(hub_bg.resolve(call_id, true));
        })
    }

    #[test]
    fn orca_send_pipes_stdin_and_omits_environment_with_on() {
        let runner = Arc::new(MockOrcaRunner::new(vec![ok_json(
            r#"{"messageId":"msg_100"}"#,
        )]));
        let config = OrcaBridgeConfig {
            enabled: true,
            binary: Some("orca".to_owned()),
            environment: Some("dev-env".to_owned()),
        };

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(OrcaSendMessageTool::new(config, runner.clone())));

        let hub = Arc::new(ConfirmationHub::new());
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub)
            .with_confirm_timeout(Duration::from_secs(2));

        let t1 = spawn_approver(&hub, "send-1");
        let out1 = registry
            .execute(
                "send-1",
                "orca_send_message",
                r#"{"to":"bot:Architect","subject":"Check CI","body":"Line 1\nLine 2","kind":"handoff","on_server":"mac-mini"}"#,
                &ctx,
            )
            .expect("send-1");
        t1.join().expect("join");
        assert!(out1.ok);

        let calls = runner.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].args,
            vec![
                "orchestration",
                "send",
                "--to",
                "bot:Architect",
                "--subject",
                "Check CI",
                "--type",
                "handoff",
                "--body-file",
                "-",
                "--on",
                "mac-mini",
                "--json"
            ]
        );
        assert_eq!(calls[0].stdin.as_deref(), Some("Line 1\nLine 2"));
        assert!(!calls[0].args.contains(&"--environment".to_owned()));
    }

    #[test]
    fn orca_send_wait_for_reply_polls_inbox_and_extracts_reply() {
        let runner = Arc::new(MockOrcaRunner::new(vec![
            ok_json(r#"{"result":{"messageId":"msg_200"}}"#),
            ok_json(r#"{"result":{"messages":[{"id":"msg_200","body":"original"}]}}"#),
            ok_json(
                r#"{"result":{"messages":[{"id":"msg_201","reply_to":"msg_200","body":"All builds are green."}]}}"#,
            ),
        ]));
        let config = OrcaBridgeConfig {
            enabled: true,
            binary: Some("orca".to_owned()),
            environment: Some("dev-env".to_owned()),
        };

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(
            OrcaSendMessageTool::new(config, runner.clone())
                .with_poll_interval(Duration::from_millis(5)),
        ));

        let hub = Arc::new(ConfirmationHub::new());
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub)
            .with_confirm_timeout(Duration::from_secs(2));

        let t2 = spawn_approver(&hub, "send-2");
        let out2 = registry
            .execute(
                "send-2",
                "orca_send_message",
                r#"{"to":"bot:Architect","subject":"Status?","body":"How are builds?","wait_for_reply":true,"wait_timeout_secs":5}"#,
                &ctx,
            )
            .expect("send-2");
        t2.join().expect("join");
        assert!(out2.ok);
        assert_eq!(out2.content, "All builds are green.");

        let calls = runner.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[0].args,
            vec![
                "orchestration",
                "send",
                "--to",
                "bot:Architect",
                "--subject",
                "Status?",
                "--type",
                "question",
                "--body-file",
                "-",
                "--environment",
                "dev-env",
                "--json"
            ]
        );
        assert_eq!(calls[0].stdin.as_deref(), Some("How are builds?"));
        assert_eq!(
            calls[1].args,
            vec![
                "orchestration",
                "inbox",
                "--limit",
                "10",
                "--full",
                "--environment",
                "dev-env",
                "--json"
            ]
        );
    }

    #[test]
    fn orca_send_rejects_malformed_targets() {
        let runner = Arc::new(MockOrcaRunner::new(vec![]));
        let config = OrcaBridgeConfig {
            enabled: true,
            binary: Some("orca".to_owned()),
            environment: None,
        };
        let mut registry = ToolRegistry::new();
        register_orca_tools(&mut registry, config, runner);

        let hub = ConfirmationHub::new();
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub);

        for bad_to in ["", "bot:foo bar", "bot:foo\nbar", "bot:foo\tbar", "--flag"] {
            let payload = json!({
                "to": bad_to,
                "subject": "Hi",
                "body": "Body"
            })
            .to_string();
            let err = registry
                .execute("bad", "orca_send_message", &payload, &ctx)
                .expect_err("malformed target must be rejected");
            assert!(
                matches!(err, ToolError::InvalidArguments(_)),
                "expected InvalidArguments for {bad_to:?}, got {err:?}"
            );
        }
    }
}
